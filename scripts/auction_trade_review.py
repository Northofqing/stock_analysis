"""按放量模拟买入批次复核净胜率。首笔委托报价只作对照，拒单不补成交。"""
import argparse
import datetime as dt
import json
import math
import sqlite3
from collections import Counter, defaultdict
from contextlib import closing
from pathlib import Path
from statistics import mean

if __package__:
    from .auction_selection_review import DATA, load_snapshot
    from .reliability_common import SHANGHAI, clock, date
else:
    from auction_selection_review import DATA, load_snapshot
    from reliability_common import SHANGHAI, clock, date

MICRO = 1_000_000


def classify(db, root, snapshots, prefix, order, day):
    """只在首次模拟委托判定。拒绝后再成交也不得改写最初的报价。"""
    plan = order["plan_id"]
    suffix = plan.removeprefix(prefix)
    if not suffix.isdecimal() or plan != prefix + str(int(suffix)):
        return "plan_mismatch", ()
    push = db.execute("""SELECT code,push_time,push_price,metric_json FROM pushed_stocks
                         WHERE id=? AND push_kind='P-02'""", (int(suffix),)).fetchone()
    if not push or push[0] != order["code"] or push[1][:10] != str(day):
        return "push_mismatch", ()
    metrics = json.loads(push[3])
    if not metrics.get("auction_round_id"):
        return "legacy_or_live", ()
    if day not in snapshots:
        path = root / f"{day}.json"
        snapshots[day] = load_snapshot(path, day) if path.exists() else None
    snap = snapshots[day]
    if not snap or snap.get("round_id") != metrics["auction_round_id"]:
        return "round_mismatch", ()
    row = next((r for r in snap["rows"] if r["code"] == order["code"]), None)
    if (not row or row["rank"] is None or row["ratio"] != metrics.get("vol_ratio")
            or row["price"] != push[2] or row["gap_pct"] != metrics.get("price_chg_pct")):
        return "signal_mismatch", ()
    quote = clock(order["quote_observed_at"])
    placed = clock(order["occurred_at"])
    if (quote.date() != day
            or not dt.time(9, 30) <= quote.time() < dt.time(11, 30)
            or not 0 <= (placed - quote).total_seconds() <= 5 or order["quote_price"] <= 0):
        return "quote_unavailable", ()
    groups = ["A", "top2" if row["rank"] <= 2 else "rest"]
    ma20, ma60 = row["ma20"], row["ma60"]
    if not all(isinstance(v, (float, int)) and math.isfinite(v) and v > 0 for v in (ma20, ma60)):
        groups.append("history_missing")
    elif order["quote_price"] / MICRO < ma60 and ma20 < ma60:
        groups.append("blocked")
    else:
        groups.append("B")
        if row["rank"] <= 2:
            groups.append("top2_pass")
    return None, groups


def summary(lots):
    closed = [lot for lot in lots if not lot["remaining"]]
    net = [lot["net"] for lot in closed]
    # 额外双边 0.2% 假设。整数放大 500 倍判正，避免舍入改变胜负。
    stress = [lot["net"] * 500 - lot["turnover"] for lot in closed]
    wins = sum(x > 0 for x in net)
    by_day = Counter()
    for lot in closed:
        by_day[lot["day"]] += lot["net"]
    pending = len(lots) - len(net)
    # 固定已买批次，分别假设余下全部未胜或全部获胜。不是未来概率区间。
    bounds = [round(100*n/len(lots), 2) for n in (wins, wins + pending)] if lots else None
    return dict(bought=len(lots), open=pending, entry_days=len({lot["day"] for lot in lots}),
                possible_win_pct=bounds,
                net_without_best_day_yuan=(sum(net)-max(by_day.values()))/MICRO if len(by_day)>1 else None,
                net_without_worst_day_yuan=(sum(net)-min(by_day.values()))/MICRO if len(by_day)>1 else None,
                open_shares=sum(lot["remaining"] for lot in lots), closed=len(net), wins=wins,
                flat=net.count(0), net_win_pct=round(100*wins/len(net), 2) if net else None,
                net_yuan=sum(net)/MICRO if net else None,
                stress_net_yuan=sum(stress)/(500*MICRO) if net else None,
                stress_win_pct=round(100*sum(x > 0 for x in stress)/len(net), 2) if net else None)


def paired(left, right):
    """仅比较当日两边均有成交且全部平仓的批次，先逐笔扣费收益率，再按日等权。"""
    days = defaultdict(lambda: [[], []])
    for side, lots in enumerate((left, right)):
        for lot in lots:
            days[lot["day"]][side].append(lot)
    differences = []
    for a, b in days.values():
        if not a or not b or any(lot["remaining"] for lot in a + b):
            continue
        x, y = (mean(100 * lot["net"] / lot["debit"] for lot in side) for side in (a, b))
        differences.append(x - y)
    return dict(days=len(differences),
                mean_difference_pp=round(mean(differences), 4) if differences else None,
                without_best_day_pp=round(mean(sorted(differences)[:-1]), 4) if len(differences)>1 else None)


def review_trades(db, root, start, end, through, account=None):
    if not start <= end <= through:
        raise ValueError("需要 起始日 ≤ 入场截止日 ≤ 结算截止日")
    accounts = db.execute("""SELECT account_id,epoch_id,money_model FROM paper_ledger_account
                             WHERE ? IS NULL OR account_id=?""", (account, account)).fetchall()
    if len(accounts) != 1 or accounts[0][2] != "micro-cny-half-up-v1":
        raise ValueError("须指定唯一支持微元记账的模拟账户")
    account_id, epoch, _ = accounts[0]
    prefix = f"paper:{epoch}:pushed-stock-buy-v1:"
    first, snapshots, lots = {}, {}, {}
    attempts, excluded = Counter(), Counter()
    events = db.execute("""
        SELECT e.seq,e.command_id,e.business_plan_id,e.is_terminal,e.payload,
               t.plan_id,t.code,t.direction,t.status,t.quantity,t.fill_price
        FROM paper_ledger_event e LEFT JOIN paper_trades t ON t.id=e.paper_trade_id
        WHERE e.account_id=? AND json_type(e.payload,'$.Order')='object' ORDER BY e.seq
    """, (account_id,))
    for seq, command, plan, terminal, payload, *trade in events:
        o = json.loads(payload)["Order"]
        day = clock(o["occurred_at"]).date()
        if day < start or day > through:
            continue
        buy = o["direction"] == "buy"
        if buy:
            if day > end or o["decision_basis"].split(" | ", 1)[0] != "VolumeSurge":
                continue
            attempts[o["status"]] += 1
            if plan not in first:
                first[plan] = (o["code"], day, classify(db, root, snapshots, prefix, o, day))
            elif first[plan][:2] != (o["code"], day):
                raise ValueError(f"模拟事件 {seq} 重试时证券或交易日改变")
        elif o["direction"] != "sell" or o["status"] != "Filled":
            continue
        if plan != o["plan_id"] or bool(terminal) != (o["status"] != "Rejected"):
            raise ValueError(f"模拟事件 {seq} 计划或终态不一致")
        if o["status"] != "Filled":
            continue
        legs = o["lot_changes"]
        if not buy and not any(leg["before"]["lot_id"] in lots for leg in legs):
            continue
        qty = o["quantity"]
        if (trade[:5] != [plan, o["code"], o["direction"], "Filled", qty]
                or not trade[5] or qty <= 0 or not legs):
            raise ValueError(f"模拟事件 {seq} 无法匹配成交")
        price = round(trade[5]*MICRO)
        fee = o["commission"] + o["stamp"]
        if (price <= 0 or fee < 0 or o["cash_delta"] != (-1 if buy else 1)*price*qty - fee):
            raise ValueError(f"模拟事件 {seq} 成交价、数量、费用与现金不符")
        if buy:
            lot = legs[0]["after"]
            key = lot["lot_id"]
            if (key != "fill:" + command or key in lots or len(legs) != 1
                    or lot["basis_price"] != price or lot["code"] != o["code"]
                    or lot["quantity"] != qty or lot["acquired_on"] != str(day)):
                raise ValueError(f"模拟事件 {seq} 买入批次不一致")
            reason, groups = first[plan][2]
            if reason:
                excluded[reason] += 1
            lots[key] = dict(seq=seq, groups=groups, remaining=qty, state=lot, day=day,
                             net=o["cash_delta"], debit=-o["cash_delta"], turnover=qty*price)
            continue
        # 按实际批次变化分配卖费。累计分摊让微元尾差留在最后一段。
        sold = basis = allocated = 0
        for leg in legs:
            before, after = leg["before"], leg["after"]
            remain = after["quantity"] if after else 0
            take = before["quantity"] - remain
            if take <= 0 or before["code"] != o["code"] or before["sellable_from"] > str(day):
                raise ValueError(f"模拟事件 {seq} 卖出数量或可卖日不一致")
            sold += take
            basis += take * before["basis_price"] + before["buy_fee_remaining"] - (
                after["buy_fee_remaining"] if after else 0)
            sell_fee = fee * sold // qty - allocated
            allocated += sell_fee
            entry = lots.get(before["lot_id"])
            if entry is None:
                continue
            if entry["state"] != before:
                raise ValueError(f"模拟事件 {seq} 卖出前批次状态不一致")
            entry.update(remaining=remain, state=after)
            entry["net"] += take*price - sell_fee
            entry["turnover"] += take*price
            if not remain:
                reason = o["decision_basis"].split(" | ")[0].removeprefix("BR-234四大铁律卖出:")
                entry["exit"] = reason.split("（")[0].split("(")[0]
        if sold != qty or o["realized_delta"] != o["cash_delta"] - basis:
            raise ValueError(f"模拟事件 {seq} 已实现损益不一致")
    groups = {k: [] for k in ("all", "A", "B", "blocked", "history_missing", "top2", "rest", "top2_pass")}
    exits = defaultdict(list)
    for lot in lots.values():
        groups["all"].append(lot)
        for k in lot["groups"]:
            groups[k].append(lot)
        if not lot["remaining"]:
            exits[lot["exit"]].append(lot)
    return dict(start=str(start), end=str(end), through=str(through),
                metric="模拟买入批次，全部卖出后按实际现金净额判胜。A/B 为原成交子集。",
                attempts=dict(attempts), plans=len(first), excluded=dict(excluded),
                paired_top2_vs_rest=paired(groups["top2"], groups["rest"]),
                paired_pass_vs_blocked=paired(groups["B"], groups["blocked"]),
                groups={k: summary(values) for k, values in groups.items()},
                exits={k: summary(values) for k, values in exits.items()})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    today = dt.datetime.now(SHANGHAI).date()
    parser.add_argument("--start", type=date, required=True)
    parser.add_argument("--end", type=date, help="买入截至日期")
    parser.add_argument("--through", type=date, default=today, help="卖出结算截至日期，含当日已发生事件")
    parser.add_argument("--data", type=Path, default=DATA)
    parser.add_argument("--account")
    args = parser.parse_args()
    if args.through > today:
        parser.error("不能使用未来结算日期")
    data = args.data.resolve()
    with closing(sqlite3.connect((data / "stock_analysis.db").as_uri()+"?mode=ro", uri=True)) as db:
        db.execute("PRAGMA query_only=ON")
        db.execute("BEGIN")
        result = review_trades(db, data/"auction_selection", args.start, args.end or args.through,
                               args.through, args.account)
    print(json.dumps(result, ensure_ascii=False, indent=2))
