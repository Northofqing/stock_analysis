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


if __name__ == "__main__":
    test_liou_tape_transitions()
    test_no_duplicate_events_in_same_state()
    print("intraday_tape_state tests OK")
