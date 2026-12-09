#!/usr/bin/env python3
"""把 2026Q3 社保信号当策略的快速可行性探针（exploratory，不是回测）。

测试：
- 持有 1/5/10/20 日，行业×规模基准的异常收益
- social_buy_id vs social_sell_id
- 纯 matched 增持（无 new_visible）vs 纯 matched 减持
- 多组合同向（>=2 个组合新进/增持）vs 单组合
- 头部组合（一一四/一零三/一一三/一一八/四一三）参与 vs 其他
- 事件日涨跌方向条件
- 扣 0.11% 单边往返成本后的净超额

注意：单季度 cohort，披露日集中；以下 t 只作描述，不是可上线的显著性。
"""
from __future__ import annotations

import csv
import math
import sqlite3
import statistics
from collections import defaultdict

MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
PIT_DB = "data/sec_holders/sec_holders_pit.sqlite"
CSV = "data/sec_holders/event_study.csv"
TOP5 = {
    "全国社保基金一一四组合", "全国社保基金一零三组合", "全国社保基金一一三组合",
    "全国社保基金一一八组合", "全国社保基金四一三组合",
}


def fnum(x) -> float:
    try:
        return float(x)
    except (TypeError, ValueError):
        return 0.0


def load_prices(codes):
    con = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
    q = ("select code,date,pct_chg,is_suspended from stock_daily where date>='2026-09-01' "
         "and date<='2027-03-31' and code in ({}) order by code,date").format(",".join("?" for _ in codes))
    out = defaultdict(list)
    for code, date, pct, susp in con.execute(q, sorted(codes)):
        if pct is not None:
            out[code].append((date, float(pct), int(susp or 0)))
    con.close()
    return out


def car(series, event_date, h):
    rows = [(d, p) for d, p, s in series if d >= event_date and s == 0]
    if len(rows) < max(3, int((h + 1) * 0.7)):
        return None
    return sum(p / 100.0 for _, p in rows[: h + 1])


def stats(xs):
    xs = [x for x in xs if x is not None]
    if not xs:
        return (0, 0.0, 0.0, 0.0, 0.0)
    n = len(xs)
    m = statistics.mean(xs)
    med = statistics.median(xs)
    sd = statistics.stdev(xs) if n > 1 else 0.0
    t = m / (sd / math.sqrt(n)) if sd else 0.0
    win = sum(1 for x in xs if x > 0) / n
    return (n, m, med, t, win)


def main():
    rows = list(csv.DictReader(open(CSV, encoding="utf-8-sig")))
    codes = {r["code"] for r in rows}
    prices = load_prices(codes)

    con = sqlite3.connect(PIT_DB)
    top5_codes = set()
    for code, name, cls in con.execute(
        "select code,holder_name,classification from holder_event where report_date='2026-09-30'"
    ):
        if name in TOP5 and cls in ("new_visible", "increase"):
            top5_codes.add(code)
    con.close()

    # horizons
    for h in (1, 5, 10, 20):
        for r in rows:
            r[f"car{h}"] = car(prices.get(r["code"], []), r["event_date"], h)
        # industry x size benchmark
        bench = defaultdict(list)
        for r in rows:
            if r.get(f"car{h}") is not None:
                bench[(r["industry"], r["size_bucket"])].append(r[f"car{h}"])
        for r in rows:
            c = r.get(f"car{h}")
            peers = bench.get((r["industry"], r["size_bucket"]), [])
            r[f"abn{h}"] = (c - statistics.mean(peers)) if (c is not None and peers) else None

    def group(name, pred):
        xs = [r for r in rows if pred(r)]
        return name, xs

    groups = [
        group("buy_id", lambda r: r["signal"] == "social_buy_id"),
        group("sell_id", lambda r: r["signal"] == "social_sell_id"),
        group("no_social", lambda r: r["signal"] == "no_social"),
        group("pure_inc", lambda r: int(r["inc"]) > 0 and int(r["new"]) == 0 and int(r["exit"]) == 0),
        group("pure_dec", lambda r: int(r["dec"]) > 0 and int(r["exit"]) == 0 and int(r["new"]) == 0),
        group("multi2+", lambda r: int(r["new"]) + int(r["inc"]) >= 2),
        group("single1", lambda r: int(r["new"]) + int(r["inc"]) == 1),
        group("top5", lambda r: r["code"] in top5_codes),
    ]

    print("horizon  group      n     abn_mean  abn_med   t     win")
    for h in (1, 5, 10, 20):
        for name, xs in groups:
            a = [r.get(f"abn{h}") for r in xs]
            n, m, med, t, win = stats(a)
            print(f"{h:>2}d     {name:<10} {n:>3}   {m:>8.2%} {med:>8.2%} {t:>6.2f} {win:>6.1%}")
        print()

    # long-short buy - sell, net of 0.22% round trip (both legs)
    print("long-short buy_id - sell_id (gross / net 0.22%):")
    for h in (1, 5, 10, 20):
        b = [r.get(f"abn{h}") for r in groups[0][1] if r.get(f"abn{h}") is not None]
        s = [r.get(f"abn{h}") for r in groups[1][1] if r.get(f"abn{h}") is not None]
        if not b or not s:
            continue
        diff = statistics.mean(b) - statistics.mean(s)
        se = math.sqrt(statistics.variance(b) / len(b) + statistics.variance(s) / len(s))
        print(f"  {h:>2}d diff={diff:>7.2%} net={diff-0.0022:>7.2%} t={diff/se:>6.2f} n={len(b)}/{len(s)}")

    # long-only buy_id, net 0.11%
    print("\nlong-only buy_id vs 0, net 0.11% round trip:")
    for h in (1, 5, 10, 20):
        b = [r.get(f"abn{h}") for r in groups[0][1] if r.get(f"abn{h}") is not None]
        if b:
            m = statistics.mean(b)
            print(f"  {h:>2}d gross={m:>7.2%} net={m-0.0011:>7.2%}")


if __name__ == "__main__":
    main()
