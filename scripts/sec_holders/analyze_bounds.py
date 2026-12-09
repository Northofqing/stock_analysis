#!/usr/bin/env python3
"""用前十大流通股东的“第10名门槛”收紧 new_visible / exit 的主动区间。

逻辑：
- new_visible（Q3 首次可见）：
    Q2 该票第10名持股 = T2。若该组合 Q2 最多只有 T2 股（排第11+），
    则 Q3 持股 S 中至少有 max(0, S - T2) 是主动买入。
    lower = max(0, S - T2)，upper = S。
- exit（Q2 可见、Q3 不可见）：
    Q3 该票第10名持股 = T3。若 Q2 持股 P 要跌出前十，至少卖出
    max(0, P - T3) 股（否则仍会在前十）。
    lower = max(0, P - T3)，upper = P。
- matched：直接用 ΔShares（尚未剔除送转，报告中标注）。

输入：data/sec_holders/raw/top10/<date>/<code>.json
输出：data/sec_holders/bounds.csv
"""
from __future__ import annotations

import argparse
import csv
import json
import sqlite3
from collections import defaultdict
from pathlib import Path

MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
PIT_DB = "data/sec_holders/sec_holders_pit.sqlite"
AS_OF = "2026-09-30"


def fnum(x) -> float:
    try:
        return float(x)
    except (TypeError, ValueError):
        return 0.0


def load_close(codes: set[str]) -> dict[str, float]:
    con = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
    out: dict[str, float] = {}
    q = "select code, date, close from stock_daily where date <= ? and code in ({}) order by code, date".format(
        ",".join("?" for _ in codes)
    )
    for code, date, close in con.execute(q, [AS_OF, *sorted(codes)]):
        if close is not None:
            out[code] = float(close)
    con.close()
    return out


def load_bonus(codes: set[str]) -> dict[str, float]:
    """Q2→Q3 的每股送转合计（bonus_per_share）；用于剔除被动增股。"""
    con = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
    out: dict[str, float] = {}
    q = ("select code, sum(coalesce(json_extract(terms_json,'$.Distribution.bonus_per_share'),0)) "
         "from corporate_action where category='Distribution' and effective_on > '2026-06-30' "
         "and effective_on <= '2026-09-30' and code in ({}) group by code").format(
        ",".join("?" for _ in codes)
    )
    for code, bonus in con.execute(q, sorted(codes)):
        if bonus and float(bonus) > 0:
            out[code] = float(bonus)
    con.close()
    return out


def load_top10(raw: Path, date: str):
    """returns code -> {'threshold': x, 'update_date': y, 'rows': n, 'holders': set}"""
    out = {}
    for p in sorted((raw / "top10" / date).glob("*.json")):
        code = p.stem
        try:
            d = json.loads(p.read_text())
        except Exception:
            continue
        rows = (d.get("result") or {}).get("data") or []
        if not rows:
            out[code] = {"threshold": None, "update_date": None, "rows": 0, "holders": set()}
            continue
        nums = [fnum(r.get("HOLD_NUM")) for r in rows if fnum(r.get("HOLD_NUM")) > 0]
        threshold = min(nums) if nums else None
        updates = [str(r.get("UPDATE_DATE"))[:10] for r in rows if r.get("UPDATE_DATE")]
        holders = {str(r.get("HOLDER_NEW")) for r in rows if r.get("HOLDER_NEW")}
        out[code] = {
            "threshold": threshold,
            "update_date": max(updates) if updates else None,
            "rows": len(rows),
            "holders": holders,
        }
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--raw", default="data/sec_holders/raw")
    ap.add_argument("--pit", default=PIT_DB)
    ap.add_argument("--out", default="data/sec_holders/bounds.csv")
    args = ap.parse_args()

    con = sqlite3.connect(args.pit)
    con.row_factory = sqlite3.Row
    ind = {r["code"]: r["industry_l1"] or "未分类" for r in con.execute("select * from industry_map")}
    events = list(con.execute("select * from holder_event where report_date='2026-09-30'"))
    q3_raw = {r["code"]: r["shares"] for r in con.execute("select * from holder_raw where report_date='2026-09-30'")}
    codes = set(ind)
    close = load_close(codes)
    bonus = load_bonus(codes)
    q3_top = load_top10(Path(args.raw), "2026-09-30")
    q2_top = load_top10(Path(args.raw), "2026-06-30")

    agg = defaultdict(lambda: defaultdict(float))
    for e in events:
        l1 = ind.get(e["code"], "未分类")
        px = close.get(e["code"], 0.0)
        b = bonus.get(e["code"], 0.0)
        cls = e["classification"]
        if cls in ("increase", "decrease"):
            passive = fnum(e["prev_shares"]) * b
            agg[l1]["matched_passive_yi"] += passive * px / 1e8
            agg[l1]["matched_active_yi"] += (fnum(e["delta_shares"]) - passive) * px / 1e8
        elif cls == "new_visible":
            s = fnum(e["shares"])
            t2 = q2_top.get(e["code"], {}).get("threshold")
            lo = max(0.0, s - (t2 * (1 + b))) if t2 else 0.0
            agg[l1]["new_lower_yi"] += lo * px / 1e8
            agg[l1]["new_upper_yi"] += s * px / 1e8
            agg[l1]["new_n"] += 1
        elif cls == "exit":
            p = fnum(e["prev_shares"])
            t3 = q3_top.get(e["code"], {}).get("threshold")
            lo = max(0.0, p * (1 + b) - t3) if t3 else 0.0
            agg[l1]["exit_lower_yi"] += lo * px / 1e8
            agg[l1]["exit_upper_yi"] += p * px / 1e8
            agg[l1]["exit_n"] += 1

    rows = []
    for l1, x in agg.items():
        net_lo = x["matched_active_yi"] + x["new_lower_yi"] - x["exit_upper_yi"]
        net_hi = x["matched_active_yi"] + x["new_upper_yi"] - x["exit_lower_yi"]
        rows.append({
            "industry_l1": l1,
            "matched_active_yi": round(x["matched_active_yi"], 2),
            "matched_passive_yi": round(x["matched_passive_yi"], 2),
            "new_lower_yi": round(x["new_lower_yi"], 2),
            "new_upper_yi": round(x["new_upper_yi"], 2),
            "exit_lower_yi": round(x["exit_lower_yi"], 2),
            "exit_upper_yi": round(x["exit_upper_yi"], 2),
            "net_lower_yi": round(net_lo, 2),
            "net_upper_yi": round(net_hi, 2),
            "new_n": int(x["new_n"]), "exit_n": int(x["exit_n"]),
        })
    rows.sort(key=lambda r: -(r["net_upper_yi"] - r["net_lower_yi"]))
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    with out.open("w", newline="", encoding="utf-8-sig") as f:
        w = csv.DictWriter(f, fieldnames=list(rows[0].keys()))
        w.writeheader()
        w.writerows(rows)
    print("wrote", out)
    print(f"top10 coverage: Q3={len(q3_top)} Q2={len(q2_top)}")
    print(f"{'industry':<10} {'matched':>8} {'new_lo':>7} {'new_hi':>7} {'exit_lo':>8} {'exit_hi':>8} {'net_lo':>8} {'net_hi':>8}  n")
    for r in rows[:25]:
        print(f"{r['industry_l1']:<10} {r['matched_active_yi']:>8.1f} {r['new_lower_yi']:>7.1f} "
              f"{r['new_upper_yi']:>7.1f} {r['exit_lower_yi']:>8.1f} {r['exit_upper_yi']:>8.1f} "
              f"{r['net_lower_yi']:>8.1f} {r['net_upper_yi']:>8.1f}  {r['new_n']}/{r['exit_n']}")
    con.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
