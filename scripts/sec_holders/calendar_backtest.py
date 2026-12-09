#!/usr/bin/env python3
"""日历时间组合回测：multi_new / multi_new_genuine（long-only）。

规则：
- cohort 最后披露日（max UPDATE_DATE）的下一交易日入场
- 等权持有 5 / 10 个交易日
- 剔除 ST、次新（<90 天）、停牌、入场日涨停、20 日均额 < 5000 万
- 成本 0.11% 往返 + 0.1% 滑点
- 基准：中证 500（000905）、中证 1000（000852）

输出：data/sec_holders/calendar_backtest.csv
"""
from __future__ import annotations

import csv
import json
import sqlite3
import statistics
from collections import defaultdict
from pathlib import Path

MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
PANEL_DB = "data/sec_holders/sec_holders_panel.sqlite"
RAW = Path("data/sec_holders/raw")
COST = 0.0011 + 0.0010  # round trip + slippage


def fnum(x):
    try:
        return float(x)
    except (TypeError, ValueError):
        return 0.0


def load_top10(date: str):
    out = {}
    for p in sorted((RAW / "top10" / date).glob("*.json")):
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
    names = {}
    for r in con.execute("select report_date, code, name from stock_period"):
        names[(r["report_date"], r["code"])] = r["name"] or ""

    m = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
    m.row_factory = sqlite3.Row
    trading = [r[0] for r in m.execute("select distinct date from stock_daily where date>='2024-01-01' order by date")]
    trade_idx = {d: i for i, d in enumerate(trading)}
    first_date = {r["code"]: r["first_date"] for r in m.execute("select code, first_date from security_universe_pit")}

    def next_trading(d):
        for x in trading:
            if x > d:
                return x
        return None

    def stock_ret(code, entry, h):
        rows = list(m.execute(
            "select date,pct_chg,amount,is_limit_up,is_suspended from stock_daily "
            "where code=? and date>=? and date<=? order by date",
            (code, entry, trading[trade_idx[entry] + h] if entry in trade_idx and trade_idx[entry] + h < len(trading) else entry),
        ))
        if not rows or rows[0]["date"] != entry:
            return None, None, None
        if rows[0]["is_limit_up"] or rows[0]["is_suspended"]:
            return None, None, None
        ret = 1.0
        n = 0
        for r in rows[: h + 1]:
            if r["pct_chg"] is not None:
                ret *= 1 + float(r["pct_chg"]) / 100.0
                n += 1
        if n < max(3, int((h + 1) * 0.7)):
            return None, None, None
        liq = list(m.execute(
            "select amount from stock_daily where code=? and date<? order by date desc limit 20", (code, entry)
        ))
        avg_amt = statistics.mean([fnum(r["amount"]) for r in liq]) if liq else 0.0
        return ret - 1.0, avg_amt, rows[0]["is_limit_up"]

    def index_ret(code, entry, h):
        rows = list(m.execute(
            "select date,pct_chg from stock_daily where code=? and date>=? and date<=? order by date",
            (code, entry, trading[trade_idx[entry] + h] if entry in trade_idx and trade_idx[entry] + h < len(trading) else entry),
        ))
        if not rows:
            return None
        ret = 1.0
        for r in rows[: h + 1]:
            if r["pct_chg"] is not None:
                ret *= 1 + float(r["pct_chg"]) / 100.0
        return ret - 1.0

    out = []
    for i, date in enumerate(dates[1:], 1):
        prev = dates[i - 1]
        top_cur = load_top10(date)
        top_prev = load_top10(prev)
        updates = [v["update_date"] for v in top_cur.values() if v["update_date"]]
        if not updates:
            continue
        entry = next_trading(max(updates))
        if not entry:
            continue

        es = list(con.execute("select * from holder_event where report_date=?", (date,)))
        by_code = defaultdict(list)
        for e in es:
            by_code[e["code"]].append(e)
        raw_codes = {r["code"] for r in con.execute("select code from holder_raw where report_date=? group by code", (date,))}
        sig = {c: {"new": 0, "inc": 0, "dec": 0, "exit": 0, "genuine": 0} for c in raw_codes}
        for code, evs in by_code.items():
            s = sig.setdefault(code, {"new": 0, "inc": 0, "dec": 0, "exit": 0, "genuine": 0})
            s["new"] = sum(1 for e in evs if e["classification"] == "new_visible")
            s["inc"] = sum(1 for e in evs if e["classification"] == "increase")
            s["dec"] = sum(1 for e in evs if e["classification"] == "decrease")
            s["exit"] = sum(1 for e in evs if e["classification"] == "exit")
            for e in evs:
                if e["classification"] != "new_visible":
                    continue
                t2 = top_prev.get(code, {}).get("threshold")
                if t2 and fnum(e["shares"]) > t2 * (1 + fnum(e["bonus"])):
                    s["genuine"] += 1
        for s in sig.values():
            s["buy_count"] = (s["new"] + s["inc"]) > (s["dec"] + s["exit"])
            s["sell_count"] = (s["new"] + s["inc"]) < (s["dec"] + s["exit"])

        for signal, pred in (("multi_new", lambda s: s["new"] >= 2),
                             ("multi_new_genuine", lambda s: s["genuine"] >= 2),
                             ("all_social", lambda s: True),
                             ("ex_sell", lambda s: not s["sell_count"]),
                             ("buy_count", lambda s: s["buy_count"])):
            picks = []
            for code, s in sig.items():
                if not pred(s):
                    continue
                name = names.get((date, code), "")
                if "ST" in name.upper():
                    continue
                fd = first_date.get(code)
                try:
                    from datetime import date as _d
                    if fd and (_d.fromisoformat(entry) - _d.fromisoformat(fd)).days < 90:
                        continue
                except Exception:
                    pass
                r10, amt, _ = stock_ret(code, entry, 10)
                if r10 is None or amt < 5e7:
                    continue
                picks.append((code, r10))
            for h in (5, 10):
                rets = []
                for code, _ in picks:
                    r, amt, _ = stock_ret(code, entry, h)
                    if r is not None:
                        rets.append(r)
                if not rets:
                    out.append({"cohort": date, "signal": signal, "h": h, "n": 0,
                                "gross": "", "net": "", "csi500": "", "csi1000": "",
                                "excess500": "", "excess1000": ""})
                    continue
                gross = statistics.mean(rets)
                net = gross - COST
                c500 = index_ret("000905", entry, h)
                c1000 = index_ret("000852", entry, h)
                out.append({
                    "cohort": date, "signal": signal, "h": h, "n": len(rets),
                    "gross": round(gross, 5), "net": round(net, 5),
                    "csi500": round(c500, 5) if c500 is not None else "",
                    "csi1000": round(c1000, 5) if c1000 is not None else "",
                    "excess500": round(net - c500, 5) if c500 is not None else "",
                    "excess1000": round(net - c1000, 5) if c1000 is not None else "",
                })

    path = Path("data/sec_holders/calendar_backtest.csv")
    with path.open("w", newline="", encoding="utf-8-sig") as f:
        w = csv.DictWriter(f, fieldnames=list(out[0].keys()))
        w.writeheader()
        w.writerows(out)
    print("wrote", path)
    for signal in ("multi_new", "multi_new_genuine", "all_social", "ex_sell", "buy_count"):
        for h in (5, 10):
            xs = [r for r in out if r["signal"] == signal and r["h"] == h and r["n"]]
            if not xs:
                continue
            nets = [float(r["net"]) for r in xs]
            e500 = [float(r["excess500"]) for r in xs if r["excess500"] != ""]
            print(f"{signal:<18} h={h:>2} cohorts={len(xs)} avg_n={statistics.mean([r['n'] for r in xs]):.1f} "
                  f"net_mean={statistics.mean(nets):.2%} net_cum={__import__('math').prod([1+x for x in nets])-1:.2%} "
                  f"excess500={statistics.mean(e500):.2%} hit={sum(1 for x in nets if x>0)/len(nets):.1%}")
    m.close()
    con.close()


if __name__ == "__main__":
    main()
