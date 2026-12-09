#!/usr/bin/env python3
"""社保/养老金账户“跟披露买卖点”的可见持仓盈亏。

重要：这不是账户真实成本收益。公开数据只有季末前十大，无法知道：
- 真实成交日/成交价（只有披露日）
- 完整仓位（跌出前十即不可见）
- 成本基准/分红/税费
本脚本计算的是“在披露后第一个交易日跟随该账户的可见变动”的收益。

输出：
- account_buy_sell_events.csv：每个可见买/卖点
- account_roundtrips.csv：首次可见买入 → 首次可见卖出/退出
- account_summary.csv：按账户汇总
- account_by_type.csv：社保 vs 基本养老 vs 养老金产品
"""
from __future__ import annotations

import argparse
import csv
import json
import sqlite3
import statistics
from collections import defaultdict
from datetime import date as Date
from pathlib import Path

MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
PANEL = "data/sec_holders/sec_holders_panel.sqlite"
RAW = Path("data/sec_holders/raw/top10")
COST = 0.0011 + 0.0010


def fnum(x):
    try:
        return float(x)
    except (TypeError, ValueError):
        return 0.0


def holder_type(name: str) -> str:
    if "基本养老" in name:
        return "基本养老"
    if "养老金产品" in name:
        return "养老金产品"
    if "社保" in name:
        return "社保"
    return "其他"


def load_top10_meta(dates):
    """date -> code -> (threshold, update_date)"""
    meta = {}
    for d in dates:
        m = {}
        for p in sorted((RAW / d).glob("*.json")):
            try:
                x = json.loads(p.read_text())
            except Exception:
                continue
            rows = (x.get("result") or {}).get("data") or []
            nums = [fnum(r.get("HOLD_NUM")) for r in rows if fnum(r.get("HOLD_NUM")) > 0]
            ups = [str(r.get("UPDATE_DATE"))[:10] for r in rows if r.get("UPDATE_DATE")]
            m[p.stem] = (min(nums) if nums else None, max(ups) if ups else None)
        meta[d] = m
    return meta


class Prices:
    def __init__(self):
        self.con = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
        self.trading = [r[0] for r in self.con.execute(
            "select distinct date from stock_daily where date>='2021-08-02' order by date")]
        self.idx = {d: i for i, d in enumerate(self.trading)}
        self.cache = {}

    def series(self, code):
        if code not in self.cache:
            self.cache[code] = {
                d: float(p) for d, p in self.con.execute(
                    "select date,pct_chg from stock_daily where code=? and pct_chg is not null", (code,)
                )
            }
        return self.cache[code]

    def next_trading(self, d):
        for x in self.trading:
            if x > d:
                return x
        return None

    def ret(self, code, start, end):
        s = self.series(code)
        if start not in s or end not in s:
            return None
        i, j = self.idx.get(start), self.idx.get(end)
        if i is None or j is None or j <= i:
            return None
        r = 1.0
        for d in self.trading[i: j + 1]:
            if d in s:
                r *= 1 + s[d] / 100
        return r - 1


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--panel", default=PANEL)
    ap.add_argument("--table", default="holder_event_all",
                    help="holder_event (社保 only) or holder_event_all (社保+养老金)")
    args = ap.parse_args()
    con = sqlite3.connect(args.panel)
    con.row_factory = sqlite3.Row
    has_all = con.execute("select 1 from sqlite_master where name='holder_event_all'").fetchone()
    table = args.table if args.table in ("holder_event", "holder_event_all", "top10_event") else "holder_event"
    if table == "holder_event_all" and not has_all:
        table = "holder_event"
    if table == "top10_event" and not con.execute("select 1 from sqlite_master where name='top10_event'").fetchone():
        table = "holder_event"
    dates = con.execute("select v from meta where k='dates'").fetchone()[0].split(",")
    meta = load_top10_meta(dates)
    prices = Prices()

    events = list(con.execute(f"select * from {table} order by holder_name, code, report_date"))
    by_acct = defaultdict(list)
    for e in events:
        by_acct[(e["holder_name"], e["code"])].append(e)

    buy_sell_rows = []
    rt_rows = []
    open_rows = []

    for (holder, code), evs in by_acct.items():
        evs.sort(key=lambda x: x["report_date"])
        first_entry = None
        for e in evs:
            rd = e["report_date"]
            upd = meta.get(rd, {}).get(code, (None, None))[1]
            if not upd:
                continue
            buy_date = prices.next_trading(upd)
            if not buy_date:
                continue
            cls = e["classification"]
            shares = fnum(e["shares"])
            prev = fnum(e["prev_shares"])
            delta = shares - prev
            if cls in ("new_visible", "increase", "decrease", "exit"):
                threshold, _ = meta.get(e["prev_report_date"], {}).get(code, (None, None))
                genuine = bool(cls == "new_visible" and threshold and shares > threshold * (1 + fnum(e["bonus"])))
                buy_sell_rows.append({
                    "holder": holder, "type": holder_type(holder), "code": code,
                    "name": e["name"], "report_date": rd, "action": cls,
                    "shares": shares, "prev_shares": prev, "delta_shares": delta,
                    "bonus": fnum(e["bonus"]), "genuine_new": genuine,
                    "disclose_date": upd, "trade_date": buy_date,
                })
            if cls in ("new_visible", "increase") and first_entry is None:
                first_entry = (rd, buy_date, shares, e["name"])
            if cls in ("decrease", "exit") and first_entry is not None:
                entry_rd, entry_date, entry_shares, name = first_entry
                exit_date = buy_date
                r = prices.ret(code, entry_date, exit_date)
                if r is not None:
                    c5 = prices.ret("000905", entry_date, exit_date)
                    c1 = prices.ret("000852", entry_date, exit_date)
                    rt_rows.append({
                        "holder": holder, "type": holder_type(holder), "code": code, "name": name,
                        "entry_report": entry_rd, "entry_trade": entry_date,
                        "exit_report": rd, "exit_trade": exit_date,
                        "holding_days": prices.idx.get(exit_date, 0) - prices.idx.get(entry_date, 0),
                        "gross_return": r, "net_return": r - COST,
                        "csi500": c5, "csi1000": c1,
                        "excess500": (r - COST - c5) if c5 is not None else None,
                        "excess1000": (r - COST - c1) if c1 is not None else None,
                        "entry_shares": entry_shares, "exit_shares": shares,
                        "exit_action": cls,
                    })
                first_entry = None
        if first_entry is not None:
            entry_rd, entry_date, entry_shares, name = first_entry
            last = dates[-1]
            upd = meta.get(last, {}).get(code, (None, None))[1]
            if upd:
                end_date = prices.next_trading(upd)
                r = prices.ret(code, entry_date, end_date) if end_date else None
                if r is not None:
                    c5 = prices.ret("000905", entry_date, end_date) if end_date else None
                    c1 = prices.ret("000852", entry_date, end_date) if end_date else None
                    open_rows.append({
                        "holder": holder, "type": holder_type(holder), "code": code, "name": name,
                        "entry_report": entry_rd, "entry_trade": entry_date,
                        "mark_date": end_date, "holding_days": prices.idx.get(end_date, 0) - prices.idx.get(entry_date, 0),
                        "gross_return": r, "net_return": r - COST,
                        "csi500": c5, "csi1000": c1,
                        "excess500": (r - COST - c5) if c5 is not None else None,
                        "excess1000": (r - COST - c1) if c1 is not None else None,
                        "entry_shares": entry_shares,
                    })

    def write(name, rows, fields):
        p = Path("data/sec_holders") / name
        with p.open("w", newline="", encoding="utf-8-sig") as f:
            w = csv.DictWriter(f, fieldnames=fields)
            w.writeheader()
            w.writerows(rows)
        print("wrote", p, len(rows))

    write("account_buy_sell_events.csv", buy_sell_rows, list(buy_sell_rows[0].keys()) if buy_sell_rows else [])
    write("account_roundtrips.csv", rt_rows, list(rt_rows[0].keys()) if rt_rows else [])
    write("account_open_positions.csv", open_rows, list(open_rows[0].keys()) if open_rows else [])

    # summaries
    def summarize(rows, key):
        g = defaultdict(list)
        for r in rows:
            g[r[key]].append(r)
        out = []
        for k, xs in g.items():
            rets = [r["net_return"] for r in xs]
            ex = [r["excess500"] for r in xs if r.get("excess500") is not None]
            out.append({
                key: k, "n": len(xs), "win_rate": sum(1 for x in rets if x > 0) / len(rets),
                "mean_net": statistics.mean(rets), "median_net": statistics.median(rets),
                "mean_excess500": statistics.mean(ex) if ex else None,
                "median_excess500": statistics.median(ex) if ex else None,
                "win_rate_excess500": (sum(1 for x in ex if x > 0) / len(ex)) if ex else None,
                "avg_hold_days": statistics.mean([r["holding_days"] for r in xs]),
                "worst": min(rets), "best": max(rets),
            })
        return sorted(out, key=lambda x: -x["n"])

    summary = summarize(rt_rows, "holder")
    write("account_summary.csv", summary, list(summary[0].keys()) if summary else [])
    by_type = summarize(rt_rows, "type")
    write("account_by_type.csv", by_type, list(by_type[0].keys()) if by_type else [])

    print("\nround trips", len(rt_rows), "open", len(open_rows), "events", len(buy_sell_rows))
    for r in by_type:
        print(f"{r['type']:<8} n={r['n']:<5} win={r['win_rate']:.1%} mean={r['mean_net']:.2%} "
              f"median={r['median_net']:.2%} hold={r['avg_hold_days']:.0f}d")
    print("\ntop accounts by n:")
    for r in summary[:15]:
        print(f"{r['holder'][:40]:<40} n={r['n']:<4} win={r['win_rate']:.1%} mean={r['mean_net']:.2%}")


if __name__ == "__main__":
    main()
