#!/usr/bin/env python3
"""只读对账：trades（真实成交）净额 vs 最新持仓快照。

用途：每次导入券商成交明细后，一眼看出还差哪些票、差多少、以及
“如果全部差额都来自窗口之前的建仓，期初应该持有多少”。

口径：
- 只统计 source in ('manual','manual_broker')，即真实成交；
- 快照取 user_position_snapshot 最新一条（按 id 倒序）；
- 差额 = 台账净额 - 快照数量。负数=快照多于台账（期初已持有）；
  正数=台账多于快照（卖出记录缺失或已清仓票）。
"""
import argparse
import sqlite3
import sys
from pathlib import Path

if __package__:
    from . import winrate_live
else:
    import winrate_live

QUERY = """
WITH ledger AS (
  SELECT code,
         SUM(CASE WHEN direction='buy' THEN shares ELSE -shares END) AS net,
         MIN(date(traded_at)) AS first_day,
         COUNT(*) AS n
  FROM trades
  WHERE source = 'manual_broker'
     OR (source = 'manual' AND COALESCE(reason, '') <> 'virtual')
  GROUP BY code
),
held AS (
  SELECT code, quantity
  FROM user_position_snapshot_item
  WHERE snapshot_id = (SELECT snapshot_id FROM user_position_snapshot ORDER BY id DESC LIMIT 1)
),
allcodes AS (SELECT code FROM ledger UNION SELECT code FROM held)
SELECT a.code,
       COALESCE(h.quantity, 0) AS snapshot_qty,
       COALESCE(l.net, 0) AS ledger_net,
       COALESCE(l.net, 0) - COALESCE(h.quantity, 0) AS diff,
       COALESCE(l.first_day, '-') AS first_day,
       COALESCE(l.n, 0) AS rows
FROM allcodes a
LEFT JOIN ledger l ON l.code = a.code
LEFT JOIN held h ON h.code = a.code
ORDER BY ABS(COALESCE(l.net, 0) - COALESCE(h.quantity, 0)) DESC, a.code
"""


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--db", type=Path, default=Path.home() /
                    ".local/share/stock-analysis-runtime/data/stock_analysis.db")
    ap.add_argument("--template", action="store_true", help="仅导出实盘交割单核对表 CSV")
    args = ap.parse_args()
    conn = None
    try:
        conn = sqlite3.connect(args.db.resolve().as_uri() + "?mode=ro", uri=True, timeout=10)
        conn.row_factory = sqlite3.Row
        conn.execute("BEGIN")
        if args.template:
            winrate_live.template(conn, sys.stdout)
            return 0
        live = winrate_live.current(conn)
        rows = conn.execute(QUERY).fetchall()
        total = conn.execute(
            "SELECT COUNT(*) FROM trades WHERE source='manual_broker' "
            "OR (source='manual' AND COALESCE(reason,'')<>'virtual')"
        ).fetchone()[0]
        snap = conn.execute(
            "SELECT id, effective_at FROM user_position_snapshot ORDER BY id DESC LIMIT 1"
        ).fetchone()
    except (sqlite3.Error, ValueError) as error:
        print(f"读取失败: {error}", file=sys.stderr)
        return 2
    finally:
        if conn is not None:
            conn.close()

    print(winrate_live.summary(live))
    print(f"真实成交 {total} 笔｜快照 id={snap[0] if snap else '-'} effective_at={snap[1] if snap else '-'}")
    print(f"{'代码':<8}{'快照':>7}{'台账净额':>9}{'差额':>7}{'期初应为':>9}{'最早成交':>12}{'笔数':>5}")
    bad = 0
    for code, snap_qty, net, diff, first_day, n in rows:
        if diff == 0:
            continue
        bad += 1
        opening = snap_qty - net
        print(f"{code:<8}{snap_qty:>7}{net:>9}{diff:>7}{opening:>9}{first_day:>12}{n:>5}")
    if bad == 0:
        print("全部闭合：台账净额与快照数量一致")
        return 0
    print(
        f"\n仍有 {bad} 个代码不一致；若差额全部来自导出窗口之前，"
        "最右列“期初应为”就是导出起点那天的持仓数量。"
    )
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
