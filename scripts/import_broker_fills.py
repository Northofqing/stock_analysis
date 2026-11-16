#!/usr/bin/env python3
"""把券商委托/成交表里的**真实成交**写入 trades 台账（幂等，默认 dry-run）。

用途：`trades` 是真实成交账本（source=manual_broker），和 paper_trades（模拟）分开。
本脚本只处理「成交数量 > 0」的行；已报未成、已撤、废单都不写。
重复导入同一条成交不会产生新行：按 (code, direction, price, shares, traded_at) 去重。

用法：
    python3 scripts/import_broker_fills.py --text-file broker.txt \
        --db <运行根>/data/stock_analysis.db [--apply]

边界：
- 费用按东财默认口径估算：佣金 max(5, 0.025%) ＋ 过户费 0.001%，卖出再加印花税 0.05%；
  券商实际扣费不同则以对账单为准，脚本会打印估算值供核对。
- 只写 trades，不碰 user_position_snapshot / paper_*。
"""
from __future__ import annotations

import argparse
import sqlite3
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from import_broker_snapshot import parse_orders  # noqa: E402

COMMISSION_RATE = 0.00025
COMMISSION_MIN = 5.0
TRANSFER_RATE = 0.00001
STAMP_RATE = 0.0005


def fees_for(side: str, amount: float) -> tuple[float, float]:
    """返回 (佣金+过户费, 印花税)。"""
    commission = max(COMMISSION_MIN, amount * COMMISSION_RATE)
    transfer = amount * TRANSFER_RATE
    stamp = amount * STAMP_RATE if side == "sell" else 0.0
    return round(commission + transfer, 2), round(stamp, 2)


def latest_snapshot(conn: sqlite3.Connection, date: str) -> str | None:
    row = conn.execute(
        "SELECT snapshot_id FROM user_position_snapshot "
        "WHERE date(effective_at)=? ORDER BY effective_at DESC LIMIT 1",
        (date,),
    ).fetchone()
    return row[0] if row else None


def existing_id(conn: sqlite3.Connection, trade: dict) -> int | None:
    row = conn.execute(
        "SELECT id FROM trades WHERE code=? AND direction=? AND price=? AND shares=? "
        "AND substr(traded_at,1,19)=?",
        (
            trade["code"],
            trade["direction"],
            trade["price"],
            trade["shares"],
            trade["traded_at"],
        ),
    ).fetchone()
    return int(row[0]) if row else None


def build_trades(orders: list[dict]) -> tuple[list[dict], list[dict]]:
    fills, skipped = [], []
    for order in orders:
        if order["filled_qty"] <= 0:
            skipped.append(order)
            continue
        side = "buy" if order["side"].startswith("证券买") else "sell"
        qty = order["filled_qty"]
        amount = order["filled_amount"] or order["price"] * qty
        fills.append(
            {
                "code": order["code"],
                "name": order["name"],
                "direction": side,
                "price": order["price"],
                "shares": qty,
                "amount": round(amount, 2),
                "traded_at": f"{order['date'][:4]}-{order['date'][4:6]}-{order['date'][6:]} {order['time']}",
                "order_no": order["order_no"],
                "status": order["status"],
            }
        )
    return fills, skipped


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--text-file", required=True)
    parser.add_argument("--db", required=True)
    parser.add_argument("--apply", action="store_true", help="真正写库；默认只打印")
    args = parser.parse_args()

    text = Path(args.text_file).read_text()
    orders = parse_orders(text)
    if not orders:
        print("委托表解析到 0 条；检查粘贴内容是否包含日期/时间/代码/买卖标志等列", file=sys.stderr)
        return 2
    fills, skipped = build_trades(orders)

    conn = sqlite3.connect(args.db)
    conn.execute("PRAGMA busy_timeout = 5000")
    new_rows = 0
    try:
        print(f"委托 {len(orders)} 条｜成交 {len(fills)} 笔｜非成交 {len(skipped)} 条")
        for order in skipped:
            print(
                f"  跳过 {order['date']} {order['time']} {order['code']} {order['name']} "
                f"{order['side']} {order['price']:.2f}×{order['order_qty']} 状态{order['status']}"
            )
        for trade in fills:
            commission, stamp = fees_for(trade["direction"], trade["amount"])
            found = existing_id(conn, trade)
            snapshot = latest_snapshot(conn, trade["traded_at"][:10])
            marker = f"已存在 id={found}" if found else "新增"
            print(
                f"  {marker} {trade['traded_at']} {trade['code']} {trade['name']} "
                f"{trade['direction']} {trade['shares']}@{trade['price']:.3f} "
                f"金额 {trade['amount']:.2f} 费 {commission:.2f}+{stamp:.2f} "
                f"委托 {trade['order_no']} 快照 {snapshot or '无'}"
            )
            if found or not args.apply:
                continue
            reason = (
                f"券商委托成交：{trade['traded_at']} "
                f"{'买入' if trade['direction'] == 'buy' else '卖出'} "
                f"{trade['shares']}@{trade['price']:.3f}，成交金额 {trade['amount']:.2f}；"
                f"委托编号 {trade['order_no']}；费用按东财默认估算"
            )
            conn.execute(
                "INSERT INTO trades (code, name, direction, price, shares, amount, reason, "
                "traded_at, source, snapshot_id, commission_amount, stamp_tax_amount, "
                "slippage_amount) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,0)",
                (
                    trade["code"],
                    trade["name"],
                    trade["direction"],
                    trade["price"],
                    trade["shares"],
                    trade["amount"],
                    reason,
                    trade["traded_at"],
                    "manual_broker",
                    snapshot,
                    commission,
                    stamp,
                ),
            )
            new_rows += 1
        if args.apply:
            conn.commit()
            print(f"\n已写入 {new_rows} 笔（source=manual_broker）")
        else:
            print("\ndry-run：未写库；确认后加 --apply")
    finally:
        conn.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
