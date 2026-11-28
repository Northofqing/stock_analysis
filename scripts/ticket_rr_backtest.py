#!/usr/bin/env python3
"""Ticket R:R 回测（只读）。

用 ticket_decision 已有的 price_low/price_high/trigger_level/abandon 和
stock_daily，按 entry_mode 回测“入场/止损/目标”的期望，验证哪个桶真正
收益大于风险。只读，不写库。

入场规则（共享 ticket_rr_eval.entry_price）：
- pullback        : 次日价格进入 [price_low, price_high] 才成交；开盘在区间内
                    按开盘，低开回到下沿按下沿，高开回到上沿按上沿
- auction_reference: 次日开盘 >= trigger_level，按开盘价成交
- breakout        : 次日最高 >= trigger_level，按 max(trigger, 开盘) 成交

止损 = abandon；目标 = entry + k * (entry - abandon)。
止损优先：同一天先判止损。持有 hold 个交易日，到期按收盘平仓。
只统计走完 hold 根日线的成熟样本；未满窗口只报 truncated，不计收益。
"""
from __future__ import annotations

import argparse
import json
import sqlite3
import sys
from collections import defaultdict

from ticket_rr_eval import entry_price, ex_rights_blocked, next_days, simulate_exit

DB_DEFAULT = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"


def trading_days(conn, code, as_of, n):
    rows = conn.execute(
        "SELECT date, open, high, low, close FROM stock_daily "
        "WHERE code=? AND date>? ORDER BY date LIMIT ?",
        (code, as_of, n),
    ).fetchall()
    return rows


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--db", default=DB_DEFAULT)
    ap.add_argument("--k", type=float, default=1.5, help="目标 R 倍数")
    ap.add_argument("--hold", type=int, default=5)
    ap.add_argument("--cost", type=float, default=0.084, help="往返成本 %%")
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args()

    conn = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
    conn.row_factory = sqlite3.Row
    decisions = conn.execute(
        "SELECT decision_id, code, as_of, source, entry_mode, price_low, price_high, "
        "trigger_level, abandon, proposal_status FROM ticket_decision "
        "WHERE price_low IS NOT NULL AND abandon IS NOT NULL AND trigger_level IS NOT NULL"
    ).fetchall()

    buckets = defaultdict(lambda: {
        "n": 0, "filled": 0, "mature": 0, "truncated": 0,
        "stop": 0, "target": 0, "time": 0,
        "gross": 0.0, "net": 0.0, "win": 0, "loss": 0,
        "win_sum": 0.0, "loss_sum": 0.0, "no_data": 0, "quarantine": 0,
    })
    rows_out = []
    for d in decisions:
        mode = d["entry_mode"]
        b = buckets[mode]
        b["n"] += 1
        days = next_days(conn, d["code"], d["as_of"], args.hold)
        if not days:
            b["no_data"] += 1
            continue
        if ex_rights_blocked(days):
            b["quarantine"] += 1
            continue
        entry = entry_price(mode, days[0], d["price_low"], d["price_high"], d["trigger_level"])
        if entry is None or entry <= d["abandon"]:
            continue
        b["filled"] += 1
        if len(days) < args.hold:
            b["truncated"] += 1
            continue
        b["mature"] += 1
        stop = d["abandon"]
        target = entry + args.k * (entry - stop)
        result = simulate_exit(days, entry, stop, exit="target", k=args.k, hold=args.hold)
        exit_kind, exit_price = result.exit_kind, result.exit_price
        gross = (exit_price - entry) / entry * 100.0
        net = gross - args.cost
        b[exit_kind] += 1
        b["gross"] += gross
        b["net"] += net
        if gross > 0:
            b["win"] += 1
            b["win_sum"] += gross
        else:
            b["loss"] += 1
            b["loss_sum"] += gross
        rows_out.append({
            "decision_id": d["decision_id"], "code": d["code"], "as_of": d["as_of"],
            "mode": mode, "entry": round(entry, 3), "stop": stop,
            "target": round(target, 3), "exit_kind": exit_kind,
            "gross_pct": round(gross, 3), "net_pct": round(net, 3),
        })

    summary = {}
    for mode, b in sorted(buckets.items()):
        f = b["mature"]
        summary[mode] = {
            "n": b["n"], "filled": b["filled"], "mature": f,
            "truncated": b["truncated"],
            "fill_rate": round(b["filled"] / b["n"] * 100, 1) if b["n"] else 0.0,
            "stop": b["stop"], "target": b["target"], "time": b["time"],
            "win": b["win"], "loss": b["loss"],
            "avg_gross": round(b["gross"] / f, 3) if f else 0.0,
            "avg_net": round(b["net"] / f, 3) if f else 0.0,
            "avg_win": round(b["win_sum"] / b["win"], 3) if b["win"] else 0.0,
            "avg_loss": round(b["loss_sum"] / b["loss"], 3) if b["loss"] else 0.0,
            "no_data": b["no_data"],
            "quarantine": b["quarantine"],
        }

    payload = {"k": args.k, "hold": args.hold, "cost_pct": args.cost,
               "decisions": len(decisions), "summary": summary, "trades": rows_out}
    if args.json:
        print(json.dumps(payload, ensure_ascii=False, indent=2))
        return 0

    print(f"ticket_decision={len(decisions)} k={args.k} hold={args.hold} cost={args.cost}%")
    print(f"{'mode':<20}{'n':>5}{'fill':>6}{'fill%':>7}{'stop':>6}{'tgt':>5}{'time':>6}{'avg_gross':>11}{'avg_net':>10}{'avg_win':>9}{'avg_loss':>9}")
    for mode, s in summary.items():
        print(f"{mode:<20}{s['n']:>5}{s['filled']:>6}{s['fill_rate']:>7.1f}{s['stop']:>6}{s['target']:>5}{s['time']:>6}{s['avg_gross']:>11.2f}{s['avg_net']:>10.2f}{s['avg_win']:>9.2f}{s['avg_loss']:>9.2f}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
