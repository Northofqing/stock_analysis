#!/usr/bin/env python3
"""决定性小实验：multi_new>=2 的收益是“真新买”还是“挤进前十”？

只抓 multi_new>=2 股票的当期/上期 top10（~100 只 × 2），不等全量 top10。
输出 genuine vs rank 的 CAR 5/10/20 与差异。
"""
from __future__ import annotations

import json
import math
import sqlite3
import statistics
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path

import sys
sys.path.insert(0, "scripts/sec_holders")
import fetch_top10 as ft

MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
PANEL_DB = "data/sec_holders/sec_holders_panel.sqlite"
RAW = Path("data/sec_holders/raw")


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


def main():
    con = sqlite3.connect(PANEL_DB)
    con.row_factory = sqlite3.Row
    dates = con.execute("select v from meta where k='dates'").fetchone()[0].split(",")
    ind = {r["code"]: r["industry_l1"] or "未分类" for r in con.execute("select * from industry_map")}
    prices = load_prices(set(ind))

    # secucode 映射
    secucode = {}
    for p in sorted(RAW.glob("list/*/page-*.json")):
        for r in json.loads(p.read_text()).get("data") or []:
            c, sc = str(r.get("SECURITY_CODE")), r.get("SECUCODE")
            if c and sc:
                secucode[c] = sc

    # 目标：每个 cohort new>=2 的股票
    targets = set()
    for date in dates[1:]:
        q = con.execute("select code, count(*) n from holder_event where report_date=? and classification='new_visible' group by code", (date,))
        for code, n in q:
            if n >= 2:
                targets.add((date, code))
    print("target stock-cohorts", len(targets), flush=True)

    # 补 top10（当期 + 上期）
    need = set()
    for date, code in targets:
        prev = dates[dates.index(date) - 1]
        need.add((date, code))
        need.add((prev, code))
    missing = [(d, c) for d, c in need if not (RAW / "top10" / d / f"{c}.json").exists()]
    print("missing top10", len(missing), flush=True)
    with (RAW / "manifest.jsonl").open("a", encoding="utf-8") as mf:
        with ThreadPoolExecutor(max_workers=4) as ex:
            futs = {ex.submit(ft.one, d, c, secucode.get(c, ""), RAW / "top10", 0.15, False): (d, c) for d, c in missing}
            for i, fut in enumerate(as_completed(futs), 1):
                d, c = futs[fut]
                try:
                    rec = fut.result()
                    if rec:
                        mf.write(json.dumps(rec, ensure_ascii=False) + "\n")
                        mf.flush()
                except Exception as exc:  # noqa: BLE001
                    print("FAIL", d, c, exc, flush=True)
                if i % 50 == 0:
                    print("fetched", i, "/", len(missing), flush=True)

    top = {}
    for date in dates:
        top[date] = load_top10(RAW, date)

    # 事件 + 分类
    rows = []
    for date, code in targets:
        prev = dates[dates.index(date) - 1]
        es = list(con.execute("select * from holder_event where report_date=? and code=? and classification='new_visible'", (date, code)))
        t2 = top[prev].get(code, {}).get("threshold")
        genuine = rank = unknown = 0
        for e in es:
            b = fnum(e["bonus"])
            sh = fnum(e["shares"])
            if not t2:
                unknown += 1
            elif sh > t2 * (1 + b):
                genuine += 1
            else:
                rank += 1
        if genuine >= 2:
            cls = "genuine"
        elif rank >= 2:
            cls = "rank"
        else:
            cls = "mixed"
        ev = top[date].get(code, {}).get("update_date") or "2025-04-30"
        c = {h: car(prices.get(code, []), ev, h) for h in (5, 10, 20)}
        rows.append({"cohort": date, "code": code, "cls": cls, "genuine": genuine, "rank": rank,
                     "unknown": unknown, "event": ev,
                     **{f"car{h}": c[h] for h in (5, 10, 20)}})
    con.close()

    print(f"\n{'group':<9} {'n':>4} {'car5':>8} {'car10':>8} {'car20':>8} {'med5':>8} {'hit5':>6}")
    for cls in ("genuine", "rank", "mixed"):
        xs = [r for r in rows if r["cls"] == cls]
        for h in (5,):
            c = [r[f"car{h}"] for r in xs if r[f"car{h}"] is not None]
            if c:
                print(f"{cls:<9} {len(xs):>4} {statistics.mean(c):>8.2%} "
                      f"{statistics.mean([r['car10'] for r in xs if r['car10'] is not None]):>8.2%} "
                      f"{statistics.mean([r['car20'] for r in xs if r['car20'] is not None]):>8.2%} "
                      f"{statistics.median(c):>8.2%} {sum(1 for x in c if x>0)/len(c):>6.1%}")
    g = [r["car5"] for r in rows if r["cls"] == "genuine" and r["car5"] is not None]
    rk = [r["car5"] for r in rows if r["cls"] == "rank" and r["car5"] is not None]
    if g and rk:
        diff = statistics.mean(g) - statistics.mean(rk)
        se = math.sqrt(statistics.variance(g)/len(g) + statistics.variance(rk)/len(rk))
        print(f"genuine - rank 5d: {diff:.2%} (naive t={diff/se:.2f}, n={len(g)}/{len(rk)})")
    print("\nby cohort:")
    for date in dates[1:]:
        xs = [r for r in rows if r["cohort"] == date]
        if not xs:
            continue
        g5 = [r["car5"] for r in xs if r["cls"] == "genuine" and r["car5"] is not None]
        r5 = [r["car5"] for r in xs if r["cls"] == "rank" and r["car5"] is not None]
        print(f"  {date} genuine={len(g5)} {statistics.mean(g5) if g5 else 0:.2%} "
              f"rank={len(r5)} {statistics.mean(r5) if r5 else 0:.2%}")


if __name__ == "__main__":
    main()
