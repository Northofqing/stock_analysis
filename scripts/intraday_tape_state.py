#!/usr/bin/env python3
"""盘中 tape 状态机（只读原型）。

目标：把“每次截图重新讲一遍故事”改成同一套状态变量上的状态转移。

状态：
- BELOW_VWAP：价格在分时均价下方，且离日内低点不够近
- TEST_LOW：价格贴近日内低点，但尚未有效跌破
- ABOVE_VWAP：价格站上分时均价
- BREAKDOWN：价格跌破日内低点

只在状态变化时输出事件；同一状态内的重复快照不产生新事件。
这不是交易建议，也不接生产。
"""
from __future__ import annotations

import argparse
import json
import sys
from dataclasses import dataclass, asdict
from enum import Enum
from pathlib import Path
from typing import Iterable


class State(str, Enum):
    BELOW_VWAP = "BELOW_VWAP"
    TEST_LOW = "TEST_LOW"
    ABOVE_VWAP = "ABOVE_VWAP"
    BREAKDOWN = "BREAKDOWN"


@dataclass(frozen=True)
class Tape:
    ts: str
    price: float
    vwap: float
    day_low: float
    day_high: float
    volume_ratio: float | None = None
    note: str = ""


@dataclass(frozen=True)
class Transition:
    ts: str
    previous: State | None
    current: State
    reason: str
    price: float
    vwap: float
    day_low: float


def classify(
    previous: State | None,
    tape: Tape,
    vwap_band_bps: float = 0.0,
    low_band: float = 0.0,
) -> tuple[State, str]:
    band = vwap_band_bps / 10_000.0
    # 有效跌破日内低点：不是“碰到”，而是价格低于低点并超出缓冲
    if tape.price < tape.day_low - low_band:
        return State.BREAKDOWN, "BREAK_DAY_LOW"

    # 滞回带：价格在 VWAP 附近时不来回翻状态
    lower = tape.vwap * (1.0 - band)
    upper = tape.vwap * (1.0 + band)
    if previous is not None and lower < tape.price < upper:
        if previous in (State.ABOVE_VWAP, State.BELOW_VWAP):
            return previous, "HOLD_IN_VWAP_BAND"
        if previous == State.TEST_LOW:
            if tape.price <= tape.day_low + max(0.01, low_band):
                return State.TEST_LOW, "HOLD_AT_DAY_LOW"
            return State.BELOW_VWAP, "LEAVE_DAY_LOW"

    if tape.price >= upper:
        if previous in (State.BELOW_VWAP, State.TEST_LOW, State.BREAKDOWN):
            return State.ABOVE_VWAP, "RECLAIM_VWAP"
        return State.ABOVE_VWAP, "HOLD_ABOVE_VWAP"

    # 距日内低点 1 分钱以内，视为测试低点
    if tape.price <= tape.day_low + max(0.01, low_band):
        return State.TEST_LOW, "TEST_DAY_LOW"

    return State.BELOW_VWAP, "BELOW_VWAP"


def run(
    tape: Iterable[Tape],
    vwap_band_bps: float = 0.0,
    low_band: float = 0.0,
) -> list[Transition]:
    events: list[Transition] = []
    previous: State | None = None
    for item in tape:
        current, reason = classify(previous, item, vwap_band_bps, low_band)
        if previous == State.ABOVE_VWAP and current in (
            State.BELOW_VWAP,
            State.TEST_LOW,
        ):
            reason = "FAILED_RECLAIM"
        if previous is None or current != previous:
            events.append(
                Transition(
                    ts=item.ts,
                    previous=previous,
                    current=current,
                    reason=reason,
                    price=item.price,
                    vwap=item.vwap,
                    day_low=item.day_low,
                )
            )
        previous = current
    return events


def load_tape(path: Path) -> list[Tape]:
    data = json.loads(path.read_text())
    return [Tape(**row) for row in data["tape"]]


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input", type=Path, required=True, help="tape JSON")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)

    try:
        tape = load_tape(args.input)
        events = run(tape)
    except Exception as exc:
        print(f"ERROR {exc}", file=sys.stderr)
        return 2

    if args.json:
        print(json.dumps([asdict(e) for e in events], ensure_ascii=False, indent=2))
    else:
        for e in events:
            prev = e.previous.value if e.previous else "INIT"
            print(
                f"{e.ts} {prev:10} -> {e.current.value:10} "
                f"{e.reason:18} price={e.price:.2f} vwap={e.vwap:.2f} low={e.day_low:.2f}"
            )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
