#!/usr/bin/env python3
"""7 cohort 组合级变体测试（多组合同向/头部组合/纯 matched）。

不依赖 top10 门槛，先用固定披露日；用于判断精确 top10 面板是否值得等。
"""
from __future__ import annotations

import math
import sqlite3
import statistics
from collections import defaultdict
from pathlib import Path

MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
PANEL_DB = "data/sec_holders/sec_holders_panel.sqlite"
FIXED_EVENT = {
    "2024-12-31": "2025-04-30", "2025-03-31": "2025-04-30",
    "2025-06-30": "2025-08-31", "2025-09-30": "2025-10-31",
    "2025-12-31": "2026-04-30", "2026-03-31": "2026-04-30",
    "2026-06-30": "2026-08-31", "2026-09-30": "2026-10-31",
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
        raw = list(con.execute("select * from holder_raw where report_date=?", (date,)))
        by_code = defaultdict(list)
        for e in con.execute("select * from holder_event where report_date=?", (date,)):
            by_code[e["code"]].append(e)
        acc = defaultdict(float)
        for r in raw:
            acc[r["holder_name"]] += fnum(r["hold_market_cap"])
        top5 = {n for n, _ in sorted(acc.items(), key=lambda x: -x[1])[:5]}
        for code, es in by_code.items():
            new = sum(1 for e in es if e["classification"] == "new_visible")
            inc = sum(1 for e in es if e["classification"] == "increase")
            dec = sum(1 for e in es if e["classification"] == "decrease")
            ex = sum(1 for e in es if e["classification"] == "exit")
            top = any(e["holder_name"] in top5 and e["classification"] in ("new_visible", "increase") for e in es)
            c = {h: car(prices.get(code, []), ev, h) for h in (1, 5, 10, 20)}
            rows.append({"cohort": date, "code": code, "new": new, "inc": inc, "dec": dec, "exit": ex,
                         "multi2": new + inc >= 2, "single": new + inc == 1,
                         "top5": top, "pure_inc": inc > 0 and new == 0 and ex == 0,
                         "pure_dec": dec > 0 and new == 0 and ex == 0,
                         **{f"car{h}": c[h] for h in (1, 5, 10, 20)}})

    # 行业×size 基准：用 detail 市值当 size proxy
    size = defaultdict(float)
    for r in con.execute("select report_date, code, sum(hold_market_cap) v from holder_raw group by report_date, code"):
        size[(r["report_date"], r["code"])] = fnum(r["v"])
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
                bench[(r["cohort"], ind.get(r["code"], "未分类"), buckets.get((r["cohort"], r["code"]), "small"))].append(r[f"car{h}"])
        for r in rows:
            c = r[f"car{h}"]
            peers = bench.get((r["cohort"], ind.get(r["code"], "未分类"), buckets.get((r["cohort"], r["code"]), "small")), [])
            r[f"abn{h}"] = c - statistics.mean(peers) if (c is not None and peers) else None

    def spread(pred_buy, pred_sell, h):
        out = []
        for date in dates:
            b = [r[f"abn{h}"] for r in rows if r["cohort"] == date and pred_buy(r) and r[f"abn{h}"] is not None]
            s = [r[f"abn{h}"] for r in rows if r["cohort"] == date and pred_sell(r) and r[f"abn{h}"] is not None]
            if b and s:
                out.append(statistics.mean(b) - statistics.mean(s))
        return out

    print(f"{'variant':<24} {'mean5':>8} {'t5':>6} {'mean10':>8} {'t10':>6} {'mean20':>8} {'t20':>6}")
    variants = [
        ("multi2 vs single", lambda r: r["multi2"], lambda r: r["single"]),
        ("multi_inc>=2 vs single", lambda r: r["inc"] >= 2, lambda r: r["single"]),
        ("multi_new>=2 vs single", lambda r: r["new"] >= 2, lambda r: r["single"]),
        ("top5 vs non-top5", lambda r: r["top5"], lambda r: not r["top5"] and (r["new"] + r["inc"] + r["dec"] + r["exit"]) > 0),
        ("pure_inc vs pure_dec", lambda r: r["pure_inc"], lambda r: r["pure_dec"]),
        ("multi2+top5 vs rest", lambda r: r["multi2"] and r["top5"], lambda r: not r["top5"] and (r["new"] + r["inc"] + r["dec"] + r["exit"]) > 0),
    ]
    for name, pb, ps in variants:
        s5 = spread(pb, ps, 5)
        s10 = spread(pb, ps, 10)
        s20 = spread(pb, ps, 20)
        print(f"{name:<24} {statistics.mean(s5) if s5 else 0:>8.2%} {ct(s5) if ct(s5) is not None else 0:>6.2f} "
              f"{statistics.mean(s10) if s10 else 0:>8.2%} {ct(s10) if ct(s10) is not None else 0:>6.2f} "
              f"{statistics.mean(s20) if s20 else 0:>8.2%} {ct(s20) if ct(s20) is not None else 0:>6.2f}")

    print("\nmulti2 vs single by cohort (5d / 10d):")
    for date in dates:
        b5 = [r["abn5"] for r in rows if r["cohort"] == date and r["multi2"] and r["abn5"] is not None]
        s5c = [r["abn5"] for r in rows if r["cohort"] == date and r["single"] and r["abn5"] is not None]
        b10 = [r["abn10"] for r in rows if r["cohort"] == date and r["multi2"] and r["abn10"] is not None]
        s10c = [r["abn10"] for r in rows if r["cohort"] == date and r["single"] and r["abn10"] is not None]
        sp5 = statistics.mean(b5) - statistics.mean(s5c) if b5 and s5c else None
        sp10 = statistics.mean(b10) - statistics.mean(s10c) if b10 and s10c else None
        print(f"  {date} n={len(b5)}/{len(s5c)} spread5={sp5 if sp5 is not None else 0:.2%} "
              f"n10={len(b10)}/{len(s10c)} spread10={sp10 if sp10 is not None else 0:.2%}")

    print("\nmulti_new>=2 long-only (abs / net 0.11%):")
    cum5 = cum10 = 1.0
    for date in dates:
        xs = [r for r in rows if r["cohort"] == date and r["new"] >= 2]
        c5 = [r["car5"] for r in xs if r["car5"] is not None]
        c10 = [r["car10"] for r in xs if r["car10"] is not None]
        if not c5:
            continue
        m5 = statistics.mean(c5)
        m10 = statistics.mean(c10) if c10 else 0.0
        cum5 *= 1 + m5 - 0.0011
        cum10 *= 1 + m10 - 0.0011
        print(f"  {date} n={len(c5)} abs5={m5:.2%} net5={m5-0.0011:.2%} "
              f"abs10={m10:.2%} net10={m10-0.0011:.2%}")
    print(f"  cumulative net5={cum5-1:.2%} net10={cum10-1:.2%}")

    print("\nmulti_new>=2 own abnormal vs industry-size benchmark:")
    for h in (5, 10, 20):
        a = [r[f"abn{h}"] for r in rows if r["new"] >= 2 and r[f"abn{h}"] is not None]
        c = [r[f"car{h}"] for r in rows if r["new"] >= 2 and r[f"car{h}"] is not None]
        cohort_means = []
        for date in dates:
            ca = [r[f"abn{h}"] for r in rows if r["cohort"] == date and r["new"] >= 2 and r[f"abn{h}"] is not None]
            if ca:
                cohort_means.append(statistics.mean(ca))
        print(f"  h={h} n={len(a)} abn={statistics.mean(a) if a else 0:.2%} "
              f"t_cluster={ct(cohort_means) if ct(cohort_means) is not None else 0:.2f} "
              f"car={statistics.mean(c) if c else 0:.2%}")
        if c:
            s = sorted(c)
            trim = s[max(0, int(len(s) * 0.05)): max(1, len(s) - int(len(s) * 0.05))]
            print(f"      car median={statistics.median(c):.2%} hit={sum(1 for x in c if x>0)/len(c):.1%} "
                  f"trim5={statistics.mean(trim):.2%} min={min(c):.2%} max={max(c):.2%}")
    con.close()


if __name__ == "__main__":
    main()
