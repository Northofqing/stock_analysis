#!/usr/bin/env python3
"""ticket_outcome_eval 每日填充（22:00 后跑；入库门 + 静默成功）。

口径：只读主库 stock_daily / ticket_decision，写独立 research.sqlite3 的
ticket_outcome_eval；study_id=rr_trail3_exploratory，不写 6.8_confirmatory。
入库门：stock_daily 最新日期必须已到最近交易日，否则跳过（不报错、不写半截）。
成功不输出（Hermes cron no_agent 静默）；失败输出原因并 exit 1。
"""
from __future__ import annotations

import argparse
import datetime as dt
import sqlite3
import subprocess
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
SCRIPTS = REPO / "scripts"
DEFAULT_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
DEFAULT_RESEARCH = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/research.sqlite3"
DEFAULT_LOG = "/Users/zhangzhen/.local/share/stock-analysis-runtime/logs/ticket_outcome_eval.log"
FILL = SCRIPTS / "ticket_outcome_eval_fill.py"


def latest_expected_trade_date(today: dt.date) -> dt.date:
    # 只处理周末；节假日由 stock_daily 是否已有当日 bar 决定（没有就跳过）。
    if today.weekday() >= 5:
        return today - dt.timedelta(days=today.weekday() - 4)
    return today


def append_log(path: Path, line: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8") as handle:
        handle.write(line.rstrip() + "\n")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--db", default=DEFAULT_DB)
    parser.add_argument("--research-db", default=DEFAULT_RESEARCH)
    parser.add_argument("--log", default=DEFAULT_LOG)
    parser.add_argument("--cost", type=float, default=0.084)
    parser.add_argument("--hold", type=int, default=5)
    args = parser.parse_args()

    now = dt.datetime.now().astimezone().replace(microsecond=0)
    today = now.date()
    expected = latest_expected_trade_date(today)

    src = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
    try:
        row = src.execute("SELECT MAX(date) FROM stock_daily").fetchone()
    finally:
        src.close()
    max_date = row[0] if row else None
    if not max_date or max_date < expected.isoformat():
        append_log(
            Path(args.log),
            f"{now.isoformat()} skip stock_daily_max={max_date} expected={expected.isoformat()}",
        )
        return 0

    result = subprocess.run(
        [
            sys.executable,
            str(FILL),
            "--db",
            args.db,
            "--research-db",
            args.research_db,
            "--cost",
            str(args.cost),
            "--hold",
            str(args.hold),
        ],
        cwd=SCRIPTS,
        text=True,
        capture_output=True,
    )
    if result.returncode != 0:
        append_log(
            Path(args.log),
            f"{now.isoformat()} FAIL rc={result.returncode} stdout={result.stdout.strip()} stderr={result.stderr.strip()}",
        )
        print(f"ticket_outcome_eval FAIL rc={result.returncode}")
        print(result.stdout.strip())
        print(result.stderr.strip())
        return 1

    research = sqlite3.connect(f"file:{args.research_db}?mode=ro", uri=True)
    try:
        rows = research.execute(
            "SELECT COUNT(*), SUM(complete) FROM ticket_outcome_eval "
            "WHERE study_id = 'rr_trail3_exploratory'"
        ).fetchone()
    finally:
        research.close()
    append_log(
        Path(args.log),
        f"{now.isoformat()} ok stock_daily_max={max_date} {result.stdout.strip()} research_rows={rows[0]} complete={rows[1]}",
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
