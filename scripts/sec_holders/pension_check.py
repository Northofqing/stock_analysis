#!/usr/bin/env python3
"""诊断：把 top10 里的基本养老保险基金/养老金产品并进信号，看看漏了多少。

只做计数，不做收益；用于回答“数据是不是不全、社保还是养老金”。
"""
from __future__ import annotations

import json
import sqlite3
from collections import defaultdict
from pathlib import Path

RAW = Path("data/sec_holders/raw/top10")
PANEL = "data/sec_holders/sec_holders_panel.sqlite"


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
    print(f"{'cohort':<12} {'social_new':>10} {'social_gen':>10} {'comb_new':>9} {'comb_gen':>9} {'pension_only':>12} {'social_plus_pension':>18}")
    for i, date in enumerate(dates[1:], 1):
        prev = dates[i - 1]
        cur, pre = load(date), load(prev)
        s_new = s_gen = c_new = c_gen = p_only = overlap = 0
        for code, v in cur.items():
            if not v["holders"]:
                continue
            pv = pre.get(code, {})
            prev_names = {n for n, _, _ in pv.get("holders", [])}
            t2 = pv.get("threshold")
            sn = sg = pn = pg = prn = prg = 0
            for n, cat, sh in v["holders"]:
                if n in prev_names:
                    continue
                gen = bool(t2 and sh > t2)
                if cat == "social":
                    sn += 1; sg += int(gen)
                elif cat == "pension":
                    pn += 1; pg += int(gen)
                else:
                    prn += 1; prg += int(gen)
            if sn >= 2: s_new += 1
            if sg >= 2: s_gen += 1
            cn = sn + pn + prn
            cg = sg + pg + prg
            if cn >= 2: c_new += 1
            if cg >= 2: c_gen += 1
            if pn + prn >= 2 and sn < 2: p_only += 1
            if sn >= 2 and pn + prn >= 1: overlap += 1
        print(f"{date:<12} {s_new:>10} {s_gen:>10} {c_new:>9} {c_gen:>9} {p_only:>12} {overlap:>18}")


if __name__ == "__main__":
    main()
