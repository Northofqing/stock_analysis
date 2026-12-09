#!/usr/bin/env python3
"""按“个股 UPDATE_DATE 次日入场”的事件时间组合，对 CSI500/1000 的净超额。

这是策略 memo 的真实入场规则；calendar_backtest.py 用的是 cohort 最后披露日，偏保守。
"""
from __future__ import annotations

import csv
import json
import math
import sqlite3
import statistics
from collections import defaultdict
from pathlib import Path

MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
PANEL_DB = "data/sec_holders/sec_holders_panel.sqlite"
RAW = Path("data/sec_holders/raw")
COST = 0.0011 + 0.0010


def fnum(x):
    try:
        return float(x)
    except (TypeError, ValueError):
        return 0.0


def load_top10(date):
    out = {}
    for p in sorted((RAW / "top10" / date).glob("*.json")):
        try:
            d = json.loads(p.read_text())
        except Exception:
            continue
        rows = (d.get("result") or {}).get("data") or []
        nums = [fnum(r.get("HOLD_NUM")) for r in rows if fnum(r.get("HOLD_NUM")) > 0]
        ups = [str(r.get("UPDATE_DATE"))[:10] for r in rows if r.get("UPDATE_DATE")]
        out[p.stem] = {"threshold": min(nums) if nums else None, "update_date": max(ups) if ups else None}
    return out


def main():
    con = sqlite3.connect(PANEL_DB)
    con.row_factory = sqlite3.Row
    dates = con.execute("select v from meta where k='dates'").fetchone()[0].split(",")
    m = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
    trading = [r[0] for r in m.execute("select distinct date from stock_daily where date>='2024-09-01' order by date")]
    tidx = {d: i for i, d in enumerate(trading)}
    series = defaultdict(list)
    for c, d, p in m.execute("select code,date,pct_chg from stock_daily where date>='2024-09-01' and date<='2027-06-30'"):
        if p is not None:
            series[c].append((d, float(p)))

    def ret(code, ev, h):
        rows = [(d, p) for d, p in series.get(code, []) if d >= ev][: h + 1]
        if len(rows) < max(3, int((h + 1) * 0.7)):
            return None
        r = 1.0
        for _, p in rows:
            r *= 1 + p / 100
        return r - 1

    def idx(code, ev, h):
        return ret(code, ev, h)

    rows = []
    for i, date in enumerate(dates[1:], 1):
        prev = dates[i - 1]
        top_cur, top_prev = load_top10(date), load_top10(prev)
        es = list(con.execute("select * from holder_event where report_date=?", (date,)))
        by = defaultdict(list)
        for e in es:
            by[e["code"]].append(e)
        for code, evs in by.items():
            new = sum(1 for e in evs if e["classification"] == "new_visible")
            if new < 2:
                continue
            genuine = 0
            for e in evs:
                if e["classification"] != "new_visible":
                    continue
                t2 = top_prev.get(code, {}).get("threshold")
                if t2 and fnum(e["shares"]) > t2 * (1 + fnum(e["bonus"])):
                    genuine += 1
            ev = top_cur.get(code, {}).get("update_date")
            if not ev:
                continue
            for h in (5, 10):
                s = ret(code, ev, h)
                c5 = idx("000905", ev, h)
                c1 = idx("000852", ev, h)
                if s is None or c5 is None or c1 is None:
                    continue
                rows.append({"cohort": date, "code": code, "genuine": genuine >= 2,
                             "h": h, "stock": s, "csi500": c5, "csi1000": c1,
                             "excess500": s - c5 - COST, "excess1000": s - c1 - COST})
    con.close()
    m.close()

    out_path = Path("data/sec_holders/event_time_index.csv")
    with out_path.open("w", newline="", encoding="utf-8-sig") as f:
        w = csv.DictWriter(f, fieldnames=["cohort", "code", "genuine", "h", "stock",
                                          "csi500", "csi1000", "excess500", "excess1000"])
        w.writeheader()
        w.writerows(rows)
    print("wrote", out_path)

    print(f"{'group':<10} {'h':>2} {'n':>4} {'stock':>8} {'csi500':>8} {'ex500':>8} {'csi1000':>8} {'ex1000':>8} {'hit500':>7}")
    for grp, pred in (("all", lambda r: True), ("genuine", lambda r: r["genuine"])):
        for h in (5, 10):
            xs = [r for r in rows if r["h"] == h and pred(r)]
            if not xs:
                continue
            def mean(k):
                return statistics.mean([r[k] for r in xs])
            hit = sum(1 for r in xs if r["excess500"] > 0) / len(xs)
            print(f"{grp:<10} {h:>2} {len(xs):>4} {mean('stock'):>8.2%} {mean('csi500'):>8.2%} "
                  f"{mean('excess500'):>8.2%} {mean('csi1000'):>8.2%} {mean('excess1000'):>8.2%} {hit:>7.1%}")
    print("\nby cohort (genuine, h=10):")
    for date in dates[1:]:
        xs = [r for r in rows if r["cohort"] == date and r["h"] == 10 and r["genuine"]]
        if xs:
            print(f"  {date} n={len(xs)} stock={statistics.mean([r['stock'] for r in xs]):.2%} "
                  f"ex500={statistics.mean([r['excess500'] for r in xs]):.2%} "
                  f"ex1000={statistics.mean([r['excess1000'] for r in xs]):.2%}")


if __name__ == "__main__":
    main()
