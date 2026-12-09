#!/usr/bin/env python3
"""7 cohort 快速面板测试（聚合口径，固定披露日）。

这是 top10 精确门槛面板抓取完成前的“先看方向”版本：
- 信号：东财股票级汇总 HOLDCHA/HOLDCHA_NUM
  buy = 增仓/新进 且 HOLDCHA_NUM>0
  sell = 减仓 且 HOLDCHA_NUM<0
- 事件日：按报告期法定披露截止日近似
- CAR 1/5/10/20；行业×规模基准；按 cohort 聚类
- 结论只用于判断“是否值得等精确面板”，不作为最终策略结论。
"""
from __future__ import annotations

import csv
import math
import sqlite3
import statistics
from collections import defaultdict
from pathlib import Path

MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
PANEL_DB = "data/sec_holders/sec_holders_panel.sqlite"
FIXED_EVENT = {
    "2024-12-31": "2025-04-30",
    "2025-03-31": "2025-04-30",
    "2025-06-30": "2025-08-31",
    "2025-09-30": "2025-10-31",
    "2025-12-31": "2026-04-30",
    "2026-03-31": "2026-04-30",
    "2026-06-30": "2026-08-31",
    "2026-09-30": "2026-10-31",
}


def fnum(x):
    try:
        return float(x)
    except (TypeError, ValueError):
        return 0.0


def load_prices(codes):
    con = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
    q = ("select code,date,pct_chg,is_suspended from stock_daily "
         "where date>='2024-09-01' and date<='2027-06-30' and code in ({}) "
         "order by code,date").format(",".join("?" for _ in codes))
    out = defaultdict(list)
    for c, d, p, s in con.execute(q, sorted(codes)):
        if p is not None:
            out[c].append((d, float(p), int(s or 0)))
    con.close()
    return out


def car(series, ev, h):
    rows = [(d, p) for d, p, s in series if d >= ev and s == 0]
    if len(rows) < max(3, int((h + 1) * 0.7)):
        return None
    return sum(p / 100 for _, p in rows[: h + 1])


def ct(xs):
    xs = [x for x in xs if x is not None]
    if len(xs) < 2:
        return None
    sd = statistics.stdev(xs)
    return statistics.mean(xs) / (sd / math.sqrt(len(xs))) if sd else None


def main():
    con = sqlite3.connect(PANEL_DB)
    con.row_factory = sqlite3.Row
    dates = con.execute("select v from meta where k='dates'").fetchone()[0].split(",")
    ind = {r["code"]: r["industry_l1"] or "未分类" for r in con.execute("select * from industry_map")}
    prices = load_prices(set(ind))

    rows = []
    for date in dates:
        ev = FIXED_EVENT[date]
        sp = {r["code"]: r for r in con.execute("select * from stock_period where report_date=?", (date,))}
        # 只测当期有社保的股票；no_social 不作主对照
        for code, r in sp.items():
            hc = r["holdcha"] or ""
            hn = fnum(r["holdcha_num"])
            if hc in ("增仓", "新进") and hn > 0:
                sig = "buy"
            elif hc == "减仓" and hn < 0:
                sig = "sell"
            else:
                sig = "ambig"
            c = {h: car(prices.get(code, []), ev, h) for h in (1, 5, 10, 20)}
            rows.append({"cohort": date, "code": code, "signal": sig, "industry": ind.get(code, "未分类"),
                         "holdcha": hc, "holdcha_num": hn,
                         **{f"car{h}": c[h] for h in (1, 5, 10, 20)}})

    # 行业×规模基准（用 hold_value 当 size proxy）
    size = {}
    for date in dates:
        for r in con.execute("select code, hold_value from stock_period where report_date=?", (date,)):
            size[(date, r["code"])] = fnum(r["hold_value"])
    buckets = {}
    for date in dates:
        vals = sorted(v for (d, c), v in size.items() if d == date and v > 0)
        q1 = vals[len(vals) // 3] if vals else 0
        q2 = vals[2 * len(vals) // 3] if vals else 0
        for (d, c), v in size.items():
            if d == date:
                buckets[(d, c)] = "small" if v <= q1 else "mid" if v <= q2 else "large"
    for h in (1, 5, 10, 20):
        bench = defaultdict(list)
        for r in rows:
            if r[f"car{h}"] is not None:
                bench[(r["cohort"], r["industry"], buckets.get((r["cohort"], r["code"]), "small"))].append(r[f"car{h}"])
        for r in rows:
            c = r[f"car{h}"]
            peers = bench.get((r["cohort"], r["industry"], buckets.get((r["cohort"], r["code"]), "small")), [])
            r[f"abn{h}"] = c - statistics.mean(peers) if (c is not None and peers) else None

    print(f"{'cohort':<12} {'buy_n':>5} {'sell_n':>6} {'buy_abn5':>9} {'sell_abn5':>10} {'spread5':>8} "
          f"{'spread10':>9} {'spread20':>9} {'buy_car5':>9}")
    spreads = []
    spreads10 = []
    spreads20 = []
    for date in dates:
        b = [r for r in rows if r["cohort"] == date and r["signal"] == "buy"]
        s = [r for r in rows if r["cohort"] == date and r["signal"] == "sell"]
        ba = [r["abn5"] for r in b if r["abn5"] is not None]
        sa = [r["abn5"] for r in s if r["abn5"] is not None]
        ba10 = [r["abn10"] for r in b if r["abn10"] is not None]
        sa10 = [r["abn10"] for r in s if r["abn10"] is not None]
        ba20 = [r["abn20"] for r in b if r["abn20"] is not None]
        sa20 = [r["abn20"] for r in s if r["abn20"] is not None]
        bc5 = [r["car5"] for r in b if r["car5"] is not None]
        spread = statistics.mean(ba) - statistics.mean(sa) if ba and sa else None
        spread10 = statistics.mean(ba10) - statistics.mean(sa10) if ba10 and sa10 else None
        spread20 = statistics.mean(ba20) - statistics.mean(sa20) if ba20 and sa20 else None
        spreads.append(spread)
        spreads10.append(spread10)
        spreads20.append(spread20)
        print(f"{date:<12} {len(ba):>5} {len(sa):>6} {statistics.mean(ba) if ba else 0:>9.2%} "
              f"{statistics.mean(sa) if sa else 0:>10.2%} {spread if spread is not None else 0:>8.2%} "
              f"{spread10 if spread10 is not None else 0:>9.2%} {spread20 if spread20 is not None else 0:>9.2%} "
              f"{statistics.mean(bc5) if bc5 else 0:>9.2%}")
    print("mean spread5", statistics.mean([x for x in spreads if x is not None]) if spreads else None,
          "cluster_t", ct(spreads))
    print("mean spread10", statistics.mean([x for x in spreads10 if x is not None]) if spreads10 else None,
          "cluster_t", ct(spreads10))
    print("mean spread20", statistics.mean([x for x in spreads20 if x is not None]) if spreads20 else None,
          "cluster_t", ct(spreads20))

    # 5d long-only buy 绝对与净
    print("\n5d long-only buy (absolute / net 0.11%):")
    for date in dates:
        b = [r for r in rows if r["cohort"] == date and r["signal"] == "buy"]
        c = [r["car5"] for r in b if r["car5"] is not None]
        if c:
            print(f"  {date} n={len(c)} gross={statistics.mean(c):.2%} net={statistics.mean(c)-0.0011:.2%}")
    con.close()


if __name__ == "__main__":
    main()
