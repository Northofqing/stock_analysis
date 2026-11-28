#!/usr/bin/env python3
"""虚拟盘全仓影子（只读）：用 paper_trades 的买卖信号，模拟单票全仓的现金/净值。

口径：
- 选股三臂（只记录对照，不把任何一臂当策略）：
  first     同一批最早成交（旧行为）
  top_vol   同一批 vol_ratio 最高（平手取最早 ts）
  group_vol 先过滤 price_chg_pct<=3.0（批 9 唯一 D+1 正组），再取 vol_ratio 最高
  一批只取 1 只；其余记 skipped，不参与模拟。
- 买入：用全部可用现金（减 buffer）按 100 股整手下单；同一时间只持 1 只。
- 卖出：paper_trades 的卖出信号若命中持仓，全部卖出；T+1 校验。
- 费用：佣金 max(5, 0.03%) 双边 + 印花 0.05% 卖出 + 过户费 0.001% 双边。
- 不写库，不改 paper 账本；只输出 JSON/文本。

用法：
  # 前向影子（清空/新 epoch：32,945.55 现金，0 持仓；5 个 lot 留在原账本）
  python3 scripts/paper_all_in_shadow.py --db <stock_analysis.db> --since 2026-11-26 \
      --start-cash 32945.55 --all-ranks --json --out <daily.json>
  # 单臂回放（只验证逻辑，标记价用当前 paper quote，不是历史收益）
  python3 scripts/paper_all_in_shadow.py --db <stock_analysis.db> --since 2026-11-01 --rank group_vol
  python3 scripts/paper_all_in_shadow.py --self-test
"""
from __future__ import annotations

import argparse
import json
import sqlite3
import sys
from pathlib import Path

COMMISSION_RATE = 0.0003
MIN_COMMISSION = 5.0
STAMP_RATE = 0.0005
TRANSFER_RATE = 0.00001


def buy_fee(amount: float) -> tuple[float, float]:
    commission = max(MIN_COMMISSION, amount * COMMISSION_RATE)
    transfer = amount * TRANSFER_RATE
    return commission, transfer


def sell_fee(amount: float) -> tuple[float, float, float]:
    commission = max(MIN_COMMISSION, amount * COMMISSION_RATE)
    stamp = amount * STAMP_RATE
    transfer = amount * TRANSFER_RATE
    return commission, stamp, transfer


def parse_pushed_id(plan_id: str | None) -> int | None:
    if not plan_id:
        return None
    marker = "pushed-stock-buy-v1:"
    idx = plan_id.find(marker)
    if idx < 0:
        return None
    digits = ""
    for ch in plan_id[idx + len(marker) :]:
        if ch.isdigit():
            digits += ch
        else:
            break
    return int(digits) if digits else None


def load_trades(con: sqlite3.Connection, since: str | None) -> list[dict]:
    where = ["status='Filled'", "direction in ('buy','sell')"]
    params: list[str] = []
    if since:
        where.append("date(ts) >= ?")
        params.append(since)
    rows = con.execute(
        "SELECT id, code, name, direction, COALESCE(fill_price, price), quantity, "
        "date(ts), ts, plan_id FROM paper_trades WHERE "
        + " AND ".join(where)
        + " ORDER BY ts, id",
        params,
    ).fetchall()
    return [
        {
            "id": row[0],
            "code": row[1],
            "name": row[2],
            "direction": row[3],
            "price": float(row[4]),
            "quantity": int(row[5]),
            "date": row[6],
            "ts": row[7],
            "plan_id": row[8],
            "pushed_id": parse_pushed_id(row[8]),
            "vol_ratio": 0.0,
            "batch_key": row[6],
        }
        for row in rows
    ]


def load_pushed_ranks(con: sqlite3.Connection, ids: set[int | None]) -> dict[int, dict]:
    clean = sorted({int(i) for i in ids if i is not None})
    if not clean:
        return {}
    placeholders = ",".join("?" * len(clean))
    rows = con.execute(
        f"SELECT id, push_time, consumed_at, metric_json FROM pushed_stocks "
        f"WHERE id IN ({placeholders})",
        clean,
    ).fetchall()
    ranks: dict[int, dict] = {}
    for row in rows:
        try:
            metric = json.loads(row[3] or "{}")
        except json.JSONDecodeError:
            metric = {}
        vol = metric.get("vol_ratio")
        price_chg = metric.get("price_chg_pct")
        ranks[int(row[0])] = {
            "vol_ratio": float(vol) if isinstance(vol, (int, float)) else 0.0,
            "price_chg_pct": float(price_chg) if isinstance(price_chg, (int, float)) else 0.0,
            "push_time": row[1],
            "consumed_at": row[2],
        }
    return ranks


def attach_ranks(trades: list[dict], ranks: dict[int, dict]) -> list[dict]:
    for trade in trades:
        pushed_id = trade.get("pushed_id")
        rank = ranks.get(pushed_id) if isinstance(pushed_id, int) else None
        if rank:
            trade["vol_ratio"] = rank["vol_ratio"]
            trade["price_chg_pct"] = rank["price_chg_pct"]
            trade["batch_key"] = rank["consumed_at"] or rank["push_time"] or trade["date"]
        else:
            trade["price_chg_pct"] = trade.get("price_chg_pct", 0.0)
            trade["batch_key"] = trade["batch_key"] or trade["date"]
    return trades


RANK_MODES = ("first", "top_vol", "group_vol")


def select_buys(trades: list[dict], mode: str) -> tuple[list[dict], list[dict]]:
    if mode not in RANK_MODES:
        raise ValueError(f"unknown rank mode: {mode}")
    buys = [t for t in trades if t["direction"] == "buy"]
    sells = [t for t in trades if t["direction"] == "sell"]
    batches: dict[str, list[dict]] = {}
    for trade in buys:
        batches.setdefault(trade["batch_key"], []).append(trade)
    selected: list[dict] = []
    skipped: list[dict] = []
    for key, group in batches.items():
        if mode == "group_vol":
            eligible = [t for t in group if t.get("price_chg_pct", 0.0) <= 3.0]
            eligible_ids = {t["id"] for t in eligible}
            for other in group:
                if other["id"] not in eligible_ids:
                    skipped.append(
                        {
                            **other,
                            "reason": (
                                f"price_chg {other.get('price_chg_pct', 0.0)} > 3.0 "
                                f"(batch 9 negative group)"
                            ),
                        }
                    )
            if not eligible:
                skipped.append({"batch": key, "reason": "no <=3% signal in batch"})
                continue
            ranked = sorted(eligible, key=lambda t: (-t["vol_ratio"], t["ts"]))
        elif mode == "first":
            ranked = sorted(group, key=lambda t: t["ts"])
        else:
            ranked = sorted(group, key=lambda t: (-t["vol_ratio"], t["ts"]))
        top = ranked[0]
        selected.append(top)
        for other in ranked[1:]:
            skipped.append(
                {
                    **other,
                    "reason": (
                        f"not top-ranked in {mode} batch {key} "
                        f"(vol_ratio {other['vol_ratio']} < {top['vol_ratio']})"
                    ),
                }
            )
    merged = sorted(selected + sells, key=lambda t: t["ts"])
    return merged, skipped


def load_paper_marks(con: sqlite3.Connection) -> dict[str, float]:
    """当前 paper 账本的 execution_quote 标记价（微元 -> 元）。"""
    row = con.execute("SELECT projection_bytes FROM paper_ledger_head LIMIT 1").fetchone()
    if not row:
        return {}
    try:
        projection = json.loads(row[0])
    except json.JSONDecodeError:
        return {}
    marks: dict[str, float] = {}
    for code, mark in (projection.get("marks") or {}).items():
        price = mark.get("price") if isinstance(mark, dict) else None
        if isinstance(price, (int, float)) and price > 0:
            marks[code] = price / 1_000_000.0
    return marks


def last_close(con: sqlite3.Connection, code: str, as_of: str | None) -> float | None:
    if as_of:
        row = con.execute(
            "SELECT close FROM stock_daily WHERE code=? AND date<=? AND close>0 "
            "ORDER BY date DESC LIMIT 1",
            (code, as_of),
        ).fetchone()
    else:
        row = con.execute(
            "SELECT close FROM stock_daily WHERE code=? AND close>0 "
            "ORDER BY date DESC LIMIT 1",
            (code,),
        ).fetchone()
    return float(row[0]) if row else None


def simulate(
    trades: list[dict],
    start_cash: float,
    buffer: float,
    slippage_bps: float,
    mark_lookup,
    pre_skipped: list[dict] | None = None,
) -> dict:
    cash = start_cash
    position: dict | None = None
    realized = 0.0
    fees = 0.0
    skipped: list[dict] = list(pre_skipped or [])
    fills: list[dict] = []
    equity_points: list[dict] = [{"date": None, "equity": round(cash, 2)}]

    def apply_slippage(price: float, direction: str) -> float:
        edge = price * slippage_bps / 10_000.0
        return price + edge if direction == "buy" else max(0.01, price - edge)

    for trade in trades:
        price = apply_slippage(trade["price"], trade["direction"])
        if trade["direction"] == "buy":
            if position is not None:
                skipped.append({**trade, "reason": f"holding {position['code']}"})
                continue
            quantity = int((cash - buffer) // (price * 100.0)) * 100
            while quantity > 0:
                amount = price * quantity
                commission, transfer = buy_fee(amount)
                if amount + commission + transfer <= cash:
                    break
                quantity -= 100
            if quantity <= 0:
                skipped.append({**trade, "reason": "insufficient cash for 100 shares"})
                continue
            amount = price * quantity
            commission, transfer = buy_fee(amount)
            cash -= amount + commission + transfer
            fees += commission + transfer
            position = {
                "code": trade["code"],
                "name": trade["name"],
                "quantity": quantity,
                "price": round(price, 4),
                "buy_date": trade["date"],
                "buy_fee": round(commission + transfer, 2),
                "vol_ratio": trade.get("vol_ratio", 0.0),
                "pushed_id": trade.get("pushed_id"),
            }
            fills.append({"date": trade["date"], "side": "buy", **position})
            continue

        if position is None or position["code"] != trade["code"]:
            skipped.append({**trade, "reason": "no matching position"})
            continue
        if trade["date"] <= position["buy_date"]:
            skipped.append({**trade, "reason": "T+1 same/earlier day"})
            continue
        quantity = position["quantity"]
        amount = price * quantity
        commission, stamp, transfer = sell_fee(amount)
        proceeds = amount - commission - stamp - transfer
        cash += proceeds
        fees += commission + stamp + transfer
        realized += proceeds - position["price"] * quantity - position["buy_fee"]
        fills.append(
            {
                "date": trade["date"],
                "side": "sell",
                "code": position["code"],
                "name": position["name"],
                "quantity": quantity,
                "price": round(price, 4),
                "fee": round(commission + stamp + transfer, 2),
                "realized": round(realized, 2),
            }
        )
        position = None
        equity_points.append({"date": trade["date"], "equity": round(cash, 2)})

    if position is not None:
        mark, mark_source = mark_lookup(position["code"])
        equity = cash + (mark if mark is not None else position["price"]) * position["quantity"]
        position = {
            **position,
            "mark": round(mark, 2) if mark is not None else None,
            "mark_source": mark_source,
        }
    else:
        equity = cash

    return {
        "schema": "paper-all-in-shadow/v1",
        "assumptions": {
            "start_cash": round(start_cash, 2),
            "buffer": buffer,
            "slippage_bps": slippage_bps,
            "rank": "vol_ratio_desc; tie=earliest ts",
            "batch": "pushed_stocks.consumed_at > push_time > date",
            "mark_priority": "paper_ledger_execution_quote > stock_daily_close",
            "start_mode": "clean epoch; existing 5 lots are the separate 100-share benchmark",
            "note": "前向影子；历史回放使用当前标记价，只用于验证逻辑",
        },
        "start_cash": round(start_cash, 2),
        "end_cash": round(cash, 2),
        "position": position,
        "equity": round(equity, 2),
        "return_pct": round((equity / start_cash - 1.0) * 100.0, 3),
        "realized": round(realized, 2),
        "fees": round(fees, 2),
        "fills": fills,
        "skipped": skipped,
        "equity_points": equity_points,
    }


def self_test() -> int:
    trades = [
        {"id": 1, "code": "A", "name": "A", "direction": "buy", "price": 10.0, "quantity": 100, "date": "2026-01-05"},
        {"id": 2, "code": "B", "name": "B", "direction": "buy", "price": 20.0, "quantity": 100, "date": "2026-01-05"},
        {"id": 3, "code": "A", "name": "A", "direction": "sell", "price": 11.0, "quantity": 100, "date": "2026-01-05"},
        {"id": 4, "code": "A", "name": "A", "direction": "sell", "price": 11.0, "quantity": 100, "date": "2026-01-06"},
    ]
    result = simulate(trades, 10_000.0, 200.0, 0.0, lambda code: (11.0, "test"))
    # A 全仓：10000-200=9800 -> 900 股 @10 = 9000，佣金 5，过户 0.09 -> cash 994.91
    # 同日卖出被 T+1 拒；次日卖 900@11 = 9900，佣金 5，印花 4.95，过户 0.099 -> cash 10884.861
    assert result["fills"][0]["quantity"] == 900, result["fills"]
    assert abs(result["equity"] - 10_884.86) < 0.02, result
    assert any(item["reason"].startswith("T+1") for item in result["skipped"]), result
    assert any(item["reason"].startswith("holding") for item in result["skipped"]), result
    print("self-test OK")
    return 0


def self_test_selection() -> int:
    buys = [
        {
            "id": 1,
            "code": "LOW",
            "name": "LOW",
            "direction": "buy",
            "price": 6.05,
            "quantity": 100,
            "date": "2026-11-25",
            "ts": "2026-11-25 09:31:17.612",
            "plan_id": "paper:test:pushed-stock-buy-v1:2764",
            "pushed_id": 2764,
            "vol_ratio": 5.04,
            "price_chg_pct": 0.64,
            "batch_key": "2026-11-25 09:31:17.507",
        },
        {
            "id": 2,
            "code": "HIGH",
            "name": "HIGH",
            "direction": "buy",
            "price": 15.07,
            "quantity": 100,
            "date": "2026-11-25",
            "ts": "2026-11-25 09:31:23.276",
            "plan_id": "paper:test:pushed-stock-buy-v1:2757",
            "pushed_id": 2757,
            "vol_ratio": 19.09,
            "price_chg_pct": 0.0,
            "batch_key": "2026-11-25 09:31:17.507",
        },
        {
            "id": 3,
            "code": "HOT",
            "name": "HOT",
            "direction": "buy",
            "price": 12.65,
            "quantity": 100,
            "date": "2026-11-25",
            "ts": "2026-11-25 09:31:19.302",
            "plan_id": "paper:test:pushed-stock-buy-v1:2763",
            "pushed_id": 2763,
            "vol_ratio": 5.08,
            "price_chg_pct": 4.60,
            "batch_key": "2026-11-25 09:31:17.507",
        },
    ]
    first, _ = select_buys(buys, "first")
    assert [t["code"] for t in first] == ["LOW"], first
    top, _ = select_buys(buys, "top_vol")
    assert [t["code"] for t in top] == ["HIGH"], top
    grouped, grouped_skipped = select_buys(buys, "group_vol")
    assert [t["code"] for t in grouped] == ["HIGH"], grouped
    assert any(t.get("code") == "HOT" for t in grouped_skipped), grouped_skipped
    print("selection self-test OK")
    return 0


def simulate_trail3(
    con: sqlite3.Connection,
    trades: list[dict],
    start_cash: float,
    buffer: float,
    freeze_date: str = "2026-11-26",
    cost_pct: float = 0.084,
    trail: float = 3.0,
    hold: int = 5,
) -> dict:
    """paper 成交选股 + ticket_decision.abandon + stock_daily trail3（只读）。

    样本外时钟：成交日 >= freeze_date 才进 out_of_sample；之前的只作 in_sample 演示。
    除权/停牌窗口标 complete=false，进 quarantine，不进统计。
    """
    from ticket_rr_eval import data_version, ex_rights_blocked, next_days, pre3_bucket, simulate_exit

    cash = start_cash
    position: dict | None = None
    realized = 0.0
    fees = 0.0
    fills: list[dict] = []
    skipped: list[dict] = []
    quarantine: list[dict] = []
    segments = {"in_sample": {"trades": 0, "net_pct_sum": 0.0}, "out_of_sample": {"trades": 0, "net_pct_sum": 0.0}}

    for trade in trades:
        if trade["direction"] != "buy":
            continue
        if position is not None:
            if trade["date"] <= position["exit_date"]:
                skipped.append({**trade, "reason": f"holding {position['code']} until {position['exit_date']}"})
                continue
            position = None
        decision = con.execute(
            "SELECT source, abandon, price_low, price_high, trigger_level FROM ticket_decision "
            "WHERE code=? AND as_of < ? "
            "AND datetime(created_at, '+8 hours') <= datetime(?) "
            "ORDER BY as_of DESC, datetime(created_at) DESC LIMIT 1",
            (trade["code"], trade["date"], trade["ts"]),
        ).fetchone()
        if decision is None or decision["abandon"] is None:
            skipped.append({**trade, "reason": "no ticket_decision"})
            continue
        prev_row = con.execute(
            "SELECT date FROM stock_daily WHERE code=? AND date<? ORDER BY date DESC LIMIT 1",
            (trade["code"], trade["date"]),
        ).fetchone()
        if prev_row is None:
            skipped.append({**trade, "reason": "no previous bar for pre3"})
            continue
        # pre3 只能用成交日前一交易日及更早的收盘；用成交日收盘是未来信息。
        pre3 = pre3_bucket(con, trade["code"], prev_row["date"])
        bucket = (decision["source"], pre3)
        active = {("p01_preopen", ">10%"), ("board_rotation_pm", ">10%")}
        observe = {("news_catalyst", "3~10%")}
        if bucket not in active and bucket not in observe:
            skipped.append({**trade, "reason": f"bucket {bucket} not active"})
            continue
        entry_day = con.execute(
            "SELECT date, open, high, low, close, pct_chg, is_suspended FROM stock_daily "
            "WHERE code=? AND date=?",
            (trade["code"], trade["date"]),
        ).fetchone()
        if entry_day is None:
            skipped.append({**trade, "reason": "no entry bar"})
            continue
        days = [entry_day] + list(next_days(con, trade["code"], trade["date"], hold - 1))
        if len(days) < 2:
            skipped.append({**trade, "reason": "no T+1 bar"})
            continue
        # 成熟必须走完 hold 根日线；两根 bar 只算观察中，不能 complete。
        complete = len(days) >= hold and not ex_rights_blocked(days)
        entry = trade["price"]
        stop = float(decision["abandon"])
        if entry <= stop:
            skipped.append({**trade, "reason": "entry<=stop"})
            continue
        result = simulate_exit(days, entry, stop, exit="trail", trail=trail, hold=hold)
        gross = (result.exit_price - entry) / entry * 100.0
        net = gross - cost_pct
        segment = "out_of_sample" if trade["date"] >= freeze_date else "in_sample"
        record = {
            "study": "rr_trail3_exploratory",
            "rule_version": f"rr_t1_gap_trail3_v1",
            "data_version": data_version(
                con, trade["code"], trade["date"], hold, include_as_of=True
            ),
            "cost_pct": cost_pct,
            "segment": segment,
            "date": trade["date"],
            "code": trade["code"],
            "bucket": f"{decision['source']}/{pre3}",
            "observation": bucket in observe,
            "entry": round(entry, 3),
            "stop": round(stop, 3),
            "exit_kind": result.exit_kind,
            "exit_price": round(result.exit_price, 3),
            "exit_date": result.exit_date,
            "gross_pct": round(gross, 3),
            "net_pct": round(net, 3),
            "complete": complete,
        }
        if not complete:
            quarantine.append({**record, "reason": "ex-rights/suspended bar in window"})
            continue
        if not record["observation"]:
            segments[segment]["trades"] += 1
            segments[segment]["net_pct_sum"] += net
        # 观察桶独立记账：不占仓位、不动现金，不能挤掉后面的正式桶交易。
        if record["observation"]:
            fills.append(record)
            continue
        cash += net / 100.0 * cash
        fills.append(record)
        position = {"code": trade["code"], "date": trade["date"], "exit_date": result.exit_date}
        # 单票并发上限 1：下一笔买入前先视为已平仓（trail3 已在本条内退出）。

    for segment in segments.values():
        segment["avg_net_pct"] = round(segment["net_pct_sum"] / segment["trades"], 3) if segment["trades"] else 0.0
        segment.pop("net_pct_sum", None)

    return {
        "schema": "paper-trail3-shadow/v1",
        "study": "rr_trail3_exploratory",
        "freeze_date": freeze_date,
        "trail_pct": trail,
        "segments": segments,
        "fills": fills,
        "skipped": skipped,
        "quarantine": quarantine,
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--db")
    parser.add_argument("--since", default=None)
    parser.add_argument("--start-cash", type=float, default=32_945.55)
    parser.add_argument("--buffer", type=float, default=200.0)
    parser.add_argument("--slippage-bps", type=float, default=0.0)
    parser.add_argument("--rank", choices=list(RANK_MODES), default="top_vol")
    parser.add_argument("--all-ranks", action="store_true")
    parser.add_argument("--out", default=None)
    parser.add_argument("--json", action="store_true")
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--trail3", action="store_true", help="trail3 探索性影子（含样本外时钟）")
    args = parser.parse_args()
    if args.self_test:
        return self_test() or self_test_selection()
    if not args.db:
        parser.error("--db is required unless --self-test")

    modes = list(RANK_MODES) if args.all_ranks else [args.rank]
    con = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
    con.row_factory = sqlite3.Row
    try:
        trades = load_trades(con, args.since)
        ranks = load_pushed_ranks(con, {t["pushed_id"] for t in trades})
        attach_ranks(trades, ranks)
        paper_marks = load_paper_marks(con)

        def mark_lookup(code: str):
            if code in paper_marks:
                return paper_marks[code], "paper_ledger_execution_quote"
            close = last_close(con, code, None)
            return (close, "stock_daily_close") if close is not None else (None, None)

        results = {}
        if args.trail3:
            selected, pre_skipped = select_buys(trades, "top_vol")
            results["trail3"] = simulate_trail3(
                con, selected, args.start_cash, args.buffer
            )
        for mode in modes:
            selected, pre_skipped = select_buys(trades, mode)
            results[mode] = simulate(
                selected,
                args.start_cash,
                args.buffer,
                args.slippage_bps,
                mark_lookup,
                pre_skipped,
            )
    finally:
        con.close()

    if args.trail3:
        payload = results["trail3"]
    else:
        payload = results[modes[0]] if len(modes) == 1 else {
            "schema": "paper-all-in-shadow/v1",
            "start_cash": round(args.start_cash, 2),
            "ranks": results,
        }
    if args.json:
        print(json.dumps(payload, ensure_ascii=False, indent=2))
    else:
        print(f"{'rank':<10} {'equity':>10} {'return':>9} {'fills':>5} {'skipped':>7} {'fees':>8}")
        for mode in modes:
            r = results[mode]
            print(
                f"{mode:<10} {r['equity']:>10.2f} {r['return_pct']:>+8.3f}% "
                f"{len(r['fills']):>5} {len(r['skipped']):>7} {r['fees']:>8.2f}"
            )
        if len(modes) == 1:
            r = results[modes[0]]
            if r["position"]:
                p = r["position"]
                print(
                    f"持仓 {p['code']} {p['quantity']}股 @{p['price']} "
                    f"mark={p['mark']} ({p.get('mark_source')}) vol_ratio={p.get('vol_ratio')}"
                )
            for fill in r["fills"][-10:]:
                print(
                    f"  {fill['date']} {fill['side']:<4} {fill['code']} {fill['quantity']}股 "
                    f"@{fill['price']} fee={fill.get('fee', fill.get('buy_fee'))} "
                    f"vol_ratio={fill.get('vol_ratio', '-')}"
                )
    if args.out:
        out = Path(args.out)
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
