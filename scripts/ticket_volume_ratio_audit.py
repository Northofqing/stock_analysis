#!/usr/bin/env python3
"""量比触发后收益台账（只读）。

回答的问题：提案触发后，按量比分组的后续收益是否有差异，够不够支撑把量比
写进触发门（7.8 第二批 4：先 B 后 A）。

数据口径（必须一起看，否则会误读）：
- 触发事件：`ticket_event.event_kind='entry_triggered'`，`event_at` 为触发日。
- 入场价：触发日收盘（不是真实成交价，也不是提案触发价）。触发事件不落成交价，
  用收盘价是为了避免猜测盘中价位；它衡量的是“触发后持有”的收益。
- `vr_same`：触发日收盘后的 `stock_daily.volume_ratio`（全日量比）。**含未来信息**，
  只能描述“当天放量的票后来怎样”，不能当作盘中触发的门。
- `vr_prev`：触发前一交易日收盘的 `stock_daily.volume_ratio`。开盘即可知，
  可以作为因果分组的候选门。
- 收益：触发日收盘 → T+1/T+2/T+5 收盘；`max5` 为触发后 5 个交易日最高价 / 入场 - 1。
  缺失的后续日线不计入该 horizon 的均值，不补 0。

用法：
    python3 scripts/ticket_volume_ratio_audit.py --db <stock_analysis.db> [--since 2026-10-28]
        [--threshold 1.2] [--json]
"""

from __future__ import annotations

import argparse
import json
import statistics
import sqlite3
import sys
from collections import defaultdict
from dataclasses import dataclass, field
from pathlib import Path

DEFAULT_HORIZONS = (1, 2, 5)


@dataclass
class Trigger:
    ticket_id: int
    code: str
    date: str


@dataclass
class Sample:
    trigger: Trigger
    entry: float
    vr_same: float | None
    vr_prev: float | None
    returns: dict[int, float] = field(default_factory=dict)
    max5: float | None = None


def load_triggers(conn: sqlite3.Connection, since: str) -> list[Trigger]:
    rows = conn.execute(
        """
        SELECT e.ticket_id, t.code, substr(e.event_at, 1, 10)
        FROM ticket_event e
        JOIN ticket_lifecycle t ON t.id = e.ticket_id
        WHERE e.event_kind = 'entry_triggered' AND e.event_at >= ?
        ORDER BY e.event_at, e.ticket_id
        """,
        (since,),
    ).fetchall()
    seen: set[tuple[int, str]] = set()
    out: list[Trigger] = []
    for ticket_id, code, date in rows:
        key = (ticket_id, date)
        if key in seen:
            continue
        seen.add(key)
        out.append(Trigger(ticket_id=ticket_id, code=str(code).strip(), date=date))
    return out


def load_bars(conn: sqlite3.Connection, codes: set[str], since: str) -> dict[str, list[tuple[str, float, float, float | None]]]:
    """code -> [(date, close, high, volume_ratio)] 升序。"""
    bars: dict[str, list[tuple[str, float, float, float | None]]] = defaultdict(list)
    if not codes:
        return bars
    placeholders = ",".join("?" for _ in codes)
    rows = conn.execute(
        f"""
        SELECT code, date, close, high, volume_ratio
        FROM stock_daily
        WHERE code IN ({placeholders}) AND date >= ? AND close IS NOT NULL AND close > 0
        ORDER BY code, date
        """,
        (*sorted(codes), since),
    ).fetchall()
    for code, date, close, high, vr in rows:
        bars[str(code)].append((date, float(close), float(high), None if vr is None else float(vr)))
    return bars


def build_samples(
    conn: sqlite3.Connection, since: str, horizons: tuple[int, ...]
) -> tuple[list[Sample], list[str]]:
    triggers = load_triggers(conn, since)
    codes = {t.code for t in triggers}
    # 多取 10 个自然日，覆盖 T+5 的交易日窗口。
    bars = load_bars(conn, codes, _shift_date(since, -15))
    by_code_date = {
        code: {date: (idx, close, high, vr) for idx, (date, close, high, vr) in enumerate(rows)}
        for code, rows in bars.items()
    }

    samples: list[Sample] = []
    skipped: list[str] = []
    for trigger in triggers:
        rows = bars.get(trigger.code)
        idx = by_code_date.get(trigger.code, {}).get(trigger.date, (None,))[0]
        if rows is None or idx is None:
            skipped.append(f"{trigger.code} {trigger.date} 无当日日线")
            continue
        entry = rows[idx][1]
        vr_same = rows[idx][3]
        vr_prev = rows[idx - 1][3] if idx > 0 else None
        sample = Sample(trigger=trigger, entry=entry, vr_same=vr_same, vr_prev=vr_prev)
        for horizon in horizons:
            target = idx + horizon
            if target < len(rows):
                sample.returns[horizon] = rows[target][1] / entry - 1.0
        window = rows[idx + 1 : idx + 6]
        if window:
            sample.max5 = max(row[2] for row in window) / entry - 1.0
        samples.append(sample)
    return samples, skipped


def _shift_date(date: str, days: int) -> str:
    import datetime as dt

    parsed = dt.date.fromisoformat(date)
    return (parsed + dt.timedelta(days=days)).isoformat()


def summarize(samples: list[Sample], horizons: tuple[int, ...], threshold: float) -> dict:
    def metrics(group: list[Sample]) -> dict:
        out: dict = {"n": len(group)}
        for horizon in horizons:
            values = [s.returns[horizon] for s in group if horizon in s.returns]
            out[f"t{horizon}_n"] = len(values)
            out[f"t{horizon}_avg"] = statistics.fmean(values) if values else None
            out[f"t{horizon}_median"] = statistics.median(values) if values else None
            out[f"t{horizon}_win"] = (
                sum(1 for value in values if value > 0) / len(values) if values else None
            )
        max5 = [s.max5 for s in group if s.max5 is not None]
        out["max5_n"] = len(max5)
        out["max5_avg"] = statistics.fmean(max5) if max5 else None
        out["max5_win"] = sum(1 for value in max5 if value > 0) / len(max5) if max5 else None
        return out

    def split(field_name: str, threshold: float) -> dict:
        high = [s for s in samples if getattr(s, field_name) is not None and getattr(s, field_name) > threshold]
        low = [s for s in samples if getattr(s, field_name) is not None and getattr(s, field_name) <= threshold]
        missing = sum(1 for s in samples if getattr(s, field_name) is None)
        return {
            "field": field_name,
            "threshold": threshold,
            "high": metrics(high),
            "low": metrics(low),
            "missing": missing,
        }

    return {
        "samples": len(samples),
        "unique_tickets": len({s.trigger.ticket_id for s in samples}),
        "first_date": min((s.trigger.date for s in samples), default=None),
        "last_date": max((s.trigger.date for s in samples), default=None),
        "splits": [split("vr_prev", threshold), split("vr_same", threshold)],
    }


def fmt_pct(value: float | None) -> str:
    return "N/A" if value is None else f"{value * 100:+.2f}%"


def print_report(summary: dict) -> None:
    print(
        f"样本: {summary['samples']} 次触发 / {summary['unique_tickets']} 只票"
        f"（{summary['first_date']} ~ {summary['last_date']}），入场=触发日收盘；"
        "口径=零成本毛值（未扣佣金/印花税/滑点，不可直接当实盘收益）"
    )
    for split in summary["splits"]:
        label = "前一日量比" if split["field"] == "vr_prev" else "触发日全日量比（含未来信息，仅描述）"
        print(f"\n{label} 阈值 {split['threshold']}:")
        for name, key in (("高于阈值", "high"), ("不高于阈值", "low")):
            group = split[key]
            if group["n"] == 0:
                continue
            print(
                f"  {name}: n={group['n']}"
                f" | T+1 {fmt_pct(group['t1_avg'])} 胜率 {_pct(group['t1_win'])}"
                f" | T+5 {fmt_pct(group['t5_avg'])} 胜率 {_pct(group['t5_win'])}"
                f" | 5日最高 {fmt_pct(group['max5_avg'])}"
            )
        if split["missing"]:
            print(f"  缺失量比: {split['missing']}")
    print(
        "\n边界: 入场价是触发日收盘，不是真实成交；vr_same 是全日量比，"
        "触发时不可知；vr_prev 才是开盘可知的因果分组。"
    )


def _pct(value: float | None) -> str:
    return "N/A" if value is None else f"{value * 100:.1f}%"


def main() -> int:
    parser = argparse.ArgumentParser(description="量比触发后收益台账（只读）")
    parser.add_argument("--db", required=True, help="stock_analysis.db 路径")
    parser.add_argument("--since", default="2026-10-28", help="触发日下限 YYYY-MM-DD")
    parser.add_argument("--threshold", type=float, default=1.2, help="量比分界，默认 1.2")
    parser.add_argument("--horizons", default="1,2,5", help="收益窗口，逗号分隔")
    parser.add_argument("--json", action="store_true", help="输出 JSON")
    args = parser.parse_args()

    db_path = Path(args.db)
    if not db_path.is_file():
        print(f"数据库不存在: {db_path}", file=sys.stderr)
        return 2
    horizons = tuple(int(item) for item in args.horizons.split(",") if item.strip())
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        samples, skipped = build_samples(conn, args.since, horizons)
    finally:
        conn.close()

    if not samples:
        print("没有可统计的触发样本", file=sys.stderr)
        return 1

    summary = summarize(samples, horizons, args.threshold)
    if args.json:
        print(json.dumps({"summary": summary, "skipped": skipped}, ensure_ascii=False, indent=2))
    else:
        print_report(summary)
        if skipped:
            print(f"\n跳过: {len(skipped)} 条（当日日线缺失），前 5 条: {skipped[:5]}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
