#!/usr/bin/env python3
from pathlib import Path

from intraday_tape_state import State, Tape, load_tape, run

FIXTURE = Path(__file__).resolve().parent / "fixtures" / "intraday_tape_liou_20261207.json"


def test_liou_tape_transitions():
    events = run(load_tape(FIXTURE))
    assert [e.current for e in events] == [
        State.TEST_LOW,
        State.BELOW_VWAP,
        State.ABOVE_VWAP,
        State.BELOW_VWAP,
    ]
    assert events[2].reason == "RECLAIM_VWAP"
    assert events[3].reason == "FAILED_RECLAIM"
    assert len(events) == 4


def test_no_duplicate_events_in_same_state():
    tape = [
        Tape("09:43", 4.31, 4.37, 4.30, 4.48),
        Tape("09:44", 4.30, 4.37, 4.30, 4.48),
        Tape("09:45", 4.27, 4.37, 4.28, 4.48),
    ]
    events = run(tape)
    # 09:43 TEST_LOW -> 09:44 TEST_LOW（不重复） -> 09:45 跌破 4.28
    assert [e.current for e in events] == [State.TEST_LOW, State.BREAKDOWN]
    assert events[-1].reason == "BREAK_DAY_LOW"


def test_vwap_hysteresis_reduces_flapping():
    tape = [
        Tape("09:31", 4.50, 4.45, 4.35, 4.50),
        Tape("09:32", 4.45, 4.45, 4.35, 4.50),
        Tape("09:33", 4.46, 4.45, 4.35, 4.50),
        Tape("09:34", 4.40, 4.45, 4.35, 4.50),
    ]
    # 15bp 带内不来回翻；离开下沿后才失败
    events = run(tape, vwap_band_bps=15)
    assert [e.current for e in events] == [State.ABOVE_VWAP, State.BELOW_VWAP]
    assert events[-1].reason == "FAILED_RECLAIM"


if __name__ == "__main__":
    test_liou_tape_transitions()
    test_no_duplicate_events_in_same_state()
    test_vwap_hysteresis_reduces_flapping()
    print("intraday_tape_state tests OK")
