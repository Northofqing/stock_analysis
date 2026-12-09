#!/usr/bin/env python3
"""把东财 2026Q3/Q2 社保组合明细装成 PIT 表（research-only）。

输入：data/sec_holders/raw/{list,detail}/<date>/*.json + manifest.jsonl
输出：data/sec_holders/sec_holders_pit.sqlite

证据等级：Tier B（东财二手聚合）。每行保留 raw_sha，可回溯到原始响应字节。
生产/一手复核仍走 Gate A 的巨潮 PDF 通道。
"""
from __future__ import annotations

import argparse
import json
import re
import sqlite3
from collections import Counter, defaultdict
from pathlib import Path

Q3 = "2026-09-30"
Q2 = "2026-06-30"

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
    import hashlib
    return hashlib.sha256(path.read_bytes()).hexdigest()


def load_list(out: Path, date: str):
    rows = []
    for p in sorted((out / "list" / date).glob("page-*.json")):
        d = json.loads(p.read_text())
        sha = sha_of(p)
        for r in d.get("data") or []:
            rows.append((date, str(r.get("SECURITY_CODE")), r.get("SECURITY_NAME_ABBR"),
                         r.get("HOLDCHA"), r.get("HOULD_NUM"), r.get("TOTAL_SHARES"),
                         r.get("HOLD_VALUE"), r.get("FREESHARES_RATIO"),
                         r.get("HOLDCHA_NUM"), r.get("HOLDCHA_RATIO"),
                         r.get("QCHANGE_RATE"), r.get("TYPE_NUM"), sha))
    return rows


def load_detail(out: Path, date: str):
    rows = []
    for p in sorted((out / "detail" / date).glob("*.json")):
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


def parse_profile_industry(text: str):
    line = ""
    m = re.search(r"【所属行业】\s*\n?([^\n]+?)共\(", text)
    if m:
        line = m.group(1)
    else:
        m = re.search(r"([\u4e00-\u9fa5A-Za-z0-9]+--[\u4e00-\u9fa5A-Za-z0-9-]+(?:--[\u4e00-\u9fa5A-Za-z0-9-]+)?)", text)
        if m:
            line = m.group(1)
    parts = [p.strip() for p in line.split("--") if p.strip()]
    while len(parts) < 3:
        parts.append("")
    return parts[0], parts[1], parts[2], line


def parse_industry_text(text: str):
    parts = [p.strip() for p in (text or "").split("-") if p.strip()]
    while len(parts) < 3:
        parts.append("")
    return parts[0], parts[1], parts[2]


def load_industry(db_path: str, codes: set[str], raw: Path):
    out = {}
    f10 = raw / "f10_basic"
    for p in sorted(f10.glob("*.json")):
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
        l1, l2, l3 = parse_industry_text(text)
        if l1:
            out[code] = (l1, l2, l3, text, "eastmoney.RPT_F10_BASIC_ORGINFO.EM2016", "2026-12-04")
    # 回退：主库 F10 行业分析文本（只覆盖少量票）
    import sqlite3 as s3
    con = s3.connect(f"file:{db_path}?mode=ro", uri=True)
    cur = con.execute("select code, content, fetched_at from stock_f10_profile where category='行业分析'")
    for code, content, fetched_at in cur:
        if code in codes and code not in out:
            l1, l2, l3, raw_line = parse_profile_industry(content or "")
            if l1:
                out[code] = (l1, l2, l3, raw_line, "stock_f10_profile.行业分析", fetched_at or "")
    con.close()
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--raw", default="data/sec_holders/raw")
    ap.add_argument("--out", default="data/sec_holders/sec_holders_pit.sqlite")
    ap.add_argument("--main-db", default="/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db")
    args = ap.parse_args()

    raw = Path(args.raw)
    out = Path(args.out)
    if out.exists():
        out.unlink()
    con = sqlite3.connect(out)
    con.executescript(SCHEMA)

    list_rows = load_list(raw, Q3) + load_list(raw, Q2)
    con.executemany("insert or replace into stock_period values (?,?,?,?,?,?,?,?,?,?,?,?,?)", list_rows)

    detail_rows = load_detail(raw, Q3) + load_detail(raw, Q2)
    con.executemany("insert or replace into holder_raw values (?,?,?,?,?,?,?,?,?,?,?)", detail_rows)
    con.commit()

    # 组合级事件：Q3 vs Q2，按 (code, holder_code) join。
    q3 = {(c, h): (s, r, mc, sha, n) for (d, c, n, h, hn, s, mc, r, fr, sha, p) in detail_rows if d == Q3}
    q2 = {(c, h): (s, r, mc, sha, n) for (d, c, n, h, hn, s, mc, r, fr, sha, p) in detail_rows if d == Q2}
    events = []
    for key in sorted(set(q3) | set(q2)):
        code, holder = key
        a = q3.get(key)
        b = q2.get(key)
        name = (a or b)[4]
        holder_name = next((hn for (d, c, n, h, hn, *_rest) in detail_rows if c == code and h == holder and d == Q3), None) \
            or next((hn for (d, c, n, h, hn, *_rest) in detail_rows if c == code and h == holder and d == Q2), "")
        if a and b:
            prev_shares, prev_ratio = b[0], b[1]
            shares, ratio = a[0], a[1]
            delta = (shares or 0) - (prev_shares or 0)
            cls = "increase" if delta > 0 else "decrease" if delta < 0 else "unchanged"
            events.append((Q3, Q2, code, name, holder, holder_name, prev_shares, shares, delta,
                           prev_ratio, ratio, (ratio or 0) - (prev_ratio or 0), cls, b[3], a[3]))
        elif a:
            events.append((Q3, Q2, code, name, holder, holder_name, None, a[0], None,
                           None, a[1], None, "new_visible", None, a[3]))
        else:
            events.append((Q3, Q2, code, name, holder, holder_name, b[0], None, None,
                           b[1], None, None, "exit", b[3], None))
    con.executemany("insert or replace into holder_event values (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)", events)

    codes = {str(r[1]) for r in list_rows}
    industry = load_industry(args.main_db, codes, raw)
    con.executemany("insert or replace into industry_map values (?,?,?,?,?,?,?)",
                    [(c, *v) for c, v in industry.items()])
    con.execute("insert or replace into meta values ('q3', ?)", (Q3,))
    con.execute("insert or replace into meta values ('q2', ?)", (Q2,))
    con.commit()

    # ---- summary ----
    print(f"stock_period: Q3={len(load_list(raw, Q3))} Q2={len(load_list(raw, Q2))}")
    print(f"holder_raw:  Q3={len(load_detail(raw, Q3))} Q2={len(load_detail(raw, Q2))}")
    cls = Counter(e[12] for e in events)
    print("holder_event:", dict(cls), "total", len(events))
    print("  new_visible", cls["new_visible"], f"({cls['new_visible']/max(1,len(events)):.1%})")
    print("  matched", cls["increase"] + cls["decrease"] + cls["unchanged"])
    print(f"industry coverage: {len(industry)}/{len(codes)}")
    top_ind = Counter()
    for code, (l1, l2, l3, *_rest) in industry.items():
        top_ind[l1] += 1
    print("industry l1 top:", top_ind.most_common(10))
    con.close()
    print("db:", out)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
