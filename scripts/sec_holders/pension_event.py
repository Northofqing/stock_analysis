#!/usr/bin/env python3
"""社保 + 基本养老 + 养老金产品：合并信号的事件时间收益（诊断）。

口径：
- 新进 = 当期 top10 出现、上期 top10 未出现
- genuine = 新进持股 > 上期第 10 名门槛（暂不扣送转，bonus=0；仅诊断）
- 事件日 = 个股当期 top10 最大 UPDATE_DATE；收益 close-to-close；成本 0.21%
"""
from __future__ import annotations

import json
import sqlite3
import statistics
from collections import defaultdict
from pathlib import Path

RAW = Path("data/sec_holders/raw/top10")
MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
PANEL = "data/sec_holders/sec_holders_panel.sqlite"
COST = 0.0021


def fnum(x):
    try:
        return float(x)
    except (TypeError, ValueError):
        return 0.0


def load(date):
    out = {}
    for p in sorted((RAW / date).glob("*.json")):
        try:
            d = json.loads(p.read_text())
        except Exception:
            continue
        rows = (d.get("result") or {}).get("data") or []
        hs = []
        for r in rows:
            n = r.get("HOLDER_NAME") or ""
            if "社保" in n:
                cat = "social"
            elif "基本养老" in n:
                cat = "pension"
            elif "养老金产品" in n:
                cat = "product"
            else:
                continue
            hs.append((n, cat, fnum(r.get("HOLD_NUM"))))
        nums = [fnum(r.get("HOLD_NUM")) for r in rows if fnum(r.get("HOLD_NUM")) > 0]
        ups = [str(r.get("UPDATE_DATE"))[:10] for r in rows if r.get("UPDATE_DATE")]
        out[p.stem] = {"holders": hs, "threshold": min(nums) if nums else None,
                       "update": max(ups) if ups else None}
    return out


def main():
    con = sqlite3.connect(PANEL)
    dates = con.execute("select v from meta where k='dates'").fetchone()[0].split(",")
    con.close()
    m = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
    series = defaultdict(list)
    for c, d, p in m.execute("select code,date,pct_chg from stock_daily where date>='2024-09-01' and date<='2027-06-30' and pct_chg is not null"):
        series[c].append((d, float(p)))

    def ret(code, ev, h):
        rows = [(d, p) for d, p in series.get(code, []) if d >= ev][: h + 1]
        if len(rows) < max(3, int((h + 1) * 0.7)):
            return None
        r = 1.0
        for _, p in rows:
            r *= 1 + p / 100
        return r - 1

    rows = []
    for i, date in enumerate(dates[1:], 1):
        prev = dates[i - 1]
        cur, pre = load(date), load(prev)
        for code, v in cur.items():
            if not v["holders"]:
                continue
            pv = pre.get(code, {})
            prev_names = {n for n, _, _ in pv.get("holders", [])}
            t2 = pv.get("threshold")
            sg = pg = prg = 0
            for n, cat, sh in v["holders"]:
                if n in prev_names:
                    continue
                gen = bool(t2 and sh > t2)
                if cat == "social":
                    sg += int(gen)
                elif cat == "pension":
                    pg += int(gen)
                else:
                    prg += int(gen)
            combined = sg + pg + prg
            if combined < 2:
                continue
            ev = v.get("update")
            if not ev:
                continue
            for h in (5, 10):
                s = ret(code, ev, h)
                c5 = ret("000905", ev, h)
                c1 = ret("000852", ev, h)
                if s is None or c5 is None or c1 is None:
                    continue
                rows.append({"cohort": date, "code": code, "social_gen": sg,
                             "pension_gen": pg + prg, "combined": combined, "h": h,
                             "stock": s, "csi500": c5, "csi1000": c1,
                             "excess500": s - c5 - COST, "excess1000": s - c1 - COST})
    m.close()

    print(f"{'group':<22} {'h':>2} {'n':>4} {'stock':>8} {'csi500':>8} {'ex500':>8} {'hit500':>7} {'csi1000':>8} {'ex1000':>8}")
    groups = (("all_combined", lambda r: True),
              ("social_gen", lambda r: r["social_gen"] >= 2),
              ("pension_only", lambda r: r["social_gen"] < 2),
              ("both", lambda r: r["social_gen"] >= 2 and r["pension_gen"] >= 1))
    for name, pred in groups:
        for h in (5, 10):
            xs = [r for r in rows if r["h"] == h and pred(r)]
            if not xs:
                continue
            def mean(k):
                return statistics.mean([r[k] for r in xs])
            hit = sum(1 for r in xs if r["excess500"] > 0) / len(xs)
            print(f"{name:<22} {h:>2} {len(xs):>4} {mean('stock'):>8.2%} {mean('csi500'):>8.2%} "
                  f"{mean('excess500'):>8.2%} {hit:>7.1%} {mean('csi1000'):>8.2%} {mean('excess1000'):>8.2%}")


if __name__ == "__main__":
    main()
