#!/usr/bin/env python3
"""虚拟盘买入策略台账（只读，零成本毛值口径）。

统计 V2 账本里 `virtual_reason` 为 VolumeSurge / Momentum 的买入，按成交日收盘
计算 T+1/T+3/T+5 前向收益与胜率。只做度量，不改变任何交易行为。

用法:
  python3 scripts/paper_buy_strategy_audit.py \
    --db /path/stock_analysis.db [--since 2026-11-20] [--json]
"""
from __future__ import annotations

import argparse
import json
import sqlite3
import statistics
from collections import defaultdict


def trading_dates(con: sqlite3.Connection, since: str) -> list[str]:
    rows = con.execute(
        "SELECT DISTINCT date FROM stock_daily WHERE date >= ? ORDER BY date",
        (since,),
    ).fetchall()
    return [row[0] for row in rows]


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--db", required=True)
    parser.add_argument("--since", default="2026-10-01")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()

    con = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
    buys = con.execute(
        """
        SELECT code, name, price, quantity, virtual_reason, ts
        FROM paper_trades
        WHERE direction = 'buy' AND status = 'Filled' AND ts >= ?
          AND virtual_reason IN ('VolumeSurge', 'Momentum')
        ORDER BY ts
        """,
        (args.since,),
    ).fetchall()
    dates = trading_dates(con, args.since)
    closes = {
        (code, date): close
        for code, date, close in con.execute(
            "SELECT code, date, close FROM stock_daily WHERE date >= ?", (args.since,)
        )
    }
    con.close()

    per_reason: dict[str, list[dict]] = defaultdict(list)
    for code, name, price, quantity, reason, ts in buys:
        trade_date = ts[:10]
        try:
            index = dates.index(trade_date)
        except ValueError:
            continue
        row: dict[str, float | str | None] = {
            "code": code,
            "name": name,
            "date": trade_date,
            "price": price,
        }
        for horizon in (1, 3, 5):
            target = index + horizon
            if target < len(dates):
                close = closes.get((code, dates[target]))
                row[f"t{horizon}"] = (
                    None if close is None else (close / price - 1.0) * 100.0
                )
            else:
                row[f"t{horizon}"] = None
        per_reason[reason].append(row)

    def summarize(rows: list[dict]) -> dict:
        out = {"n": len(rows)}
        for horizon in (1, 3, 5):
            values = [r[f"t{horizon}"] for r in rows if r.get(f"t{horizon}") is not None]
            out[f"t{horizon}_n"] = len(values)
            out[f"t{horizon}_avg"] = statistics.fmean(values) if values else None
            out[f"t{horizon}_win"] = (
                sum(1 for v in values if v > 0) / len(values) if values else None
            )
        return out

    report = {
        "since": args.since,
        "groups": {reason: summarize(rows) for reason, rows in per_reason.items()},
    }
    if args.json:
        print(json.dumps(report, ensure_ascii=False, indent=2))
        return 0

    print(
        f"买入样本 {sum(len(v) for v in per_reason.values())} 笔 "
        f"（{args.since} 起，VolumeSurge/Momentum）；口径=零成本毛值"
        "（未扣佣金/印花税/滑点）"
    )
    for reason, summary in report["groups"].items():
        print(f"\n{reason}: n={summary['n']}")
        for horizon in (1, 3, 5):
            n = summary[f"t{horizon}_n"]
            if not n:
                print(f"  T+{horizon}: 样本未成熟")
                continue
            avg = summary[f"t{horizon}_avg"]
            win = summary[f"t{horizon}_win"]
            print(f"  T+{horizon}: n={n} 均值 {avg:+.2f}% 胜率 {win:.1%}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
