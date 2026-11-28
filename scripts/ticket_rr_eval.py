#!/usr/bin/env python3
"""Ticket R:R 评估引擎（只读，共享 lib）。

被 ticket_rr_matrix.py、ticket_rr_backtest.py 和 paper 影子复用，避免
“回测一套、影子一套”。所有函数只读，不写库。

退出口径（2026-11-26 修正）：
- T+1：入场日（days[0]）不可卖，从次日开始判退出；
- trail 用前一日 peak，不把当日 high 并入当日基准；
- 跳空按开盘价成交（open 已跌破 stop/trail 时）；
- 止损优先于目标/移动止盈。
"""
from __future__ import annotations

import hashlib
import sqlite3
from dataclasses import dataclass

DB_DEFAULT = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"


def connect(db: str = DB_DEFAULT, readonly: bool = True) -> sqlite3.Connection:
    conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True) if readonly else sqlite3.connect(db)
    conn.row_factory = sqlite3.Row
    return conn


def prior_days(conn: sqlite3.Connection, code: str, as_of: str, n: int):
    return conn.execute(
        "SELECT date, open, high, low, close, pct_chg, is_suspended, volume, data_source "
        "FROM stock_daily WHERE code=? AND date<? ORDER BY date DESC LIMIT ?",
        (code, as_of, n),
    ).fetchall()


def next_days(conn: sqlite3.Connection, code: str, as_of: str, n: int):
    return conn.execute(
        "SELECT date, open, high, low, close, pct_chg, is_suspended, volume, data_source "
        "FROM stock_daily WHERE code=? AND date>? ORDER BY date LIMIT ?",
        (code, as_of, n),
    ).fetchall()


def pre3_bucket(conn: sqlite3.Connection, code: str, as_of: str) -> str:
    rows = prior_days(conn, code, as_of, 3)
    if len(rows) < 3:
        return "na"
    base = rows[2]["close"]
    cur = conn.execute(
        "SELECT close FROM stock_daily WHERE code=? AND date=?", (code, as_of)
    ).fetchone()
    if base is None or cur is None or base <= 0 or cur["close"] <= 0:
        return "na"
    pct = (cur["close"] / base - 1.0) * 100.0
    if pct <= 3.0:
        return "<=3%"
    if pct <= 10.0:
        return "3~10%"
    return ">10%"


def entry_price(
    mode: str, first, price_low: float, price_high: float, trigger_level: float
) -> float | None:
    if mode == "pullback":
        # 生产要求价格进入 [low, high] 区间；全天在区间外（尤其低于下沿）
        # 不能成交。开盘在下沿之下但盘中回到下沿，按下沿；开盘在上沿之上
        # 但盘中回到上沿，按上沿；开盘在区间内按开盘价。
        if price_low is not None and first["high"] < price_low:
            return None
        if price_high is not None and first["low"] > price_high:
            return None
        if price_low is not None and first["open"] < price_low:
            return price_low
        if price_high is not None and first["open"] > price_high:
            return price_high
        return first["open"]
    if mode == "auction_reference":
        return first["open"] if first["open"] >= trigger_level else None
    return max(trigger_level, first["open"]) if first["high"] >= trigger_level else None


def ex_rights_blocked(days) -> bool:
    """窗口含除权/异常 bar 或停牌。"""
    for day in days:
        if day["is_suspended"]:
            return True
        pct = day["pct_chg"]
        if pct is not None and pct < -30.0:
            return True
    return False


def data_version(
    conn: sqlite3.Connection,
    code: str,
    as_of: str,
    hold: int = 5,
    include_as_of: bool = False,
) -> str:
    """评估窗口（前 3 根 + as_of 根 + 后 hold 根）OHLC + data_source 的内容哈希。

    只哈希该决策实际用到的窗口，避免“补第 6 根日线就换 data_version”
    进而把同一决策重复计成熟样本。`include_as_of=True` 用于 as_of 本身
    是入场日（paper 影子）的场景；`False` 用于 as_of 是提案日、入场在其
    后一天（trail3 评估）的场景。as_of 根必须纳入，否则提案日收盘变化
    会改变 pre3 而 data_version 不变。
    """
    prior = list(reversed(prior_days(conn, code, as_of, 3)))
    rows = list(prior)
    cur = conn.execute(
        "SELECT date, open, high, low, close, volume, data_source "
        "FROM stock_daily WHERE code=? AND date=?",
        (code, as_of),
    ).fetchone()
    if cur is not None:
        rows.append(cur)
    if include_as_of:
        rows.extend(next_days(conn, code, as_of, max(hold - 1, 0)))
    else:
        rows.extend(next_days(conn, code, as_of, hold))
    payload = "|".join(
        f"{r['date']},{r['open']},{r['high']},{r['low']},{r['close']},{r['volume']},{r['data_source']}"
        for r in rows
    )
    return hashlib.sha256(payload.encode()).hexdigest()[:16]


@dataclass
class ExitResult:
    exit_kind: str
    exit_price: float
    exit_date: str
    mfe_pct: float
    mae_pct: float


def simulate_exit(
    days,
    entry: float,
    stop: float,
    exit: str = "trail",
    trail: float = 3.0,
    k: float = 1.5,
    hold: int = 5,
) -> ExitResult:
    """T+1 / 前日 peak / 跳空开盘。exit: target|d3|d5|trail。"""
    target = entry + k * (entry - stop)
    peak = entry
    trough = entry
    for i, day in enumerate(days[:hold]):
        if i == 0:
            peak = max(peak, day["high"])
            trough = min(trough, day["low"])
            continue
        day_high = max(peak, day["high"])
        day_low = min(trough, day["low"])
        mfe = (day_high - entry) / entry * 100.0
        mae = (day_low - entry) / entry * 100.0
        if day["open"] <= stop:
            return ExitResult("stop", day["open"], day["date"], mfe, mae)
        if day["low"] <= stop:
            return ExitResult("stop", stop, day["date"], mfe, mae)
        if exit == "target":
            if day["open"] >= target:
                return ExitResult("target", day["open"], day["date"], mfe, mae)
            if day["high"] >= target:
                return ExitResult("target", target, day["date"], mfe, mae)
        elif exit == "trail":
            trail_level = peak * (1.0 - trail / 100.0)
            if trail_level > entry:
                if day["open"] <= trail_level:
                    return ExitResult("trail", day["open"], day["date"], mfe, mae)
                if day["low"] <= trail_level:
                    return ExitResult("trail", trail_level, day["date"], mfe, mae)
        peak = day_high
        trough = day_low
    last = days[min(hold, len(days)) - 1]
    return ExitResult(
        "time",
        last["close"],
        last["date"],
        (peak - entry) / entry * 100.0,
        (trough - entry) / entry * 100.0,
    )


def _bar(date, o, h, l, c, pct=0.0, susp=0):
    return {"date": date, "open": o, "high": h, "low": l, "close": c, "pct_chg": pct, "is_suspended": susp}


def self_test() -> int:
    # T+1：入场日跌破止损不退出，次日开盘跳空按开盘价
    days = [_bar("d0", 10, 10, 9.0, 9.5), _bar("d1", 9.4, 9.6, 9.0, 9.2)]
    r = simulate_exit(days, 10, 9.8, exit="trail", trail=3, hold=2)
    assert r.exit_kind == "stop" and r.exit_date == "d1" and abs(r.exit_price - 9.4) < 1e-9, r

    # trail 用前一日 peak：d0 high=11 -> trail=10.67；d1 开盘 10.6 低于它，按开盘价成交
    days = [_bar("d0", 10, 11, 9.9, 10.5), _bar("d1", 10.6, 12, 10.5, 11.8), _bar("d2", 10.5, 10.8, 10.2, 10.4)]
    r = simulate_exit(days, 10, 8.0, exit="trail", trail=3, hold=3)
    assert r.exit_kind == "trail" and r.exit_date == "d1" and abs(r.exit_price - 10.6) < 1e-9, r

    # 入场日 high 不参与当日 trail：d1 peak=11 -> 10.67，d1 low 10.8 不触发
    days = [_bar("d0", 10, 11, 9.9, 10.5), _bar("d1", 10.8, 11.2, 10.8, 11.0)]
    r = simulate_exit(days, 10, 8.0, exit="trail", trail=3, hold=2)
    assert r.exit_kind == "time" and r.exit_date == "d1", r

    # 回踩必须进入 [low, high]：低开到上沿之下但仍在区间内，成交价是开盘价
    assert entry_price("pullback", _bar("d0", 18.0, 18.95, 17.11, 18.0), 17.5, 20.97, 21.0) == 18.0
    # 高开后回落到上沿：成交价是上沿
    assert entry_price("pullback", _bar("d0", 21.0, 21.5, 20.5, 21.0), 17.5, 20.97, 21.0) == 20.97
    # 全天没碰到上沿：不成交
    assert entry_price("pullback", _bar("d0", 22.0, 22.2, 21.5, 22.0), 17.5, 20.97, 21.0) is None
    # 全天低于下沿：不成交（生产要求进入区间）
    assert entry_price("pullback", _bar("d0", 54.0, 54.2, 53.0, 54.1), 55.34, 56.0, 56.0) is None
    # 开盘低于下沿、盘中回到下沿：按下沿成交
    assert entry_price("pullback", _bar("d0", 54.0, 55.5, 53.0, 55.0), 55.34, 56.0, 56.0) == 55.34
    # 开盘低于下沿、全天没回到下沿：不成交
    assert entry_price("pullback", _bar("d0", 54.0, 55.0, 53.0, 54.5), 55.34, 56.0, 56.0) is None

    # 除权/停牌门
    assert ex_rights_blocked([_bar("d0", 10, 10, 9, 9, pct=-35)]) is True
    assert ex_rights_blocked([_bar("d0", 10, 10, 9, 9, susp=1)]) is True
    print("ticket_rr_eval self-test OK")
    return 0


if __name__ == "__main__":
    import sys

    sys.exit(self_test())
