"""从新开仓开始只读统计一个实盘账户。默认起点为 2026-12-21 上海时间。"""
import argparse
import csv
import json
import sqlite3
import sys
from collections import Counter
from contextlib import closing
from decimal import Decimal, InvalidOperation
from pathlib import Path


START = "2026-12-21"
FIELDS = ("trade_id", "traded_at", "code", "direction", "shares", "amount", "receipt_id", "fees")


def snapshot(db, before=None):
    row = db.execute("""SELECT snapshot_id, datetime(effective_at,'+8 hours') AS local_at,
        item_count,confirm_empty
        FROM user_position_snapshot
        WHERE ? IS NULL OR date(effective_at,'+8 hours') < ?
        ORDER BY julianday(effective_at) DESC, rowid DESC LIMIT 1""", (before, before)).fetchone()
    if not row:
        raise ValueError("缺期初持仓快照，无法区分旧仓与新仓")
    holdings = dict(db.execute("""SELECT code,quantity FROM user_position_snapshot_item
        WHERE snapshot_id=?""", (row["snapshot_id"],)))
    if len(holdings) != row["item_count"] or (not holdings and not row["confirm_empty"]):
        raise ValueError("持仓快照不完整")
    return row["local_at"], Counter(holdings)


def trades(db):
    return db.execute("""SELECT id, traded_at, code, direction, shares, amount
        FROM trades WHERE source='manual_broker' AND traded_at>=?
        ORDER BY traded_at,id""", (START,)).fetchall()


def identity(t):
    return (str(t["id"]), t["traded_at"], t["code"], t["direction"], str(t["shares"]),
            format(Decimal(str(t["amount"])), ".2f"))


def template(db, output):
    rows = trades(db)
    checked = saved_receipts(db, rows)
    writer = csv.writer(output)
    writer.writerow(FIELDS)
    for t in rows:
        writer.writerow((*identity(t), *checked.get(t["id"], ("", ""))))


def saved_receipts(db, rows):
    if not db.execute("""SELECT 1 FROM sqlite_master
        WHERE type='table' AND name='broker_fill_settlement'""").fetchone():
        return {}
    current_rows = {identity(t) for t in rows}
    checked = {}
    for row in db.execute("""SELECT trade_id AS id,traded_at,code,direction,shares,amount,receipt_id,fees
                             FROM broker_fill_settlement"""):
        if identity(row) not in current_rows:
            raise ValueError(f"已核对的成交行 {row['id']} 缺失或发生变化")
        checked[row["id"]] = (row["receipt_id"], Decimal(row["fees"]))
    return checked


def read_receipts(rows, statement, saved):
    reader = csv.reader(statement)
    if tuple(next(reader, [])) != FIELDS:
        raise ValueError("交割单核对表列名与模板不一致")
    expected = {identity(t): t["id"] for t in rows}
    receipts, checked = set(), {}
    for line, record in enumerate(reader, 2):
        if len(record) != len(FIELDS) or tuple(record[:-2]) not in expected:
            raise ValueError(f"第 {line} 行重复或与成交台账不符")
        receipt = record[-2].strip()
        if not receipt or receipt in receipts:
            raise ValueError(f"第 {line} 行交割凭证编号缺失或重复")
        receipts.add(receipt)
        try:
            fee = Decimal(record[-1])
        except InvalidOperation:
            raise ValueError(f"第 {line} 行缺少实扣费用或格式错误") from None
        if not fee.is_finite() or fee < 0:
            raise ValueError(f"第 {line} 行费用无效")
        trade_id = expected.pop(tuple(record[:-2]))
        if trade_id in saved and saved[trade_id] != (receipt, fee):
            raise ValueError(f"成交行 {trade_id} 与已核实凭证冲突，未覆盖")
        checked[trade_id] = (receipt, fee)
    if expected:
        raise ValueError(f"核对表缺少 {len(expected)} 条成交")
    return checked


def import_statement(db, statement, apply):
    """在调用者的事务内核对全表，仅显式提交时追加新凭证。"""
    rows = trades(db)
    saved = saved_receipts(db, rows)
    checked = read_receipts(rows, statement, saved)
    new = [(*identity(t), checked[t["id"]][0], str(checked[t["id"]][1]))
           for t in rows if t["id"] not in saved]
    if apply and new:
        db.execute("""CREATE TABLE IF NOT EXISTS broker_fill_settlement(
            trade_id INTEGER PRIMARY KEY REFERENCES trades(id), traded_at TEXT NOT NULL,
            code TEXT NOT NULL, direction TEXT NOT NULL, shares INTEGER NOT NULL, amount TEXT NOT NULL,
            receipt_id TEXT UNIQUE NOT NULL, fees TEXT NOT NULL,
            checked_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP)""")
        db.executemany("""INSERT INTO broker_fill_settlement
            (trade_id,traded_at,code,direction,shares,amount,receipt_id,fees)
            VALUES (?,?,?,?,?,?,?,?)""", new)
    return len(new)


def unsettled_sources(db):
    # 快照导入器按相邻快照的正差额写推断买入。核对同一时间段的真实净买入量，
    # 不使用推断价格，也不把推断行加入真实成交集合。
    return db.execute("""
        WITH snaps AS (
            SELECT snapshot_id, datetime(effective_at,'+8 hours') AS at_time,
                   lag(snapshot_id) OVER w AS prev_id,
                   lag(datetime(effective_at,'+8 hours')) OVER w AS prev_time
            FROM user_position_snapshot
            WINDOW w AS (ORDER BY julianday(effective_at), rowid)
        )
        SELECT 1 FROM trades t
        LEFT JOIN snaps s ON t.snapshot_id=s.snapshot_id
        LEFT JOIN user_position_snapshot_item cur ON cur.snapshot_id=s.snapshot_id AND cur.code=t.code
        LEFT JOIN user_position_snapshot_item prev ON prev.snapshot_id=s.prev_id AND prev.code=t.code
        WHERE t.traded_at>=? AND t.source!='manual_broker'
          AND NOT (t.source='manual' AND COALESCE(t.reason,'')='virtual')
          AND (t.source!='snapshot_inferred' OR t.direction!='buy' OR s.prev_id IS NULL
               OR t.traded_at!=s.at_time OR cur.quantity IS NULL
               OR t.shares!=cur.quantity-COALESCE(prev.quantity,0)
               OR t.shares!=COALESCE((
                   SELECT sum(CASE WHEN b.direction='buy' THEN b.shares ELSE -b.shares END)
                   FROM trades b WHERE b.source='manual_broker' AND b.code=t.code
                   AND b.traded_at>s.prev_time AND b.traded_at<=s.at_time
               ),0))
        LIMIT 1""", (START,)).fetchone()


def report(db, statement=None):
    initial_at, shares = snapshot(db, START)
    latest_at, actual = snapshot(db)
    blockers = []
    if db.execute("""SELECT 1 FROM trades WHERE traded_at>? AND traded_at<?
        AND source='manual_broker' LIMIT 1""", (initial_at, START)).fetchone():
        blockers.append("期初快照后还有窗口前成交")
    if unsettled_sources(db):
        blockers.append("存在待核实的其他来源流水")
    rows = trades(db)
    checked = saved_receipts(db, rows)
    if statement is not None:
        checked = read_receipts(rows, statement, checked)
    active, cycles = {}, []
    carry_fills = 0
    for t in rows:
        code = t["code"]
        buying = t["direction"] == "buy"
        if buying and not shares[code]:
            active[code] = []
            cycles.append(active[code])
        shares[code] += t["shares"] if buying else -t["shares"]
        if shares[code] < 0:
            raise ValueError(f"卖出超过持仓，核对成交行 {t['id']}")
        if code not in active:
            carry_fills += 1
            if buying and "期初仓位有新增买入" not in blockers:
                blockers.append("期初仓位有新增买入")
            continue
        active[code].append(t)
        if not shares[code]:
            del active[code]
    # 按首次买入顺序锁定，防止慢平仓的亏损被后续快速盈利替换。
    cohort = cycles[:100]
    closed = [cycle for cycle in cohort if cycle is not active.get(cycle[0]["code"])]
    if rows and latest_at < rows[-1]["traded_at"][:19]:
        blockers.append("期末持仓快照滞后")
    elif +shares != +actual:
        blockers.append("持仓数量不符")
    result = dict(start=START, opening_snapshot=initial_at, latest_snapshot=latest_at,
                  blockers=blockers, carry_fills=carry_fills, pending_receipts=len(rows)-len(checked),
                  opened=len(cohort), closed=len(closed), open=len(cohort)-len(closed),
                  later_opened=len(cycles)-len(cohort),
                  entry_days=len({cycle[0]["traded_at"][:10] for cycle in cohort}),
                  status="待核实交割单" if rows else "尚无新成交",
                  net_win_pct=None, stress_win_pct=None, net_yuan=None)
    if blockers:
        result["status"] = "待对账"
        return result
    if result["pending_receipts"]:
        return result
    if rows:
        result["status"] = "样本未完成" if cohort else "只有期初仓位成交"
    if not closed:
        return result
    net, stress = [], []
    for cycle in closed:
        paid = proceeds = charges = Decimal(0)
        for t in cycle:
            amount = Decimal(str(t["amount"]))
            if t["direction"] == "buy":
                paid += amount
            else:
                proceeds += amount
            charges += checked[t["id"]][1]
        profit = proceeds - paid - charges
        net.append(profit)
        stress.append(profit - (paid + proceeds) * Decimal("0.002"))
    gains, losses = [x for x in net if x > 0], [x for x in net if x < 0]
    wins = len(gains)
    stress_wins = sum(x > 0 for x in stress)
    needed, remaining = max(0, 80 - wins), 100 - len(net)
    result.update(wins=wins, net_yuan=format(sum(net), ".2f"), stress_yuan=format(sum(stress), ".2f"),
                  worst_net_yuan=format(min(net), ".2f"),
                  avg_win_yuan=format(sum(gains) / wins, ".2f") if gains else None,
                  avg_loss_yuan=format(sum(losses) / len(losses), ".2f") if losses else None,
                  net_win_pct=round(100 * wins / len(net), 2),
                  stress_win_pct=round(100 * stress_wins / len(net), 2),
                  wins_needed=needed, remaining_nonwins=max(0, remaining - needed),
                  required_win_pct=round(100 * needed / remaining, 2) if remaining >= needed and remaining else None)
    if needed > remaining:
        result["status"] = "本组已无法达到80%"
    elif len(net) == 100:
        if sum(net) <= 0:
            result["status"] = "胜率达标但净额未过关"
        elif stress_wins < 80 or sum(stress) <= 0:
            result["status"] = "压力测试未过关"
        elif result["entry_days"] < 40:
            result["status"] = "买入日期不足40天"
        else:
            result["status"] = "本组达到观察目标，仍需独立复核"
    return result


def current(db):
    """供对账和巡检共用。缺失证据只影响实盘段，不改变宿主任务的状态。"""
    try:
        return report(db)
    except (ValueError, sqlite3.Error) as error:
        return dict(start=START, status="待对账", blockers=[str(error)],
                    net_win_pct=None, stress_win_pct=None, net_yuan=None)


def summary(result):
    parts = [f"实盘新仓 {result['start']} 起", result["status"]]
    if "opened" in result:
        parts.extend((f"已开 {result['opened']}/100", f"已平 {result['closed']}",
                      f"未平 {result['open']}", f"买入日 {result['entry_days']}"))
    if result.get("pending_receipts"):
        parts.append(f"待核对 {result['pending_receipts']} 条")
    if result["net_win_pct"] is not None:
        parts.extend((f"胜率 {result['net_win_pct']:.2f}%", f"净额 {result['net_yuan']} 元",
                      f"压力胜率 {result['stress_win_pct']:.2f}%"))
        if result["required_win_pct"] is not None:
            parts.append(f"还需 {result['wins_needed']} 胜")
    return "｜".join(parts + result["blockers"])


def show_after_import(path):
    """入口写入已提交。另开只读快照展示，避免将统计失败误报为导入失败。"""
    try:
        with closing(sqlite3.connect(Path(path).resolve().as_uri() + "?mode=ro", uri=True)) as db:
            db.row_factory = sqlite3.Row
            db.execute("BEGIN")
            print(summary(current(db)))
    except sqlite3.Error as error:
        print(f"导入已提交，实盘统计暂不可用，{error}", file=sys.stderr)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--db", type=Path, default=Path.home() /
                        ".local/share/stock-analysis-runtime/data/stock_analysis.db")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--template", action="store_true", help="导出交割单核对表至标准输出")
    mode.add_argument("--statement", type=Path, help="已核对的 UTF-8 CSV，须含实扣费用和唯一凭证号")
    args = parser.parse_args(argv)
    try:
        with closing(sqlite3.connect(args.db.resolve().as_uri() + "?mode=ro", uri=True)) as db:
            db.row_factory = sqlite3.Row
            db.execute("PRAGMA query_only=ON")
            db.execute("BEGIN")
            if args.template:
                template(db, sys.stdout)
                return
            if args.statement:
                with args.statement.open(encoding="utf-8-sig", newline="") as statement:
                    result = report(db, statement)
            else:
                result = report(db)
            print(json.dumps(result, ensure_ascii=False, indent=2))
    except (ValueError, OSError, sqlite3.Error, csv.Error) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
