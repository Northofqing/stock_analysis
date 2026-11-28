#!/usr/bin/env python3
"""Ticket R:R 矩阵回测（只读）。

在 ticket_rr_backtest.py 基础上做三件事：
1. 按 source × entry_mode × pre3 分桶，找出“哪个来源的哪种入场”有正期望；
2. 测多种退出：target(kR) / d3 / d5 / trail(高点回撤x%)；
3. 输出 n>=min_n 的桶按净收益排序。

入场规则与 ticket_rr_backtest.py 一致；退出默认口径已改为 T+1 / 前一日 peak / 跳空开盘
（2026-11-26 修正），ticket_rr_backtest.py 仍是旧口径，两者数值不可直接对比：
- pullback: 次日价格必须进入 [price_low, price_high]；开盘在区间内按开盘，
  低开回到下沿按下沿，高开回到上沿按上沿，全天在区间外不成交
- auction_reference: 次日开盘 >= trigger_level，按开盘价
- breakout: 次日最高 >= trigger_level，按 max(trigger, 开盘)
止损 = abandon，目标 = entry + k*(entry-abandon)，止损优先。
只统计走完 hold 根日线的成熟样本；未满窗口只报 truncated，不计收益。
只读，不写库。
"""
from __future__ import annotations

import argparse
import json
import sqlite3
import sys
from collections import defaultdict

DB_DEFAULT = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"


from ticket_rr_eval import entry_price, ex_rights_blocked, next_days, pre3_bucket, prior_days, simulate_exit


def simulate(days, entry, stop, args):
    """共享 ticket_rr_eval.simulate_exit（T+1 / 前日 peak / 跳空）。"""
    hold = 3 if args.exit == "d3" else 5 if args.exit == "d5" else args.hold
    result = simulate_exit(
        days, entry, stop, exit=args.exit, trail=args.trail, k=args.k, hold=hold
    )
    return result.exit_kind, result.exit_price, result.mfe_pct, result.mae_pct


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--db", default=DB_DEFAULT)
    ap.add_argument("--k", type=float, default=1.5)
    ap.add_argument("--exit", choices=["target", "d3", "d5", "trail"], default="target")
    ap.add_argument("--trail", type=float, default=5.0)
    ap.add_argument("--hold", type=int, default=5)
    ap.add_argument("--cost", type=float, default=0.084)
    ap.add_argument("--min-n", type=int, default=10)
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args()
    hold = 3 if args.exit == "d3" else 5 if args.exit == "d5" else args.hold

    conn = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
    conn.row_factory = sqlite3.Row
    decisions = conn.execute(
        "SELECT decision_id, code, as_of, source, regime, entry_mode, price_low, price_high, "
        "trigger_level, abandon, proposal_status FROM ticket_decision "
        "WHERE price_low IS NOT NULL AND abandon IS NOT NULL AND trigger_level IS NOT NULL"
    ).fetchall()

    groups = defaultdict(lambda: {
        "n": 0, "filled": 0, "mature": 0, "truncated": 0,
        "stop": 0, "target": 0, "trail": 0, "time": 0,
        "gross": 0.0, "net": 0.0, "win": 0, "loss": 0,
        "win_sum": 0.0, "loss_sum": 0.0, "mfe": 0.0, "mae": 0.0, "quarantine": 0,
    })
    trades = []
    for d in decisions:
        pre3 = pre3_bucket(conn, d["code"], d["as_of"])
        key = (d["source"], d["entry_mode"], pre3)
        g = groups[key]
        g["n"] += 1
        days = next_days(conn, d["code"], d["as_of"], hold)
        if not days:
            continue
        as_of_bar = conn.execute(
            "SELECT date, open, high, low, close, pct_chg, is_suspended, volume, data_source "
            "FROM stock_daily WHERE code=? AND date=?",
            (d["code"], d["as_of"]),
        ).fetchone()
        pre_window = list(reversed(prior_days(conn, d["code"], d["as_of"], 3)))
        if as_of_bar is not None:
            pre_window.append(as_of_bar)
        if ex_rights_blocked(pre_window + list(days)):
            g["quarantine"] += 1
            continue
        first = days[0]
        entry = entry_price(
            d["entry_mode"], first, d["price_low"], d["price_high"], d["trigger_level"]
        )
        if entry is None or entry <= d["abandon"]:
            continue
        g["filled"] += 1
        if len(days) < hold:
            g["truncated"] += 1
            continue
        g["mature"] += 1
        exit_kind, exit_price, mfe, mae = simulate(days, entry, d["abandon"], args)
        gross = (exit_price - entry) / entry * 100.0
        net = gross - args.cost
        g[exit_kind] += 1
        g["gross"] += gross
        g["net"] += net
        g["mfe"] += mfe
        g["mae"] += mae
        if gross > 0:
            g["win"] += 1
            g["win_sum"] += gross
        else:
            g["loss"] += 1
            g["loss_sum"] += gross
        trades.append({
            "decision_id": d["decision_id"], "code": d["code"], "as_of": d["as_of"],
            "source": d["source"], "regime": d["regime"], "mode": d["entry_mode"],
            "pre3": pre3, "entry": round(entry, 3), "stop": d["abandon"],
            "bars": len(days), "mature": len(days) >= hold,
            "exit_kind": exit_kind, "gross_pct": round(gross, 3), "net_pct": round(net, 3),
        })

    rows = []
    for (source, mode, pre3), g in groups.items():
        f = g["mature"]
        if f == 0:
            continue
        rows.append({
            "source": source, "mode": mode, "pre3": pre3,
            "n": g["n"], "filled": g["filled"], "mature": g["mature"],
            "truncated": g["truncated"],
            "fill_rate": round(g["filled"] / g["n"] * 100, 1),
            "mature_rate": round(g["mature"] / g["n"] * 100, 1),
            "stop": g["stop"], "target": g["target"], "trail": g["trail"], "time": g["time"],
            "win": g["win"], "loss": g["loss"],
            "avg_gross": round(g["gross"] / f, 3), "avg_net": round(g["net"] / f, 3),
            "avg_win": round(g["win_sum"] / g["win"], 3) if g["win"] else 0.0,
            "avg_loss": round(g["loss_sum"] / g["loss"], 3) if g["loss"] else 0.0,
            "avg_mfe": round(g["mfe"] / f, 2), "avg_mae": round(g["mae"] / f, 2),
            "quarantine": g["quarantine"],
        })
    rows.sort(key=lambda r: (-r["avg_net"], -r["mature"]))
    shown = [r for r in rows if r["mature"] >= args.min_n]
    payload = {"exit": args.exit, "k": args.k, "trail": args.trail, "hold": hold,
               "cost_pct": args.cost, "min_n": args.min_n, "groups": shown, "trades": trades}
    if args.json:
        print(json.dumps(payload, ensure_ascii=False, indent=2))
        return 0

    print(f"exit={args.exit} k={args.k} trail={args.trail}% hold={hold} cost={args.cost}% min_n={args.min_n}")
    print(f"{'source':<18}{'mode':<18}{'pre3':>7}{'fill':>5}{'mat':>5}{'trunc':>6}{'fill%':>6}{'stop':>5}{'tgt':>4}{'trl':>4}{'time':>5}{'avg_gross':>10}{'avg_net':>9}{'avg_win':>8}{'avg_loss':>9}{'MFE':>7}{'MAE':>7}")
    for r in shown:
        print(f"{r['source']:<18}{r['mode']:<18}{r['pre3']:>7}{r['filled']:>5}{r['mature']:>5}{r['truncated']:>6}{r['fill_rate']:>6.1f}{r['stop']:>5}{r['target']:>4}{r['trail']:>4}{r['time']:>5}{r['avg_gross']:>10.2f}{r['avg_net']:>9.2f}{r['avg_win']:>8.2f}{r['avg_loss']:>9.2f}{r['avg_mfe']:>7.2f}{r['avg_mae']:>7.2f}")
    print(f"groups_with_mature>={args.min_n}: {len(shown)} / {len(rows)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
