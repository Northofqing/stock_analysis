#!/usr/bin/env python3
"""8 期社保面板：事件研究 + 事件型策略回测（research-only）。

- 每个报告期一个 cohort；信号用第 10 名门槛收紧后的 stock 级净主动区间
- 事件日 = 当期前十大流通股东表 UPDATE_DATE
- CAR 1/5/10/20 日；基准 = 同 cohort × 行业 × 自由流通市值三分位
- 输出：
  * data/sec_holders/panel_event_stats.csv
  * data/sec_holders/panel_cohort_stats.csv
- 注意：event-time 等权，不是 calendar-time 基金；成本 0.11% 单边往返。
"""
from __future__ import annotations

import argparse
import csv
import json
import math
import sqlite3
import statistics
from collections import defaultdict
from pathlib import Path

MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
PANEL_DB = "data/sec_holders/sec_holders_panel.sqlite"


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
        out[p.stem] = {"threshold": min(nums) if nums else None,
                       "update_date": max(updates) if updates else None}
    return out


def load_prices(codes: set[str]):
    con = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
    q = ("select code,date,pct_chg,is_suspended from stock_daily "
         "where date>='2024-09-01' and date<='2027-06-30' and code in ({}) "
         "order by code,date").format(",".join("?" for _ in codes))
    series = defaultdict(list)
    for code, date, pct, susp in con.execute(q, sorted(codes)):
        if pct is not None:
            series[code].append((date, float(pct), int(susp or 0)))
    con.close()
    return series


def car(series, ev, h):
    rows = [(d, p) for d, p, s in series if d >= ev and s == 0]
    if len(rows) < max(3, int((h + 1) * 0.7)):
        return None
    return sum(p / 100.0 for _, p in rows[: h + 1])


def mean(xs):
    xs = [x for x in xs if x is not None]
    return statistics.mean(xs) if xs else None


def cluster_t(cohort_means):
    xs = [x for x in cohort_means if x is not None]
    if len(xs) < 2:
        return None
    sd = statistics.stdev(xs)
    return statistics.mean(xs) / (sd / math.sqrt(len(xs))) if sd else None


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--panel", default=PANEL_DB)
    ap.add_argument("--raw", default="data/sec_holders/raw")
    ap.add_argument("--event-out", default="data/sec_holders/panel_event_stats.csv")
    ap.add_argument("--cohort-out", default="data/sec_holders/panel_cohort_stats.csv")
    args = ap.parse_args()

    con = sqlite3.connect(args.panel)
    con.row_factory = sqlite3.Row
    dates = con.execute("select v from meta where k='dates'").fetchone()[0].split(",")
    ind = {r["code"]: (r["industry_l1"] or "未分类") for r in con.execute("select * from industry_map")}
    codes = set(ind)
    prices = load_prices(codes)

    # 基础表
    raw_by_date = defaultdict(dict)
    for r in con.execute("select * from holder_raw"):
        raw_by_date[r["report_date"]][(r["code"], r["holder_code"])] = r
    events_by_date = defaultdict(list)
    for r in con.execute("select * from holder_event"):
        events_by_date[r["report_date"]].append(r)

    # 前 5 组合（按当期可见市值），PIT 而不是固定名单
    top5_by_date = {}
    for date in dates:
        acc = defaultdict(float)
        for r in raw_by_date[date].values():
            acc[r["holder_name"]] += fnum(r["hold_market_cap"])
        top5_by_date[date] = {n for n, _ in sorted(acc.items(), key=lambda x: -x[1])[:5]}

    all_social_codes = {c for d in raw_by_date.values() for c, _ in d}
    records = []
    cohort_meta = {}

    for i, date in enumerate(dates[1:], 1):
        prev = dates[i - 1]
        top_cur = load_top10(Path(args.raw), date)
        top_prev = load_top10(Path(args.raw), prev)
        evs = events_by_date.get(date, [])
        by_code = defaultdict(list)
        for e in evs:
            by_code[e["code"]].append(e)

        # 当期股票池 = 当期有社保持仓的股票 + 当期无持仓但历史上出现过的股票（no_social 控制）
        q3_codes = {c for c, _ in raw_by_date[date]}
        universe = q3_codes | (all_social_codes - q3_codes)
        update_dates = [v["update_date"] for v in top_cur.values() if v["update_date"]]
        cohort_event = max(update_dates) if update_dates else date

        # 自由流通市值估算
        ff = {}
        for code in q3_codes:
            samples = []
            for (c, h), r in raw_by_date[date].items():
                if c != code:
                    continue
                if r["free_shares_ratio"] and r["free_shares_ratio"] > 0 and r["hold_market_cap"]:
                    samples.append(fnum(r["hold_market_cap"]) / (fnum(r["free_shares_ratio"]) / 100.0))
            if samples:
                ff[code] = statistics.median(samples)

        # 先生成 stock 信号
        stock = {}
        for code in universe:
            es = by_code.get(code, [])
            s = {"new": 0, "inc": 0, "dec": 0, "exit": 0,
                 "new_genuine": 0, "new_rank": 0, "new_unknown": 0,
                 "matched_active": 0.0, "new_lo": 0.0, "new_hi": 0.0,
                 "exit_lo": 0.0, "exit_hi": 0.0, "top5": False, "new_value": 0.0}
            px = 0.0
            rows = [r for (c, _), r in raw_by_date[date].items() if c == code]
            if rows:
                px = sum(fnum(r["hold_market_cap"]) for r in rows) / max(1e-9, sum(fnum(r["shares"]) for r in rows))
            for e in es:
                b = fnum(e["bonus"])
                cls = e["classification"]
                if cls == "new_visible":
                    s["new"] += 1
                    sh = fnum(e["shares"])
                    t2 = top_prev.get(code, {}).get("threshold")
                    if t2:
                        if sh > t2 * (1 + b):
                            s["new_genuine"] += 1
                        else:
                            s["new_rank"] += 1
                    else:
                        s["new_unknown"] += 1
                    lo = max(0.0, sh - (t2 * (1 + b))) if t2 else 0.0
                    s["new_lo"] += lo * px
                    s["new_hi"] += sh * px
                    if e["holder_name"] in top5_by_date[date]:
                        s["top5"] = True
                elif cls == "increase":
                    s["inc"] += 1
                    s["matched_active"] += (fnum(e["delta_shares"]) - fnum(e["prev_shares"]) * b) * px
                    if e["holder_name"] in top5_by_date[date]:
                        s["top5"] = True
                elif cls == "decrease":
                    s["dec"] += 1
                    s["matched_active"] += (fnum(e["delta_shares"]) - fnum(e["prev_shares"]) * b) * px
                elif cls == "exit":
                    s["exit"] += 1
                    p = fnum(e["prev_shares"])
                    t3 = top_cur.get(code, {}).get("threshold")
                    lo = max(0.0, p * (1 + b) - t3) if t3 else 0.0
                    s["exit_lo"] += lo * px
                    s["exit_hi"] += p * px
            lo = s["matched_active"] + s["new_lo"] - s["exit_hi"]
            hi = s["matched_active"] + s["new_hi"] - s["exit_lo"]
            if code not in q3_codes:
                sig = "no_social"
            elif lo > 0:
                sig = "buy_id"
            elif hi < 0:
                sig = "sell_id"
            elif es:
                sig = "ambig"
            else:
                sig = "no_social"
            stock[code] = {**s, "lo": lo, "hi": hi, "signal": sig}

        # 行业×size 分桶（按 cohort 内 ff 三分位）
        ff_vals = sorted(v for v in ff.values() if v > 0)
        q1 = ff_vals[len(ff_vals) // 3] if ff_vals else 0
        q2 = ff_vals[2 * len(ff_vals) // 3] if ff_vals else 0
        for code, s in stock.items():
            v = ff.get(code, 0.0)
            s["bucket"] = "small" if v <= q1 else "mid" if v <= q2 else "large"

        # 事件日和 CAR
        for code, s in stock.items():
            ev = top_cur.get(code, {}).get("update_date") or cohort_event
            s["event_date"] = ev
            for h in (1, 5, 10, 20):
                s[f"car{h}"] = car(prices.get(code, []), ev, h)

        # 基准
        bench = defaultdict(list)
        for code, s in stock.items():
            for h in (1, 5, 10, 20):
                if s.get(f"car{h}") is not None:
                    bench[(ind.get(code, "未分类"), s["bucket"], h)].append(s[f"car{h}"])
        for code, s in stock.items():
            for h in (1, 5, 10, 20):
                c = s.get(f"car{h}")
                peers = bench.get((ind.get(code, "未分类"), s["bucket"], h), [])
                s[f"abn{h}"] = (c - statistics.mean(peers)) if (c is not None and peers) else None

        for code, s in stock.items():
            records.append({
                "cohort": date, "code": code, "name": None, "industry": ind.get(code, "未分类"),
                "signal": s["signal"], "new": s["new"], "inc": s["inc"], "dec": s["dec"], "exit": s["exit"],
                "new_genuine": s["new_genuine"], "new_rank": s["new_rank"], "new_unknown": s["new_unknown"],
                "top5": s["top5"], "multi2": (s["new"] + s["inc"]) >= 2,
                "multi_new": s["new"] >= 2, "multi_inc": s["inc"] >= 2,
                "multi_new_genuine": s["new_genuine"] >= 2, "multi_new_rank": s["new_rank"] >= 2,
                "pure_inc": s["inc"] > 0 and s["new"] == 0 and s["exit"] == 0,
                "lo_yi": round(s["lo"] / 1e8, 3), "hi_yi": round(s["hi"] / 1e8, 3),
                "event_date": s["event_date"],
                **{f"car{h}": s.get(f"car{h}") for h in (1, 5, 10, 20)},
                **{f"abn{h}": s.get(f"abn{h}") for h in (1, 5, 10, 20)},
            })
        cohort_meta[date] = {"n": len(stock), "buy": sum(1 for s in stock.values() if s["signal"] == "buy_id"),
                             "sell": sum(1 for s in stock.values() if s["signal"] == "sell_id")}
        print(f"{date}: universe={len(stock)} buy={cohort_meta[date]['buy']} sell={cohort_meta[date]['sell']}", flush=True)

    # pooled + cluster stats
    out_rows = []
    variants = [
        ("buy_id", lambda r: r["signal"] == "buy_id"),
        ("sell_id", lambda r: r["signal"] == "sell_id"),
        ("ambig", lambda r: r["signal"] == "ambig"),
        ("no_social", lambda r: r["signal"] == "no_social"),
        ("multi_new", lambda r: r["multi_new"]),
        ("multi_new_genuine", lambda r: r["multi_new_genuine"]),
        ("multi_new_rank", lambda r: r["multi_new_rank"]),
        ("multi_inc", lambda r: r["multi_inc"]),
        ("top5", lambda r: r["top5"]),
        ("pure_inc", lambda r: r["pure_inc"]),
    ]
    for sig, pred in variants:
        for h in (1, 5, 10, 20):
            xs = [r for r in records if pred(r)]
            a = [r[f"abn{h}"] for r in xs if r[f"abn{h}"] is not None]
            c = [r[f"car{h}"] for r in xs if r[f"car{h}"] is not None]
            if not a:
                continue
            n = len(a)
            m = statistics.mean(a)
            med = statistics.median(a)
            sd = statistics.stdev(a) if n > 1 else 0
            t = m / (sd / math.sqrt(n)) if sd else 0
            hit = sum(1 for x in a if x > 0) / n
            cohort_means = []
            for date in dates[1:]:
                ca = [r[f"abn{h}"] for r in xs if r["cohort"] == date and r[f"abn{h}"] is not None]
                if ca:
                    cohort_means.append(statistics.mean(ca))
            ct = cluster_t(cohort_means)
            out_rows.append({"signal": sig, "horizon": h, "n": n,
                             "abn_mean": round(m, 5), "abn_median": round(med, 5),
                             "t_naive": round(t, 2), "t_cluster": round(ct, 2) if ct is not None else "",
                             "hit": round(hit, 4), "car_mean": round(statistics.mean(c), 5) if c else ""})
    with Path(args.event_out).open("w", newline="", encoding="utf-8-sig") as f:
        w = csv.DictWriter(f, fieldnames=list(out_rows[0].keys()))
        w.writeheader()
        w.writerows(out_rows)

    # cohort-level buy-sell spread and long-only
    cohort_rows = []
    for date in dates[1:]:
        row = {"cohort": date}
        for sig in ("buy_id", "sell_id"):
            xs = [r for r in records if r["cohort"] == date and r["signal"] == sig]
            for h in (1, 5, 10, 20):
                a = [r[f"abn{h}"] for r in xs if r[f"abn{h}"] is not None]
                row[f"{sig}_abn{h}"] = round(statistics.mean(a), 5) if a else ""
                row[f"{sig}_n{h}"] = len(a)
            row[f"{sig}_car5"] = round(statistics.mean([r["car5"] for r in xs if r["car5"] is not None]), 5) if xs else ""
        if row.get("buy_id_abn5", "") != "" and row.get("sell_id_abn5", "") != "":
            row["spread5"] = round(row["buy_id_abn5"] - row["sell_id_abn5"], 5)
        cohort_rows.append(row)
    with Path(args.cohort_out).open("w", newline="", encoding="utf-8-sig") as f:
        fields = sorted({k for r in cohort_rows for k in r})
        w = csv.DictWriter(f, fieldnames=fields)
        w.writeheader()
        w.writerows(cohort_rows)

    print("\npooled:")
    for r in out_rows:
        print(f"  {r['signal']:<9} h={r['horizon']:>2} n={r['n']:>4} abn={r['abn_mean']:>7.2%} "
              f"med={r['abn_median']:>7.2%} t={r['t_naive']:>5.2f} cluster_t={r['t_cluster']} hit={r['hit']:.1%}")
    print("\ncohort buy-sell 5d spread:")
    for r in cohort_rows:
        print(f"  {r['cohort']} n={r.get('buy_id_n5')}/{r.get('sell_id_n5')} "
              f"buy={r.get('buy_id_abn5')} sell={r.get('sell_id_abn5')} spread={r.get('spread5')}")
    con.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
