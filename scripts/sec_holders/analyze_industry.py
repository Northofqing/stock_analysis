#!/usr/bin/env python3
"""2026Q3 社保组合：行业归因 + 组合画像（第一版，Tier B）。

- 数据：data/sec_holders/sec_holders_pit.sqlite
- 价格：主库 stock_daily 的 2026-09-30 收盘（缺失取之前最近交易日）
- 口径：
  * Q3 visible value = 组合明细 HOLD_MARKET_CAP 合计
  * active value = 仅在 Q2/Q3 都可见的组合上，ΔShares × Q3 close
  * new_visible 不进入 active；单独列，表示“本期进入前十”
  * exit 单独列，表示“本期退出前十”，不等于全部清仓
"""
from __future__ import annotations

import argparse
import csv
import sqlite3
import statistics
from collections import defaultdict
from pathlib import Path

MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
PIT_DB = "data/sec_holders/sec_holders_pit.sqlite"
AS_OF = "2026-09-30"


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


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--pit", default=PIT_DB)
    ap.add_argument("--out", default="data/sec_holders/industry_attribution.csv")
    args = ap.parse_args()

    con = sqlite3.connect(args.pit)
    con.row_factory = sqlite3.Row

    q3 = list(con.execute("select * from holder_raw where report_date='2026-09-30'"))
    events = list(con.execute("select * from holder_event where report_date='2026-09-30'"))
    ind = {r["code"]: (r["industry_l1"] or "未分类", r["industry_l2"] or "", r["industry_l3"] or "")
           for r in con.execute("select * from industry_map")}
    codes = {r["code"] for r in q3}
    close = load_close(codes)

    # 估算每只票的自由流通市值：用组合市值 / 组合占流通股比例，取中位数。
    ff_samples: dict[str, list[float]] = defaultdict(list)
    for r in q3:
        ratio = r["free_shares_ratio"]
        mc = r["hold_market_cap"]
        if ratio and ratio > 0 and mc:
            ff_samples[r["code"]].append(float(mc) / (float(ratio) / 100.0))
    ff_cap = {c: statistics.median(v) for c, v in ff_samples.items() if v}

    # 行业聚合
    rows = defaultdict(lambda: {
        "q3_rows": 0, "q3_stocks": set(), "q3_value": 0.0,
        "increase": 0, "decrease": 0, "unchanged": 0,
        "new_visible": 0, "exit": 0,
        "active_value": 0.0, "new_value": 0.0, "exit_value": 0.0,
    })
    for r in q3:
        l1 = ind.get(r["code"], ("未分类", "", ""))[0]
        x = rows[l1]
        x["q3_rows"] += 1
        x["q3_stocks"].add(r["code"])
        x["q3_value"] += float(r["hold_market_cap"] or 0)
    for e in events:
        l1 = ind.get(e["code"], ("未分类", "", ""))[0]
        x = rows[l1]
        x[e["classification"]] += 1
        px = close.get(e["code"], 0.0)
        if e["classification"] in ("increase", "decrease"):
            x["active_value"] += float(e["delta_shares"] or 0) * px
        elif e["classification"] == "new_visible":
            # 用 Q3 该组合市值（已存于 holder_raw）作为“若为新建仓”的上界
            q = con.execute(
                "select hold_market_cap from holder_raw where report_date='2026-09-30' and code=? and holder_code=?",
                (e["code"], e["holder_code"]),
            ).fetchone()
            x["new_value"] += float(q[0] or 0) if q else 0.0
        elif e["classification"] == "exit":
            x["exit_value"] += float(e["prev_shares"] or 0) * px

    total_value = sum(x["q3_value"] for x in rows.values())
    total_ff = sum(ff_cap.get(c, 0.0) for c in codes)
    out_rows = []
    for l1, x in rows.items():
        ff = sum(ff_cap.get(c, 0.0) for c in x["q3_stocks"])
        social_w = x["q3_value"] / total_value if total_value else 0.0
        market_w = ff / total_ff if total_ff else 0.0
        out_rows.append({
            "industry_l1": l1,
            "q3_stocks": len(x["q3_stocks"]),
            "q3_rows": x["q3_rows"],
            "q3_value_yi": round(x["q3_value"] / 1e8, 2),
            "social_weight_pct": round(social_w * 100, 2),
            "market_weight_pct": round(market_w * 100, 2),
            "overweight_pp": round((social_w - market_w) * 100, 2),
            "active_value_yi": round(x["active_value"] / 1e8, 2),
            "new_visible_value_yi": round(x["new_value"] / 1e8, 2),
            "exit_value_yi": round(x["exit_value"] / 1e8, 2),
            "increase": x["increase"], "decrease": x["decrease"],
            "unchanged": x["unchanged"], "new_visible": x["new_visible"], "exit": x["exit"],
        })
    out_rows.sort(key=lambda r: -r["q3_value_yi"])

    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    with out.open("w", newline="", encoding="utf-8-sig") as f:
        w = csv.DictWriter(f, fieldnames=list(out_rows[0].keys()))
        w.writeheader()
        w.writerows(out_rows)
    print("wrote", out, "rows", len(out_rows))
    print(f"total visible value: {total_value/1e8:.2f} 亿; total ff cap estimate: {total_ff/1e8:.0f} 亿")
    print("\nTop 12 by Q3 visible value:")
    for r in out_rows[:12]:
        print(f"  {r['industry_l1']:<8} value={r['q3_value_yi']:>8.1f}亿  social_w={r['social_weight_pct']:>5.1f}%  "
              f"mkt_w={r['market_weight_pct']:>5.1f}%  OW={r['overweight_pp']:>5.1f}pp  "
              f"active={r['active_value_yi']:>8.1f}亿  new={r['new_visible_value_yi']:>7.1f}亿  "
              f"n={r['q3_rows']} new={r['new_visible']} exit={r['exit']}")
    print("\nTop 8 by active value:")
    for r in sorted(out_rows, key=lambda r: -r["active_value_yi"])[:8]:
        print(f"  {r['industry_l1']:<8} active={r['active_value_yi']:>8.1f}亿  "
              f"inc={r['increase']} dec={r['decrease']}  q3={r['q3_value_yi']:.1f}亿")
    print("\nTop 8 by overweight:")
    for r in sorted(out_rows, key=lambda r: -r["overweight_pp"])[:8]:
        print(f"  {r['industry_l1']:<8} OW={r['overweight_pp']:>6.1f}pp  social_w={r['social_weight_pct']:.1f}%  "
              f"mkt_w={r['market_weight_pct']:.1f}%  value={r['q3_value_yi']:.1f}亿")
    con.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
