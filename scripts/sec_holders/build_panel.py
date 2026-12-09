#!/usr/bin/env python3
"""把 8 期社保组合明细装成面板 PIT（2024Q4–2026Q3）。

输出：data/sec_holders/sec_holders_panel.sqlite
每个连续报告期生成一组 holder_event（Q vs 上一期），并带送转 bonus。
"""
from __future__ import annotations

import argparse
import hashlib
import json
import sqlite3
from collections import Counter, defaultdict
from pathlib import Path

MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
DATES = ["2024-12-31", "2025-03-31", "2025-06-30", "2025-09-30",
         "2025-12-31", "2026-03-31", "2026-06-30", "2026-09-30"]

SCHEMA = """
CREATE TABLE IF NOT EXISTS stock_period(
  report_date TEXT NOT NULL, code TEXT NOT NULL, name TEXT,
  holdcha TEXT, hould_num INTEGER, total_shares REAL, hold_value REAL,
  freeshares_ratio REAL, holdcha_num REAL, holdcha_ratio REAL,
  qchange_rate REAL, type_num INTEGER, raw_sha TEXT,
  PRIMARY KEY(report_date, code)
);
CREATE TABLE IF NOT EXISTS holder_raw(
  report_date TEXT NOT NULL, code TEXT NOT NULL, name TEXT,
  holder_code TEXT NOT NULL, holder_name TEXT NOT NULL,
  shares REAL, hold_market_cap REAL, total_shares_ratio REAL,
  free_shares_ratio REAL, raw_sha TEXT, raw_path TEXT,
  PRIMARY KEY(report_date, code, holder_code)
);
CREATE TABLE IF NOT EXISTS holder_event(
  report_date TEXT NOT NULL, prev_report_date TEXT NOT NULL,
  code TEXT NOT NULL, name TEXT,
  holder_code TEXT NOT NULL, holder_name TEXT NOT NULL,
  prev_shares REAL, shares REAL, delta_shares REAL,
  prev_ratio REAL, ratio REAL, delta_ratio REAL,
  bonus REAL NOT NULL DEFAULT 0,
  classification TEXT NOT NULL,
  prev_raw_sha TEXT, raw_sha TEXT,
  PRIMARY KEY(report_date, code, holder_code)
);
CREATE TABLE IF NOT EXISTS industry_map(
  code TEXT PRIMARY KEY, industry_l1 TEXT, industry_l2 TEXT,
  industry_l3 TEXT, raw_text TEXT, source TEXT, version TEXT
);
CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT);
"""


def sha_of(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def load_list(raw: Path, date: str):
    rows = []
    for p in sorted((raw / "list" / date).glob("page-*.json")):
        d = json.loads(p.read_text())
        sha = sha_of(p)
        for r in d.get("data") or []:
            rows.append((date, str(r.get("SECURITY_CODE")), r.get("SECURITY_NAME_ABBR"),
                         r.get("HOLDCHA"), r.get("HOULD_NUM"), r.get("TOTAL_SHARES"),
                         r.get("HOLD_VALUE"), r.get("FREESHARES_RATIO"),
                         r.get("HOLDCHA_NUM"), r.get("HOLDCHA_RATIO"),
                         r.get("QCHANGE_RATE"), r.get("TYPE_NUM"), sha))
    return rows


def load_detail(raw: Path, date: str):
    rows = []
    for p in sorted((raw / "detail" / date).glob("*.json")):
        d = json.loads(p.read_text())
        if isinstance(d, list):
            continue
        sha = sha_of(p)
        for r in d.get("data") or []:
            code = str(r.get("SECURITY_CODE"))
            holder_code = str(r.get("HOLDER_CODE"))
            holder_name = (r.get("HOLDER_NAME") or "").replace("\u3000", " ").strip()
            rows.append((date, code, r.get("SECURITY_NAME_ABBR"), holder_code, holder_name,
                         r.get("TOTAL_SHARES"), r.get("HOLD_MARKET_CAP"),
                         r.get("TOTAL_SHARES_RATIO"), r.get("FREE_SHARES_RATIO"),
                         sha, str(p)))
    return rows


def load_bonus(codes: set[str], start: str, end: str):
    con = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
    q = ("select code, effective_on, coalesce(json_extract(terms_json,'$.Distribution.bonus_per_share'),0) "
         "from corporate_action where category='Distribution' and effective_on > ? and effective_on <= ?")
    out = defaultdict(list)
    for code, d, b in con.execute(q, (start, end)):
        if code in codes and b and float(b) > 0:
            out[code].append((str(d), float(b)))
    con.close()
    return out


def load_industry(raw: Path, codes: set[str]):
    out = {}
    for p in sorted((raw / "f10_basic").glob("*.json")):
        code = p.stem
        if code not in codes:
            continue
        try:
            d = json.loads(p.read_text())
        except Exception:
            continue
        rows = (d.get("result") or {}).get("data") or []
        if not rows:
            continue
        x = rows[0]
        text = x.get("EM2016") or x.get("BOARD_NAME_LEVEL") or x.get("INDUSTRYCSRC1") or ""
        parts = [p.strip() for p in text.split("-") if p.strip()]
        while len(parts) < 3:
            parts.append("")
        if parts[0]:
            out[code] = (parts[0], parts[1], parts[2], text,
                         "eastmoney.RPT_F10_BASIC_ORGINFO.EM2016", "2026-12-04")
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--raw", default="data/sec_holders/raw")
    ap.add_argument("--out", default="data/sec_holders/sec_holders_panel.sqlite")
    ap.add_argument("--dates", default=",".join(DATES))
    args = ap.parse_args()

    raw = Path(args.raw)
    dates = sorted(d.strip() for d in args.dates.split(",") if d.strip())
    out = Path(args.out)
    if out.exists():
        out.unlink()
    con = sqlite3.connect(out)
    con.executescript(SCHEMA)

    all_list = []
    all_detail = []
    for date in dates:
        lr = load_list(raw, date)
        dr = load_detail(raw, date)
        all_list += lr
        all_detail += dr
        print(f"{date}: list={len(lr)} detail={len(dr)} hould_sum={sum(int(x[4] or 0) for x in lr)}", flush=True)
    con.executemany("insert or replace into stock_period values (?,?,?,?,?,?,?,?,?,?,?,?,?)", all_list)
    con.executemany("insert or replace into holder_raw values (?,?,?,?,?,?,?,?,?,?,?)", all_detail)
    con.commit()

    by_date = defaultdict(dict)
    for (date, code, name, holder_code, holder_name, shares, mc, ratio, fr, sha, path) in all_detail:
        by_date[date][(code, holder_code)] = (shares, ratio, name, holder_name, sha)

    bonus = load_bonus({r[1] for r in all_list}, dates[0], dates[-1])
    total_events = 0
    for prev, cur in zip(dates, dates[1:]):
        q = by_date.get(cur, {})
        p = by_date.get(prev, {})
        events = []
        for key in sorted(set(q) | set(p)):
            code, holder = key
            a = q.get(key)
            b = p.get(key)
            name = (a or b)[2]
            holder_name = (a or b)[3]
            bns = sum(v for d, v in bonus.get(code, []) if prev < d <= cur)
            if a and b:
                delta = (a[0] or 0) - (b[0] or 0)
                cls = "increase" if delta > 0 else "decrease" if delta < 0 else "unchanged"
                events.append((cur, prev, code, name, holder, holder_name,
                               b[0], a[0], delta, b[1], a[1], (a[1] or 0) - (b[1] or 0),
                               bns, cls, b[4], a[4]))
            elif a:
                events.append((cur, prev, code, name, holder, holder_name,
                               None, a[0], None, None, a[1], None,
                               bns, "new_visible", None, a[4]))
            else:
                events.append((cur, prev, code, name, holder, holder_name,
                               b[0], None, None, b[1], None, None,
                               bns, "exit", b[4], None))
        con.executemany("insert or replace into holder_event values (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)", events)
        total_events += len(events)
        c = Counter(e[13] for e in events)
        print(f"{prev} -> {cur}: events={len(events)} {dict(c)}", flush=True)

    codes = {r[1] for r in all_list}
    industry = load_industry(raw, codes)
    con.executemany("insert or replace into industry_map values (?,?,?,?,?,?,?)",
                    [(c, *v) for c, v in industry.items()])
    con.execute("insert or replace into meta values ('dates', ?)", (",".join(dates),))
    con.commit()
    print(f"industry coverage {len(industry)}/{len(codes)}; total events {total_events}")
    con.close()
    print("db", out)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
