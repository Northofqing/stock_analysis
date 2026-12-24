#!/usr/bin/env python3
"""把券商「委托表」或「成交明细」里的**真实成交**写入 trades 台账（幂等）。

用途：`trades` 是真实成交账本（source=manual_broker），与 paper_trades（模拟）分开。
两种输入都支持：
- 委托表：含「状态说明/撤单数量」，只取 成交数量 > 0 的行；
- 成交明细：含「成交价格/成交编号」，全部视为成交。
去重口径：(代码, 方向, 价格, 数量, 成交日) 计数比对——同日同价同量的多笔部分成交
按条数补足，既不会把重复粘贴写成新行，也不会把真实的多笔成交合并成一笔。

用法：
    python3 scripts/import_broker_fills.py --text-file broker.txt \
        --db <运行根>/data/stock_analysis.db [--apply]

费用：按东财默认口径估算（佣金 max(5, 0.025%) ＋ 过户费 0.001%，卖出加印花税 0.05%）。
成交明细只写 trades。--statement 核对实际交割费用，只追加 broker_fill_settlement。
"""
from __future__ import annotations

import argparse
import csv
import re
import sqlite3
import sys
from contextlib import closing
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from import_broker_snapshot import parse_orders  # noqa: E402
import winrate_live  # noqa: E402

DATE8 = re.compile(r"\d{8}")
CLOCK = re.compile(r"\d{2}:\d{2}:\d{2}")
CODE6 = re.compile(r"\d{6}")
SIDE = re.compile(r"证券[买卖][入出]")

COMMISSION_RATE = 0.00025
COMMISSION_MIN = 5.0
TRANSFER_RATE = 0.00001
STAMP_RATE = 0.0005


def parse_fill_rows(text: str) -> list[dict]:
    """解析券商「成交明细」表。

    列序：成交日期 成交时间 代码 名称 买卖标志 委托价格 委托数量 委托编号
          成交价格 成交数量 成交金额 成交编号 股东代码
    与「委托表」的差别：没有状态/撤单列，多一列成交价格——不能共用同一套列位。
    """
    rows = []
    for line in text.splitlines():
        parts = line.split()
        if len(parts) < 12:
            continue
        date, clock, code, name, side = parts[0], parts[1], parts[2], parts[3], parts[4]
        if not DATE8.fullmatch(date) or not CLOCK.fullmatch(clock):
            continue
        if not CODE6.fullmatch(code) or not SIDE.fullmatch(side):
            continue
        try:
            order_price = float(parts[5])
            order_qty = int(parts[6])
            order_no = parts[7]
            fill_price = float(parts[8])
            fill_qty = int(parts[9])
            fill_amount = float(parts[10])
        except ValueError:
            continue
        if fill_qty <= 0:
            continue
        rows.append(
            {
                "date": date,
                "time": clock,
                "code": code,
                "name": name,
                "side": side,
                "order_price": order_price,
                "order_qty": order_qty,
                "order_no": order_no,
                "price": fill_price,
                "qty": fill_qty,
                "amount": fill_amount,
                "exec_no": parts[11] if len(parts) > 11 else "",
            }
        )
    return rows


def orders_as_rows(orders: list[dict]) -> list[dict]:
    """把「委托表」里已成交的行转成与成交明细同一形状。"""
    rows = []
    for order in orders:
        if order["filled_qty"] <= 0:
            continue
        rows.append(
            {
                "date": order["date"],
                "time": order["time"],
                "code": order["code"],
                "name": order["name"],
                "side": order["side"],
                "order_price": order["price"],
                "order_qty": order["order_qty"],
                "order_no": order["order_no"],
                "price": order["price"],
                "qty": order["filled_qty"],
                "amount": order["filled_amount"] or order["price"] * order["filled_qty"],
                "exec_no": "",
            }
        )
    return rows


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


def existing_count(
    conn: sqlite3.Connection,
    code: str,
    direction: str,
    price: float,
    shares: int,
    date: str,
) -> int:
    row = conn.execute(
        "SELECT COUNT(*) FROM trades WHERE code=? AND direction=? AND price=? AND shares=? "
        "AND substr(traded_at,1,10)=?",
        (code, direction, price, shares, date),
    ).fetchone()
    return int(row[0] or 0)


def main() -> int:
    parser = argparse.ArgumentParser()
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--text-file")
    source.add_argument("--register-p02", type=int, help="当日 P-02 推送行 ID，登记已有委托")
    parser.add_argument("--order-no", help="券商原始委托编号，仅可在成交前登记")
    source.add_argument("--statement", type=Path, help="核对实盘交割费用，使用对账命令导出的完整 CSV")
    parser.add_argument("--db", required=True)
    parser.add_argument("--apply", action="store_true", help="真正写库；默认只打印")
    args = parser.parse_args()

    if args.register_p02 is not None:
        from auction_selection_review import load_snapshot, clock
        path = Path(args.db).resolve()
        try:
            with closing(sqlite3.connect(path.as_uri() + ("?mode=rw" if args.apply else "?mode=ro"),
                                         uri=True, timeout=10)) as db:
                db.execute("BEGIN IMMEDIATE" if args.apply else "BEGIN")
                day = clock().date()
                snap = load_snapshot(path.parent / "auction_selection" / f"{day}.json", day)
                stamp = clock().strftime("%Y-%m-%d %H:%M:%S")
                winrate_live.register(db, args.register_p02, args.order_no, snap, stamp, args.apply)
                db.commit()
                print("登记完成，未下单" if args.apply else "登记预览，未写库")
        except (ValueError, OSError, sqlite3.Error, TypeError, KeyError) as error:
            parser.error(str(error))
        return 0
    if args.order_no is not None:
        parser.error("--order-no 只配合 --register-p02 使用")
    if args.statement:
        uri = Path(args.db).resolve().as_uri() + ("?mode=rw" if args.apply else "?mode=ro")
        try:
            with closing(sqlite3.connect(uri, uri=True, timeout=10)) as db:
                db.row_factory = sqlite3.Row
                db.execute("BEGIN IMMEDIATE" if args.apply else "BEGIN")
                with args.statement.open(encoding="utf-8-sig", newline="") as statement:
                    count = winrate_live.import_statement(db, statement, args.apply)
                if args.apply:
                    db.commit()
                    print(f"新增核对 {count} 条")
                    winrate_live.show_after_import(args.db)
                else:
                    print(f"预览，将新增核对 {count} 条，未写库")
        except (ValueError, OSError, sqlite3.Error, csv.Error) as error:
            parser.error(str(error))
        return 0

    text = Path(args.text_file).read_text()
    orders = parse_orders(text)
    rows = orders_as_rows(orders)
    kind = "委托表"
    skipped = [order for order in orders if order["filled_qty"] <= 0]
    if not rows:
        rows = parse_fill_rows(text)
        kind = "成交明细"
        skipped = []
    if not rows:
        print(
            "未解析到成交行；需要日期/时间/代码/买卖标志 + 成交数量（委托表里的成交数量或成交明细）",
            file=sys.stderr,
        )
        return 2

    conn = sqlite3.connect(args.db, timeout=30)
    conn.execute("PRAGMA busy_timeout = 30000")
    inserted = 0
    already = 0
    try:
        print(f"识别为{kind}：成交 {len(rows)} 笔｜非成交 {len(skipped)} 条")
        for order in skipped:
            print(
                f"  跳过 {order['date']} {order['time']} {order['code']} {order['name']} "
                f"{order['side']} {order['price']:.2f}×{order['order_qty']} 状态{order['status']}"
            )
        remaining: dict[tuple, int] = {}
        for row in rows:
            direction = "buy" if row["side"].startswith("证券买") else "sell"
            date = f"{row['date'][:4]}-{row['date'][4:6]}-{row['date'][6:]}"
            key = (row["code"], direction, row["price"], row["qty"], date)
            if key not in remaining:
                remaining[key] = existing_count(
                    conn, row["code"], direction, row["price"], row["qty"], date
                )
            commission, stamp = fees_for(direction, row["amount"])
            if remaining[key] > 0:
                remaining[key] -= 1
                already += 1
                marker = "已存在"
            else:
                marker = "新增"
            print(
                f"  {marker} {date} {row['time']} {row['code']} {row['name']} {direction} "
                f"{row['qty']}@{row['price']:.3f} 金额 {row['amount']:.2f} "
                f"费 {commission:.2f}+{stamp:.2f} 委托 {row['order_no']}"
            )
            if marker == "已存在" or not args.apply:
                continue
            traded_at = f"{date} {row['time']}"
            reason = (
                f"券商成交明细：{traded_at} "
                f"{'买入' if direction == 'buy' else '卖出'} "
                f"{row['qty']}@{row['price']:.3f}，成交金额 {row['amount']:.2f}；"
                f"委托编号 {row['order_no']}"
                + (f"；成交编号 {row['exec_no']}" if row.get("exec_no") else "")
                + "；费用按东财默认估算"
            )
            conn.execute(
                "INSERT INTO trades (code, name, direction, price, shares, amount, reason, "
                "traded_at, source, snapshot_id, commission_amount, stamp_tax_amount, "
                "slippage_amount) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,0)",
                (
                    row["code"],
                    row["name"],
                    direction,
                    row["price"],
                    row["qty"],
                    row["amount"],
                    reason,
                    traded_at,
                    "manual_broker",
                    latest_snapshot(conn, date),
                    commission,
                    stamp,
                ),
            )
            inserted += 1
        if args.apply:
            conn.commit()
            print(f"\n写入 {inserted} 笔，跳过已存在 {already} 笔（source=manual_broker）")
            winrate_live.show_after_import(args.db)
        else:
            print(f"\ndry-run：未写库（将写入 {len(rows) - already} 笔，已存在 {already} 笔）")
    finally:
        conn.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
