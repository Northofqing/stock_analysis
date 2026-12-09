#!/usr/bin/env python3
"""买点/卖点的可观测特征与事后收益（不是账户真实理由）。

对每个可见买/卖点计算：
- prior20/60：披露前 20/60 个交易日涨跌幅
- post20/60：披露后 20/60 个交易日涨跌幅，及相对中证 500 的超额
- amount20：前 20 日日均成交额
- industry：行业
输出 event_features.csv / feature_summary.csv
"""
from __future__ import annotations

import csv
import sqlite3
import statistics
from collections import defaultdict
from pathlib import Path

MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
PANEL = "data/sec_holders/sec_holders_panel.sqlite"
EVENTS = "data/sec_holders/account_buy_sell_events.csv"
OUT = Path("data/sec_holders")


class Px:
    def __init__(self):
        self.con = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
        self.trading = [r[0] for r in self.con.execute(
            "select distinct date from stock_daily where date>='2021-08-02' order by date")]
        self.idx = {d: i for i, d in enumerate(self.trading)}
        self.cache = {}

    def s(self, code):
        if code not in self.cache:
            self.cache[code] = {
                d: (float(p), float(a or 0)) for d, p, a in self.con.execute(
                    "select date,pct_chg,amount from stock_daily where code=? and pct_chg is not null", (code,)
                )
            }
        return self.cache[code]

    def ret(self, code, start_i, end_i):
        s = self.s(code)
        if start_i is None or end_i is None or end_i <= start_i:
            return None
        r = 1.0
        n = 0
        for d in self.trading[start_i: end_i + 1]:
            if d in s:
                r *= 1 + s[d][0] / 100
                n += 1
        return r - 1 if n else None

    def amt(self, code, end_i, n=20):
        s = self.s(code)
        vals = [s[d][1] for d in self.trading[max(0, end_i - n + 1): end_i + 1] if d in s]
        return statistics.mean(vals) if vals else None


def main():
    px = Px()
    con = sqlite3.connect(PANEL)
    ind = {r[0]: r[1] or "未分类" for r in con.execute("select code, industry_l1 from industry_map")}
    con.close()
    rows = list(csv.DictReader(open(EVENTS, encoding="utf-8-sig")))
    out = []
    for r in rows:
        td = r["trade_date"]
        i = px.idx.get(td)
        if i is None:
            continue
        p20 = px.ret(r["code"], i - 20, i - 1)
        p60 = px.ret(r["code"], i - 60, i - 1)
        f20 = px.ret(r["code"], i, i + 20)
        f60 = px.ret(r["code"], i, i + 60)
        c20 = px.ret("000905", i, i + 20)
        c60 = px.ret("000905", i, i + 60)
        out.append({
            "holder": r["holder"], "type": r["type"], "code": r["code"], "name": r["name"],
            "action": r["action"], "genuine_new": r["genuine_new"], "trade_date": td,
            "industry": ind.get(r["code"], "未分类"),
            "prior20": p20, "prior60": p60, "post20": f20, "post60": f60,
            "excess20": (f20 - c20) if (f20 is not None and c20 is not None) else None,
            "excess60": (f60 - c60) if (f60 is not None and c60 is not None) else None,
            "amount20": px.amt(r["code"], i - 1),
        })
    p = OUT / "event_features.csv"
    with p.open("w", newline="", encoding="utf-8-sig") as f:
        w = csv.DictWriter(f, fieldnames=list(out[0].keys()))
        w.writeheader(); w.writerows(out)
    print("wrote", p, len(out))

    def mean(xs):
        xs = [x for x in xs if x is not None]
        return statistics.mean(xs) if xs else None

    print(f"{'action':<12} {'n':>5} {'prior20':>8} {'prior60':>8} {'post20':>8} {'excess20':>9} {'post60':>8} {'excess60':>9} {'amt20亿':>8}")
    for act in ("new_visible", "increase", "decrease", "exit"):
        xs = [r for r in out if r["action"] == act]
        if not xs:
            continue
        print(f"{act:<12} {len(xs):>5} {mean([r['prior20'] for r in xs]):>8.2%} {mean([r['prior60'] for r in xs]):>8.2%} "
              f"{mean([r['post20'] for r in xs]):>8.2%} {mean([r['excess20'] for r in xs]):>9.2%} "
              f"{mean([r['post60'] for r in xs]):>8.2%} {mean([r['excess60'] for r in xs]):>9.2%} "
              f"{mean([r['amount20'] for r in xs])/1e8:>8.2f}")
    print("\nby industry, buys (new+increase) top 12 by n:")
    g = defaultdict(list)
    for r in out:
        if r["action"] in ("new_visible", "increase"):
            g[r["industry"]].append(r)
    for k, xs in sorted(g.items(), key=lambda kv: -len(kv[1]))[:12]:
        print(f"  {k:<12} n={len(xs):<4} prior60={mean([r['prior60'] for r in xs]):>7.2%} "
              f"post20={mean([r['post20'] for r in xs]):>7.2%} excess20={mean([r['excess20'] for r in xs]):>7.2%}")


if __name__ == "__main__":
    main()
