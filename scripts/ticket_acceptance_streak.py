#!/usr/bin/env python3
"""6.9 连续验收：对最近 N 个交易日逐日跑 ticket_acceptance_check（只读）。

- 交易日取自运行根主库 stock_daily 的 distinct date（不猜日历）；
- 结果写 <root>/data/ticket_acceptance_streak.json，保留每日 PASS/FAIL 与摘要；
- 退出码 0 仅当最近 N 日“本地可控项”全部 PASS；PENDING 不算 FAIL；
- 外部 provider 失败（OrderBook 的 provider/internal 等）单列 EXTERNAL，不打断连续验收。
"""
from __future__ import annotations

import argparse
import json
import sqlite3
import subprocess
import sys
from datetime import datetime
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
ACCEPTANCE = REPO / "scripts" / "ticket_acceptance_check.py"


def recent_trading_dates(db: Path, count: int) -> list[str]:
    con = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    try:
        rows = con.execute(
            "SELECT DISTINCT date FROM stock_daily ORDER BY date DESC LIMIT ?",
            (count,),
        ).fetchall()
    finally:
        con.close()
    return [row[0] for row in rows]


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", required=True, help="运行根")
    parser.add_argument("--days", type=int, default=3)
    parser.add_argument("--date", default=None, help="只跑指定日期（可重复用 --days）")
    args = parser.parse_args()

    root = Path(args.root).expanduser().resolve()
    db = root / "data" / "stock_analysis.db"
    if not db.exists():
        print(f"主库不存在: {db}", file=sys.stderr)
        return 2

    dates = [args.date] if args.date else recent_trading_dates(db, args.days)
    if not dates:
        print("stock_daily 没有可用交易日", file=sys.stderr)
        return 2

    results = []
    all_pass = True
    for date in dates:
        proc = subprocess.run(
            [sys.executable, str(ACCEPTANCE), "--root", str(root), "--date", date],
            text=True,
            capture_output=True,
        )
        output = (proc.stdout or "") + (proc.stderr or "")
        statuses = [
            line.split()[0]
            for line in output.splitlines()
            if line.startswith(("PASS", "FAIL", "PENDING"))
        ]
        fail_lines = [line for line in output.splitlines() if line.startswith("FAIL")]
        external = [
            line
            for line in fail_lines
            if any(marker in line for marker in ("OrderBook", "provider=", "GrpcBridge data gateway failed"))
        ]
        local_fail = len(fail_lines) - len(external)
        passed = proc.returncode == 0
        local_passed = local_fail == 0
        all_pass = all_pass and local_passed
        results.append(
            {
                "date": date,
                "passed": passed,
                "local_passed": local_passed,
                "external": external,
                "pass": statuses.count("PASS"),
                "fail": len(fail_lines),
                "pending": statuses.count("PENDING"),
                "tail": output.strip().splitlines()[-8:],
            }
        )
        label = "PASS" if passed else ("EXTERNAL" if local_passed else "FAIL")
        print(
            f"{date} {label} "
            f"(pass={statuses.count('PASS')} fail={len(fail_lines)} "
            f"external={len(external)} pending={statuses.count('PENDING')})"
        )

    record = {
        "checked_at": datetime.now().astimezone().isoformat(timespec="seconds"),
        "days": args.days,
        "all_pass": all_pass,
        "results": results,
    }
    out = root / "data" / "ticket_acceptance_streak.json"
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(record, ensure_ascii=False, indent=2) + "\n", encoding="utf8")
    print(f"记录: {out}")
    print("RESULT:", "PASS" if all_pass else "FAIL")
    return 0 if all_pass else 1


if __name__ == "__main__":
    raise SystemExit(main())
