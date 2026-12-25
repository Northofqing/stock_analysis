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
    con = sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)
    try:
        rows = con.execute(
            "SELECT DISTINCT date FROM stock_daily ORDER BY date DESC LIMIT ?",
            (count,),
        ).fetchall()
    finally:
        con.close()
    return [row[0] for row in rows]


def summarize(proc: subprocess.CompletedProcess) -> dict:
    """逐日检查只有在全部步骤结束后才输出 JSON。崩溃、参数错误和结果矛盾均阻断验收。"""
    try:
        rows = json.loads(proc.stdout)
    except ValueError:
        rows = []
    if not isinstance(rows, list) or not all(
        isinstance(row, dict) and row.get("status") in ("PASS", "FAIL", "PENDING")
        and isinstance(row.get("name"), str) and isinstance(row.get("detail"), str)
        for row in rows
    ):
        rows = []

    def line(row):
        return f"{row['status']:7} {row['name']}: {row['detail']}"

    failed = [row for row in rows if row["status"] == "FAIL"]
    external = [line(row) for row in failed if row.get("external") is True]
    completed = bool(rows) and proc.returncode == int(bool(failed))
    tail = [line(row) for row in rows] if rows else proc.stdout.splitlines()
    tail.extend(proc.stderr.splitlines())
    if not completed:
        tail.append(f"逐日检查未正常完成（退出码 {proc.returncode}）")
    return {
        "passed": completed and not failed,
        "local_passed": completed and len(failed) == len(external),
        "external": external,
        "pass": sum(row["status"] == "PASS" for row in rows),
        "fail": len(failed),
        "pending": sum(row["status"] == "PENDING" for row in rows),
        "tail": tail[-8:],
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", required=True, help="运行根")
    parser.add_argument("--days", type=int, default=3)
    parser.add_argument("--date", default=None, help="仅检查指定日期，忽略天数")
    args = parser.parse_args()
    if args.days < 1:
        parser.error("--days 必须大于零")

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
    requested = 1 if args.date else args.days
    all_pass = len(dates) == requested
    if not all_pass:
        print(f"交易日不足：实际 {len(dates)}，要求 {requested}", file=sys.stderr)
    for date in dates:
        proc = subprocess.run(
            [sys.executable, str(ACCEPTANCE), "--root", str(root), "--date", date, "--json"],
            text=True,
            capture_output=True,
        )
        result = summarize(proc)
        results.append({"date": date, **result})
        all_pass = all_pass and result["local_passed"]
        label = "PASS" if result["passed"] else ("EXTERNAL" if result["local_passed"] else "FAIL")
        print(
            f"{date} {label} (pass={result['pass']} fail={result['fail']} "
            f"external={len(result['external'])} pending={result['pending']})"
        )
        if not result["local_passed"] and not result["fail"]:
            print("\n".join(result["tail"]), file=sys.stderr)

    record = {
        "checked_at": datetime.now().astimezone().isoformat(timespec="seconds"),
        "days": requested,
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
