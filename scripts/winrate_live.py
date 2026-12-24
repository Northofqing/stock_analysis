"""从新开仓开始只读统计一个实盘账户。默认起点为 2026-12-21 上海时间。"""
import argparse
import csv
import json
import sqlite3
import re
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
    return db.execute("""SELECT id, traded_at, code, direction, shares, amount, reason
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
        try:
            fee = Decimal(str(row["fees"]))
        except InvalidOperation:
            raise ValueError("已存交割费用格式错误") from None
        if not fee.is_finite() or fee < 0 or not row["receipt_id"].strip():
            raise ValueError("已存交割费用或凭证无效")
        checked[row["id"]] = (row["receipt_id"], fee)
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


def register(db, push_id, order_no, snapshot, stamp, apply):
    """登记已有券商委托与信号的关系，不创建任何委托。时间取本机，CLI 禁止回填。"""
    day = stamp[:10]
    push = db.execute("""SELECT code, push_price, metric_json, push_time FROM pushed_stocks
        WHERE id=? AND push_kind='P-02' AND substr(push_time,1,10)=? AND push_time<=?""",
        (push_id, day, stamp)).fetchone()
    if (not push or snapshot.get("date") != day or snapshot.get("version") != 2
            or not re.fullmatch(r"[A-Za-z0-9_-]{1,48}", order_no or "")):
        raise ValueError("当日信号、冻结日期或委托号不符")
    code, price, raw, _ = push
    row = next((r for r in snapshot["rows"] if r["code"] == code), None)
    metrics = json.loads(raw)
    if (not snapshot.get("round_id") or metrics.get("auction_round_id") != snapshot["round_id"]
            or not row or not row.get("rank") or row.get("reason") != "qualified"
            or price <= 0 or row["price"] != price or row["ratio"] != metrics.get("vol_ratio")
            or row["gap_pct"] != metrics.get("price_chg_pct")):
        raise ValueError("信号与冻结量价、批次不符")
    if not apply:
        return
    db.execute("""CREATE TABLE IF NOT EXISTS winrate_intent(
        day TEXT NOT NULL, code TEXT NOT NULL, order_no TEXT NOT NULL, push_id INTEGER NOT NULL,
        version TEXT NOT NULL, round_id TEXT NOT NULL, price REAL NOT NULL, registered_at TEXT NOT NULL,
        PRIMARY KEY(day,order_no))""")
    db.execute("INSERT INTO winrate_intent VALUES(?,?,?,?,?,?,?,?)",
               (day,code,order_no,push_id,"P-02/frozen-v2",snapshot["round_id"],price,stamp))


def linked_entries(db, cohort):
    """只关联成交前登记的同日同股同委托，未关联也保留在全账户分母。"""
    if not db.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='winrate_intent'").fetchone():
        return []
    linked = []
    for cycle in cohort:
        t = cycle[0]
        order = re.search(r"；委托编号 ([^；\s]+)；", t["reason"] or "")
        if not order:
            continue
        intent = db.execute("""SELECT push_id, version, round_id, price, registered_at
            FROM winrate_intent WHERE day=? AND code=? AND order_no=? AND registered_at<?""",
            (t["traded_at"][:10], t["code"], order[1], t["traded_at"][:19])).fetchone()
        if intent:
            linked.append(dict(trade_id=t["id"], signal_id=intent["push_id"],
                               strategy=intent["version"], round_id=intent["round_id"],
                               registered_at=intent["registered_at"], traded_at=t["traded_at"],
                               entry_gap_pct=round((t["amount"]/t["shares"]/intent["price"]-1)*100, 4)))
    return linked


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
        if (t["direction"] not in ("buy", "sell") or not isinstance(t["shares"], int)
                or t["shares"] <= 0 or not isinstance(t["amount"], (float, int))
                or not 0 < t["amount"] < float("inf")):
            raise ValueError(f"成交方向、股数或金额异常，核对成交行 {t['id']}")
        buying = t["direction"] == "buy"
        if buying and not shares[code]:
            active[code] = []
            cycles.append(active[code])
        shares[code] += t["shares"] if buying else -t["shares"]
        if shares[code] < 0:
            raise ValueError(f"卖出超过持仓，核对成交行 {t['id']}")
        if code not in active:
            carry_fills += 1
            if buying and t["id"] not in checked and "期初仓位有新增买入" not in blockers:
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
    linked = linked_entries(db, cohort)
    result.update(linked_entries=len(linked), unlinked_entries=len(cohort)-len(linked),
                  entry_review=linked, closed_drawdown_yuan=None, without_best_entry_day_yuan=None,
                  open_cash_outflow_yuan=None, account_nav_drawdown_pct=None)
    if blockers:
        result["status"] = "待对账"
        return result
    if result["pending_receipts"]:
        return result
    if rows:
        result["status"] = "样本未完成" if cohort else "只有期初仓位成交"
    outflow = sum((Decimal(str(t["amount"])) * (1 if t["direction"] == "buy" else -1)
                   + checked[t["id"]][1] for cycle in cohort if cycle is active.get(cycle[0]["code"])
                   for t in cycle), Decimal(0))
    result["open_cash_outflow_yuan"] = format(outflow, ".2f")
    if not closed:
        return result
    net, stress = [], []
    by_day = Counter()
    cumulative = peak = drawdown = Decimal(0)
    for cycle in sorted(closed, key=lambda c: (c[-1]["traded_at"], c[-1]["id"])):
        paid = proceeds = charges = Decimal(0)
        for t in cycle:
            amount = Decimal(str(t["amount"]))
            if t["direction"] == "buy":
                paid += amount
            else:
                proceeds += amount
            charges += checked[t["id"]][1]
        profit = proceeds - paid - charges
        by_day[cycle[0]["traded_at"][:10]] += profit
        cumulative += profit
        peak = max(peak, cumulative)
        drawdown = max(drawdown, peak - cumulative)
        net.append(profit)
        stress.append(profit - (paid + proceeds) * Decimal("0.002"))
    result["closed_drawdown_yuan"] = format(drawdown, ".2f")
    result["avg_net_yuan"] = format(sum(net)/len(net), ".2f")
    if len(by_day) > 1:
        result["without_best_entry_day_yuan"] = format(sum(net)-max(by_day.values()), ".2f")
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


def shadow_summary(book):
    """复算全量现金守恒，未平仓不进胜负，缺估值不计算净值。"""
    closed = book["closed"]
    net, stress, dates = [], [], Counter()
    for trade in closed:
        lot = trade["lot"]
        paid = lot["price"] * lot["shares"]
        sold = trade["price"] * lot["shares"]
        profit = round(sold-paid-lot["fee"]-trade["fee"], 6)
        if abs(profit-trade["net"]) > 1e-5:
            raise ValueError(f"{book['arm']} 模拟成交净额不符")
        net.append(profit)
        stressed = round(profit-(paid+sold)*0.002, 6)
        if abs(stressed-trade["stress"]) > 1e-5:
            raise ValueError(f"{book['arm']} 模拟成交压力净额不符")
        stress.append(stressed)
        dates[lot["entry"][:10]] += profit
    invested = sum(lot["price"]*lot["shares"] + lot["fee"] for lot in book["open"].values())
    if abs(100000 + sum(net) - invested - book["cash"]) > 0.005:
        raise ValueError(f"{book['arm']} 模拟现金不守恒")
    def rate(values):
        return round(100*sum(v > 0 for v in values)/len(values), 2) if values else None
    return dict(closed=len(net), open=len(book["open"]), entry_days_closed=len(dates),
                net_yuan=round(sum(net), 2), stress_yuan=round(sum(stress), 2),
                net_win_pct=rate(net), stress_win_pct=rate(stress),
                avg_net_yuan=round(sum(net)/len(net), 2) if net else None,
                worst_yuan=round(min(net), 2) if net else None,
                without_best_entry_day_yuan=round(sum(net)-max(dates.values()), 2) if len(dates)>1 else None,
                cash_yuan=round(book["cash"], 2), invested_yuan=round(invested, 2),
                marked_equity_yuan=book["equity"], observed_drawdown_pct=round(book["max_drawdown_pct"], 4))


def daily(db, root, state, sessions):
    """模拟结果和实盘分别展示。过滤股的后续价格仅供研究，绝不补成交。"""
    day = state["day"]
    if state["version"] != "p02-forward-1" or [b["arm"] for b in state["books"]] != [
            "A","B","C","A+5","B+5","C+5"]:
        raise ValueError("模拟账户组别或版本不一致")
    summary = {b["arm"]: shadow_summary(b) for b in state["books"]}
    result = dict(day=day, version=state["version"], live=current(db), simulation=summary,
                  status="tracked" if state["round_id"] else "missing_round",
                  sessions_observed=state["session_count"], attempts=len(state["attempts"]),
                  filtered_marks={}, notes=["模拟和毛涨跌均不计入实盘", "回撤按有效报价采样，缺价不估值"])
    snap = root.parent.parent / "auction_selection" / f"{day}.json"
    if snap.exists() and state["round_id"]:
        frozen = json.loads(snap.read_bytes())
        if frozen["date"] != day or frozen["round_id"] != state["round_id"]:
            raise ValueError("竞价轮次与当日决策不符")
        rows = frozen["rows"]
        valid = sum((row["ratio"] or 0)>0 for row in rows)
        result["coverage"] = dict(requested=len(frozen["requested"]), rows=len(rows),
                                   verified_empty=frozen["verified_empty"], valid_ratio=valid,
                                   valid_ratio_pct=round(100*valid/len(rows), 2) if rows else None)
        result["no_decision"] = [r["code"] for r in rows if r["code"] not in state["decisions"]]
        if result["no_decision"]:
            result["status"] = "incomplete"
    for horizon, prior in zip(("D+1","D+5"), sessions):
        path = root / f"{prior}-session.json"
        if not path.exists():
            result["filtered_marks"][horizon] = None
            continue
        history = json.loads(path.read_bytes())
        if history["day"] != prior or prior >= day or history["version"] != state["version"]:
            raise ValueError("对照历史日期或版本不符")
        marks = []
        for code, decision in history["decisions"].items():
            rejected = {arm: detail["reason"] for arm,detail in decision.get("arms", {}).items()
                        if detail["status"]=="rejected" and arm in ("A","B","C")}
            if not rejected:
                continue
            bar = db.execute("""SELECT close FROM stock_daily WHERE code=? AND date=?
                AND close>0 AND volume>0 AND is_suspended=0""", (code,day)).fetchone()
            marks.append(dict(code=code, rejected=rejected, entry_date=prior,
                              gross_pct=round((bar[0]/decision["price"]-1)*100,4) if bar else None))
        result["filtered_marks"][horizon] = marks
    return result


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--db", type=Path, default=Path.home() /
                        ".local/share/stock-analysis-runtime/data/stock_analysis.db")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--template", action="store_true", help="导出交割单核对表至标准输出")
    mode.add_argument("--statement", type=Path, help="已核对的 UTF-8 CSV，须含实扣费用和唯一凭证号")
    mode.add_argument("--daily",type=Path,help="monitor 冻结的当日对照状态")
    parser.add_argument("--sessions",nargs=2,metavar=("D1","D5"))
    args = parser.parse_args(argv)
    try:
        with closing(sqlite3.connect(args.db.resolve().as_uri() + "?mode=ro", uri=True)) as db:
            db.row_factory = sqlite3.Row
            db.execute("PRAGMA query_only=ON")
            db.execute("BEGIN")
            if args.template:
                template(db, sys.stdout)
                return
            if args.daily:
                state = json.loads(args.daily.read_bytes())
                result = daily(db, args.daily.parent, state, args.sessions or [])
            elif args.statement:
                with args.statement.open(encoding="utf-8-sig", newline="") as statement:
                    result = report(db, statement)
            else:
                result = report(db)
            print(json.dumps(result, ensure_ascii=False, indent=2))
    except (ValueError, OSError, sqlite3.Error, csv.Error) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
