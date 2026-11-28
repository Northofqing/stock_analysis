#!/usr/bin/env python3
"""诊断：决策区间（price_low/price_high/trigger/abandon）离触发日收盘有多远。只读。

回答“统一规则为什么几乎不成交”：是全部区间都远，还是某一类（pullback 等）特别远。
"""
from __future__ import annotations

import argparse
import sqlite3
import statistics
from collections import defaultdict

DB_DEFAULT = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--db", default=DB_DEFAULT)
    args = ap.parse_args()

    conn = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
    conn.row_factory = sqlite3.Row
    rows = conn.execute(
        """SELECT l.code, l.source, substr(e.event_at,1,10) AS d,
                  d.entry_mode, d.price_low, d.price_high, d.trigger_level, d.abandon,
                  s.close
           FROM ticket_event e
           JOIN ticket_lifecycle l ON l.id=e.ticket_id
           JOIN ticket_decision d ON d.decision_id = (
               SELECT d2.decision_id FROM ticket_decision d2
               WHERE d2.code=l.code AND d2.as_of <= substr(e.event_at,1,10)
               ORDER BY d2.as_of DESC, d2.created_at DESC LIMIT 1
           )
           JOIN stock_daily s ON s.code=l.code AND s.date=substr(e.event_at,1,10)
           WHERE e.event_kind='entry_triggered'
             AND e.occurrence_identity IS NOT NULL AND e.occurrence_identity <> ''
           ORDER BY e.event_at"""
    ).fetchall()

    groups: dict[tuple[str, str], list[dict]] = defaultdict(list)
    skipped = 0
    for r in rows:
        close = r["close"]
        if not close or close <= 0:
            skipped += 1
            continue
        groups[(r["source"], r["entry_mode"])].append({
            "high": (r["price_high"] / close - 1.0) * 100.0 if r["price_high"] else None,
            "low": (r["price_low"] / close - 1.0) * 100.0 if r["price_low"] else None,
            "trigger": (r["trigger_level"] / close - 1.0) * 100.0 if r["trigger_level"] else None,
            "abandon": (r["abandon"] / close - 1.0) * 100.0 if r["abandon"] else None,
        })
    conn.close()

    print(f"new_ctx 事件 {len(rows)}；跳过 {skipped}（无收盘价）")
    print(f"{'source':<20}{'mode':<18}{'n':>5}{'上沿距收盘':>12}{'下沿距收盘':>12}{'触发位距收盘':>14}{'弃单价距收盘':>14}{'上沿低于-2%':>12}")
    for (source, mode), vals in sorted(groups.items(), key=lambda kv: -len(kv[1])):
        if len(vals) < 5:
            continue

        def mean(key: str) -> float:
            xs = [v[key] for v in vals if v[key] is not None]
            return statistics.mean(xs) if xs else 0.0

        below = sum(1 for v in vals if v["high"] is not None and v["high"] < -2.0)
        print(
            f"{source:<20}{mode:<18}{len(vals):>5}{mean('high'):>+12.2f}{mean('low'):>+12.2f}"
            f"{mean('trigger'):>+14.2f}{mean('abandon'):>+14.2f}{below / len(vals) * 100:>11.1f}%"
        )
    print("\n说明：数值 = (决策价 / 触发日收盘 - 1) * 100；负值表示该价在收盘下方。")
    print("上沿低于 -2% 的比例 = 区间上沿比收盘还低 2% 以上的样本占比（这些票当天根本买不到区间）。")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
