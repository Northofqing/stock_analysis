#!/usr/bin/env python3
"""2026Q3 社保事件研究 v2（Tier B）。

信号不再用“新进+增持 vs 减持+退出”的计数，而用第10名门槛收紧后的
stock 级主动区间：
- range_lo > 0  -> social_buy_id（可识别的净主动增持）
- range_hi < 0  -> social_sell_id（可识别的净主动减持）
- 其余有社保事件 -> social_ambig（区间跨0，不可识别）
- Q3 无社保 -> no_social

事件日 = Q3 前十大流通股东表 UPDATE_DATE；CAR(0,20) 用 pct_chg 累加；
基准 = 同行业 × 自由流通市值三分位等权。Q3 披露日高度集中，统计量只作描述。
"""
from __future__ import annotations

import argparse
import csv
import json
import sqlite3
import statistics
from collections import defaultdict
from pathlib import Path

MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
PIT_DB = "data/sec_holders/sec_holders_pit.sqlite"
Q3 = "2026-09-30"
Q2 = "2026-06-30"


def fnum(x) -> float:
    try:
        return float(x)
    except (TypeError, ValueError):
        return 0.0


def load_top10(raw: Path, date: str):
    out = {}
    for p in sorted((raw / "top10" / date).glob("*.json")):
        try:
            d = json.loads(p.read_text())
        except Exception:
            continue
        rows = (d.get("result") or {}).get("data") or []
        nums = [fnum(r.get("HOLD_NUM")) for r in rows if fnum(r.get("HOLD_NUM")) > 0]
        updates = [str(r.get("UPDATE_DATE"))[:10] for r in rows if r.get("UPDATE_DATE")]
        out[p.stem] = {
            "threshold": min(nums) if nums else None,
            "update_date": max(updates) if updates else None,
            "rows": len(rows),
        }
    return out


def load_bonus(codes: set[str]) -> dict[str, float]:
    con = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
    out = {}
    q = ("select code, sum(coalesce(json_extract(terms_json,'$.Distribution.bonus_per_share'),0)) "
         "from corporate_action where category='Distribution' and effective_on > ? and effective_on <= ? "
         "and code in ({}) group by code").format(",".join("?" for _ in codes))
    for code, bonus in con.execute(q, [Q2, Q3, *sorted(codes)]):
        if bonus and float(bonus) > 0:
            out[code] = float(bonus)
    con.close()
    return out


def load_prices(codes: set[str], start: str = "2026-09-01", end: str = "2027-03-31"):
    con = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
    q = ("select code, date, pct_chg, is_suspended from stock_daily "
         "where date >= ? and date <= ? and code in ({}) order by code, date").format(
        ",".join("?" for _ in codes)
    )
    series = defaultdict(list)
    for code, date, pct, susp in con.execute(q, [start, end, *sorted(codes)]):
        if pct is None:
            continue
        series[code].append((date, float(pct), int(susp or 0)))
    con.close()
    return series


def car(series, event_date: str, horizon: int):
    rows = [(d, p) for d, p, s in series if d >= event_date and s == 0]
    if len(rows) < max(5, int(horizon * 0.7)):
        return None, len(rows)
    vals = [p / 100.0 for _, p in rows[: horizon + 1]]
    return sum(vals), len(vals)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--raw", default="data/sec_holders/raw")
    ap.add_argument("--pit", default=PIT_DB)
    ap.add_argument("--out", default="data/sec_holders/event_study.csv")
    ap.add_argument("--counter", default="data/sec_holders/counterexamples.csv")
    args = ap.parse_args()

    con = sqlite3.connect(args.pit)
    con.row_factory = sqlite3.Row
    ind = {r["code"]: (r["industry_l1"] or "未分类") for r in con.execute("select * from industry_map")}
    events = list(con.execute("select * from holder_event where report_date='2026-09-30'"))
    q3_rows = list(con.execute("select * from holder_raw where report_date='2026-09-30'"))
    q3_codes = {r["code"] for r in q3_rows}
    codes = set(ind)
    close = {}
    for r in q3_rows:
        if r["shares"] and r["hold_market_cap"]:
            close[r["code"]] = float(r["hold_market_cap"]) / float(r["shares"])
    # 用日线收盘兜底
    con2 = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
    q = "select code, close from stock_daily where date = (select max(date) from stock_daily where code=stock_daily.code and date<=?) and code in ({})".format(
        ",".join("?" for _ in codes))
    for code, px in con2.execute(q, [Q3, *sorted(codes)]):
        if code not in close and px:
            close[code] = float(px)
    con2.close()

    top3 = load_top10(Path(args.raw), Q3)
    top2 = load_top10(Path(args.raw), Q2)
    bonus = load_bonus(codes)
    prices = load_prices(codes)

    # 自由流通市值（size 分桶）
    ff_samples = defaultdict(list)
    for r in q3_rows:
        if r["free_shares_ratio"] and r["free_shares_ratio"] > 0 and r["hold_market_cap"]:
            ff_samples[r["code"]].append(float(r["hold_market_cap"]) / (float(r["free_shares_ratio"]) / 100.0))
    ff = {c: statistics.median(v) for c, v in ff_samples.items() if v}

    sig = defaultdict(lambda: {"new": 0, "inc": 0, "dec": 0, "exit": 0,
                               "matched_active": 0.0, "new_lo": 0.0, "new_hi": 0.0,
                               "exit_lo": 0.0, "exit_hi": 0.0, "new_value": 0.0})
    new_visible_rank_entries = []
    for e in events:
        s = sig[e["code"]]
        px = close.get(e["code"], 0.0)
        b = bonus.get(e["code"], 0.0)
        if e["classification"] == "new_visible":
            s["new"] += 1
            sh = fnum(e["shares"])
            t2 = top2.get(e["code"], {}).get("threshold")
            lo = max(0.0, sh - (t2 * (1 + b))) if t2 else 0.0
            s["new_lo"] += lo * px
            s["new_hi"] += sh * px
            q = con.execute("select hold_market_cap from holder_raw where report_date=? and code=? and holder_code=?",
                            (Q3, e["code"], e["holder_code"])).fetchone()
            mc = fnum(q[0]) if q else 0.0
            s["new_value"] += mc
            if t2 and sh <= t2 * (1 + b):
                new_visible_rank_entries.append({
                    "code": e["code"], "holder": e["holder_name"],
                    "q3_shares": sh, "q2_threshold": t2,
                    "ratio_to_threshold": round(sh / (t2 * (1 + b)), 3) if t2 else None,
                })
        elif e["classification"] == "increase":
            s["inc"] += 1
            passive = fnum(e["prev_shares"]) * b
            s["matched_active"] += (fnum(e["delta_shares"]) - passive) * px
        elif e["classification"] == "decrease":
            s["dec"] += 1
            passive = fnum(e["prev_shares"]) * b
            s["matched_active"] += (fnum(e["delta_shares"]) - passive) * px
        elif e["classification"] == "exit":
            s["exit"] += 1
            p = fnum(e["prev_shares"])
            t3 = top3.get(e["code"], {}).get("threshold")
            lo = max(0.0, p * (1 + b) - t3) if t3 else 0.0
            s["exit_lo"] += lo * px
            s["exit_hi"] += p * px

    records = []
    for code in codes:
        s = sig.get(code, {"new": 0, "inc": 0, "dec": 0, "exit": 0,
                           "matched_active": 0.0, "new_lo": 0.0, "new_hi": 0.0,
                           "exit_lo": 0.0, "exit_hi": 0.0, "new_value": 0.0})
        lo = s["matched_active"] + s["new_lo"] - s["exit_hi"]
        hi = s["matched_active"] + s["new_hi"] - s["exit_lo"]
        if code not in q3_codes:
            signal = "no_social"
        elif lo > 0:
            signal = "social_buy_id"
        elif hi < 0:
            signal = "social_sell_id"
        elif s["new"] + s["inc"] + s["dec"] + s["exit"] > 0:
            signal = "social_ambig"
        else:
            signal = "neutral"
        ev = top3.get(code, {}).get("update_date") or "2026-10-31"
        car20, n20 = car(prices.get(code, []), ev, 20)
        car60, n60 = car(prices.get(code, []), ev, 60)
        records.append({
            "code": code, "industry": ind.get(code, "未分类"),
            "signal": signal, "event_date": ev,
            "new": s["new"], "inc": s["inc"], "dec": s["dec"], "exit": s["exit"],
            "range_lo_yi": round(lo / 1e8, 3), "range_hi_yi": round(hi / 1e8, 3),
            "new_value_yi": round(s["new_value"] / 1e8, 3),
            "ff_cap_yi": round(ff.get(code, 0.0) / 1e8, 2),
            "car20": car20, "n20": n20, "car60": car60, "n60": n60,
        })

    ff_vals = sorted(r["ff_cap_yi"] for r in records if r["ff_cap_yi"] > 0)
    q1 = ff_vals[len(ff_vals) // 3] if ff_vals else 0
    q2 = ff_vals[2 * len(ff_vals) // 3] if ff_vals else 0
    for r in records:
        r["size_bucket"] = "small" if r["ff_cap_yi"] <= q1 else "mid" if r["ff_cap_yi"] <= q2 else "large"

    bench = defaultdict(list)
    bench60 = defaultdict(list)
    for r in records:
        if r["car20"] is not None:
            bench[(r["industry"], r["size_bucket"])].append(r["car20"])
        if r["car60"] is not None:
            bench60[(r["industry"], r["size_bucket"])].append(r["car60"])
    for r in records:
        peers = bench.get((r["industry"], r["size_bucket"]), [])
        r["bench20"] = statistics.mean(peers) if peers else None
        r["abn20"] = (r["car20"] - r["bench20"]) if (r["car20"] is not None and r["bench20"] is not None) else None
        peers60 = bench60.get((r["industry"], r["size_bucket"]), [])
        r["bench60"] = statistics.mean(peers60) if peers60 else None
        r["abn60"] = (r["car60"] - r["bench60"]) if (r["car60"] is not None and r["bench60"] is not None) else None

    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    with out.open("w", newline="", encoding="utf-8-sig") as f:
        w = csv.DictWriter(f, fieldnames=list(records[0].keys()))
        w.writeheader()
        w.writerows(records)

    print("wrote", out, "n", len(records), "update_dates", len(top3))
    print(f"{'signal':<16} {'n':>4} {'car20':>8} {'abn20':>8} {'win20':>6} {'car60n':>6}")
    for s in ("social_buy_id", "social_sell_id", "social_ambig", "neutral", "no_social"):
        xs = [r for r in records if r["signal"] == s]
        c = [r["car20"] for r in xs if r["car20"] is not None]
        a = [r["abn20"] for r in xs if r["abn20"] is not None]
        c60 = [r["car60"] for r in xs if r["car60"] is not None]
        win = sum(1 for x in c if x > 0) / len(c) if c else 0
        print(f"{s:<16} {len(xs):>4} {statistics.mean(c) if c else 0:>8.2%} "
              f"{statistics.mean(a) if a else 0:>8.2%} {win:>6.1%} {len(c60):>6}")

    ce = []
    for r in records:
        if r["abn20"] is None:
            continue
        if r["signal"] == "social_buy_id" and r["abn20"] < 0:
            ce.append({**r, "case": "增持后跑输"})
        elif r["signal"] == "social_sell_id" and r["abn20"] > 0:
            ce.append({**r, "case": "减仓后跑赢"})
    ce.sort(key=lambda r: r["abn20"])
    # 新进实为挤入：Q3 新进但持股 <= Q2 第10名门槛（含送转调整）
    rank_cases = []
    for x in new_visible_rank_entries:
        r = next((r for r in records if r["code"] == x["code"]), None)
        if r:
            rank_cases.append({**r, "case": "新进实为挤入", **x})
    rank_cases.sort(key=lambda r: r.get("ratio_to_threshold", 0))
    all_ce = ce + rank_cases[:20]
    cout = Path(args.counter)
    with cout.open("w", newline="", encoding="utf-8-sig") as f:
        fields = list(records[0].keys()) + ["case", "holder", "q3_shares", "q2_threshold", "ratio_to_threshold"]
        w = csv.DictWriter(f, fieldnames=fields)
        w.writeheader()
        w.writerows(all_ce)
    print("wrote", cout, "counterexamples", len(ce), "rank_entry_cases", len(rank_cases))
    for r in ce[:5]:
        print(f"  {r['case']} {r['code']} {r['industry']} abn20={r['abn20']:.2%} "
              f"range=[{r['range_lo_yi']},{r['range_hi_yi']}]亿 event={r['event_date']}")
    for r in rank_cases[:3]:
        print(f"  新进实为挤入 {r['code']} {r['holder']} q3={r['q3_shares']:.0f} "
              f"q2_th={r['q2_threshold']:.0f} ratio={r['ratio_to_threshold']}")
    con.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
