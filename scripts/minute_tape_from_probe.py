#!/usr/bin/env python3
"""把 minute_data_probe --json 的分钟点转成 tape state machine 的输入。

- 用分钟成交量的增量计算累计 VWAP（TDX 的 cumulative_amount 可为空）
- 日高/日低用已见分钟价格更新
- 只输出状态切换，不产生交易建议
"""
from __future__ import annotations

import argparse
import json
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from intraday_tape_state import Tape, run  # noqa: E402


def build_tape(rows: list[dict]) -> list[Tape]:
    tape: list[Tape] = []
    prev_qty = 0.0
    amount = 0.0
    qty = 0.0
    day_low: float | None = None
    day_high: float | None = None

    for row in rows:
        price = float(row["price"])
        cumulative_qty = float(row["cumulative_quantity"])
        d_qty = max(0.0, cumulative_qty - prev_qty)
        prev_qty = cumulative_qty

        cumulative_amount = row.get("cumulative_amount")
        if cumulative_amount is not None:
            # 上游有累计成交额时直接差分
            current_amount = float(cumulative_amount)
            d_amount = max(0.0, current_amount - amount)
            amount = current_amount
        else:
            d_amount = price * d_qty
            amount += d_amount
        qty += d_qty

        day_low = price if day_low is None else min(day_low, price)
        day_high = price if day_high is None else max(day_high, price)
        vwap = amount / qty if qty > 0 else price
        minute_at = str(row["minute_at"])
        try:
            local = datetime.fromisoformat(minute_at.replace("Z", "+00:00")).astimezone(
                timezone(timedelta(hours=8))
            )
            hhmm = local.strftime("%H:%M")
        except ValueError:
            hhmm = minute_at[11:16]
        tape.append(
            Tape(
                ts=hhmm,
                price=price,
                vwap=vwap,
                day_low=day_low,
                day_high=day_high,
                note=minute_at,
            )
        )
    return tape


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input", type=Path, required=True)
    parser.add_argument("--json", action="store_true")
    parser.add_argument("--vwap-band-bps", type=float, default=0.0)
    parser.add_argument("--low-band", type=float, default=0.0)
    parser.add_argument("--sample-every", type=int, default=1)
    args = parser.parse_args(argv)
    try:
        raw = args.input.read_text()
        start = raw.find('[{')
        if start < 0:
            raise ValueError("no JSON array found in probe output")
        rows = json.loads(raw[start:])
        tape = build_tape(rows)
        if args.sample_every > 1:
            tape = tape[:: args.sample_every]
        events = run(tape, vwap_band_bps=args.vwap_band_bps, low_band=args.low_band)
    except Exception as exc:
        print(f"ERROR {exc}", file=sys.stderr)
        return 2

    if args.json:
        print(json.dumps(
            [
                {
                    "ts": e.ts,
                    "previous": e.previous.value if e.previous else None,
                    "current": e.current.value,
                    "reason": e.reason,
                    "price": e.price,
                    "vwap": e.vwap,
                    "day_low": e.day_low,
                }
                for e in events
            ],
            ensure_ascii=False,
            indent=2,
        ))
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
