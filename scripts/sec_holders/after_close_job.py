#!/usr/bin/env python3
"""盘后 InstitutionalHoldings job：gRPC 拉取 -> PIT -> 幂等 -> 飞书。

默认走 127.0.0.1:50052 的 mTLS ExternalV1；--fixture-dir 可离线回放。

用法：
  python3 scripts/sec_holders/after_close_job.py --date 2026-09-30
  python3 scripts/sec_holders/after_close_job.py --date 2026-09-30 --send
  python3 scripts/sec_holders/after_close_job.py --date 2026-09-30 --fixture-dir data/sec_holders/fixtures
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import sqlite3
import subprocess
import sys
from datetime import date as Date
from datetime import datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PANEL = ROOT / "data/sec_holders/sec_holders_panel.sqlite"
STATE = ROOT / "data/sec_holders/push_state.json"
ENV = Path.home() / ".local/share/stock-analysis-runtime/.env"


def load_env():
    if not ENV.exists():
        return
    for line in ENV.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        os.environ.setdefault(k.strip(), v.strip().strip("'").strip('"'))


def prev_quarter(d):
    y, m, _ = (int(x) for x in d.split("-"))
    q = (m - 1) // 3 + 1
    if q == 1:
        return f"{y-1}-12-31"
    if q == 2:
        return f"{y}-03-31"
    if q == 3:
        return f"{y}-06-30"
    return f"{y}-09-30"


def auto_report_date(today):
    """披露截止后再跑：5 月/9 月/11 月前 10 天，分别对应 Q1/Q2/Q3。"""
    if today.month == 5 and today.day <= 10:
        return f"{today.year}-03-31"
    if today.month == 9 and today.day <= 10:
        return f"{today.year}-06-30"
    if today.month == 11 and today.day <= 10:
        return f"{today.year}-09-30"
    return None


def is_trading_day(d):
    main = sqlite3.connect(
        "file:/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db?mode=ro", uri=True)
    row = main.execute("select 1 from stock_daily where date=? limit 1", (d,)).fetchone()
    main.close()
    return bool(row)


def run(cmd, timeout=180):
    p = subprocess.run(cmd, cwd=ROOT, text=True, capture_output=True, timeout=timeout)
    if p.returncode != 0:
        raise RuntimeError(f"cmd failed {cmd[:3]}: {p.stderr[-800:]}")
    return p.stdout


def fetch(date, args):
    if args.fixture_dir:
        path = Path(args.fixture_dir) / f"{date}.json"
        if not path.exists():
            raise SystemExit(f"missing fixture {path}")
        out = run([sys.executable, "scripts/sec_holders/grpc_institutional.py",
                   "--report-date", date, "--fixture", str(path)], timeout=180)
    else:
        cmd = [sys.executable, "scripts/sec_holders/grpc_institutional.py",
               "--report-date", date, "--endpoint", args.endpoint, "--limit", str(args.limit)]
        if args.authority:
            cmd += ["--authority", args.authority]
        out = run(cmd, timeout=300)
    print(out[-500:])
    return out


def revision(date):
    con = sqlite3.connect(PANEL)
    rows = con.execute(
        "select code,rank,holder_name,holder_type,holder_type_rule_version,shares,"
        "free_float_ratio,notice_date,revision,name,provider "
        "from institutional_holdings where report_date=? "
        "order by code,rank,holder_name", (date,)).fetchall()
    con.close()
    payload = json.dumps(rows, ensure_ascii=False, separators=(",", ":"))
    h = hashlib.sha256(payload.encode("utf-8")).hexdigest()[:16]
    return f"{date}:{len(rows)}:{h}"


def ensure_panel(date):
    """为新报告期补 meta 和 stock_period（只补空日期，不覆盖已有研究数据）。"""
    con = sqlite3.connect(PANEL)
    meta = con.execute("select v from meta where k='dates'").fetchone()[0].split(",")
    dates = sorted(set(meta + [date]))
    con.execute("insert or replace into meta(k,v) values ('dates',?)", (",".join(dates),))
    has = con.execute("select 1 from stock_period where report_date=? limit 1", (date,)).fetchone()
    if not has:
        main = sqlite3.connect("file:/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db?mode=ro", uri=True)
        rows = list(con.execute(
            "select code,max(name),sum(shares),count(distinct holder_name) "
            "from institutional_holdings "
            "where report_date=? and holder_type='social' group by code", (date,)))
        for code, name, shares, holders in rows:
            close = main.execute(
                "select close from stock_daily where code=? and date<=? and close is not null "
                "order by date desc limit 1", (code, date)).fetchone()
            value = (close[0] if close else 0) * (shares or 0)
            con.execute(
                "insert or replace into stock_period(report_date,code,name,hould_num,total_shares,hold_value) "
                "values (?,?,?,?,?,?)", (date, code, name, holders, shares, value))
        main.close()
    con.commit()
    con.close()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--date", default="2026-09-30")
    ap.add_argument("--fixture-dir", default=None)
    ap.add_argument("--endpoint", default="127.0.0.1:50052")
    ap.add_argument("--authority", default="magic-market.local")
    ap.add_argument("--limit", type=int, default=500)
    ap.add_argument("--send", action="store_true")
    ap.add_argument("--force", action="store_true")
    ap.add_argument("--init", action="store_true", help="write state without sending")
    args = ap.parse_args()
    load_env()
    if args.date == "auto":
        today = Date.today()
        target = auto_report_date(today)
        if not target:
            print("[no-op] outside post-deadline window")
            return 0
        if not is_trading_day(today.isoformat()):
            print(f"[no-op] not a trading day: {today}")
            return 0
        args.date = target

    con = sqlite3.connect(PANEL)
    dates = sorted(con.execute("select v from meta where k='dates'").fetchone()[0].split(","))
    con.close()
    prev = prev_quarter(args.date)

    # ensure previous period exists for diff
    con = sqlite3.connect(PANEL)
    has_prev = con.execute("select 1 from institutional_holdings where report_date=? limit 1", (prev,)).fetchone()
    con.close()
    if not has_prev:
        print(f"[fetch prev] {prev}")
        fetch(prev, args)
    print(f"[fetch cur] {args.date}")
    fetch(args.date, args)
    con = sqlite3.connect(PANEL)
    prev_rows = con.execute(
        "select count(*) from institutional_holdings where report_date=?", (prev,)).fetchone()[0]
    con.close()
    if prev_rows == 0:
        raise SystemExit(f"previous period has no rows: {prev}")
    ensure_panel(prev)
    ensure_panel(args.date)
    con = sqlite3.connect(PANEL)
    dates = sorted(set(dates + [prev, args.date]))
    con.execute("insert or replace into meta(k,v) values ('dates',?)", (",".join(dates),))
    con.commit()
    con.close()

    rev = revision(args.date)
    state = {}
    if STATE.exists():
        state = json.loads(STATE.read_text(encoding="utf-8"))
    if not args.force and state.get("revision") == rev:
        print(f"[no-op] revision unchanged {rev}")
        return 0
    if args.init:
        STATE.write_text(json.dumps({"revision": rev, "at": datetime.now().isoformat(timespec="seconds")},
                                    ensure_ascii=False, indent=1), encoding="utf-8")
        print(f"[init] {rev}")
        return 0

    cmd = [sys.executable, "scripts/sec_holders/push_report.py", "--date", args.date,
           "--source", "institutional"]
    if not args.send:
        print(f"[dry-run] revision not recorded: {rev}")
        return 0
    cmd.append("--send")
    out = run(cmd, timeout=180)
    print(out[-1200:])
    if "[send] exit=0" not in out:
        raise SystemExit("send did not confirm exit=0")
    STATE.write_text(json.dumps({"revision": rev, "at": datetime.now().isoformat(timespec="seconds")},
                                ensure_ascii=False, indent=1), encoding="utf-8")
    print(f"[state] {rev}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
