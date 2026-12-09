#!/usr/bin/env python3
"""用 20 期 top10 原始建统一事件表（社保 + 基本养老 + 养老金产品）。

相比 zlsj detail：
- top10 同时含社保和养老金，能修掉“养老金 0 行”的缺口（限 2,087 只并集内）
- 名称级账户，足够做买卖点/盈亏；缺 holder_code/流通比例
输出：top10_event（与 holder_event 同列）
"""
from __future__ import annotations

import argparse
import hashlib
import json
import sqlite3
from collections import Counter, defaultdict
from pathlib import Path

MAIN_DB = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
RAW = Path("data/sec_holders/raw")

SCHEMA = """
CREATE TABLE IF NOT EXISTS top10_event(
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
"""


def fnum(x):
    try:
        return float(x)
    except (TypeError, ValueError):
        return 0.0


def classify(name):
    if "社保" in name:
        return "社保"
    if "基本养老" in name:
        return "基本养老"
    if "养老金产品" in name:
        return "养老金产品"
    return None


def load_bonus(codes, start, end):
    con = sqlite3.connect(f"file:{MAIN_DB}?mode=ro", uri=True)
    q = ("select code, effective_on, coalesce(json_extract(terms_json,'$.Distribution.bonus_per_share'),0) "
         "from corporate_action where category='Distribution' and effective_on > ? and effective_on <= ?")
    out = defaultdict(list)
    for code, d, b in con.execute(q, (start, end)):
        if code in codes and b and float(b) > 0:
            out[code].append((str(d), float(b)))
    con.close()
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--db", default="data/sec_holders/sec_holders_panel.sqlite")
    ap.add_argument("--raw", default=str(RAW))
    args = ap.parse_args()
    raw = Path(args.raw)
    con = sqlite3.connect(args.db)
    con.executescript(SCHEMA)
    dates = con.execute("select v from meta where k='dates'").fetchone()[0].split(",")
    dates = sorted(dates)
    con.execute("delete from top10_event")
    con.commit()

    names = {}
    per_date = {}
    for date in dates:
        # stock names from list
        for p in sorted((raw / "list" / date).glob("page-*.json")):
            try:
                d = json.loads(p.read_text())
            except Exception:
                continue
            for r in d.get("data") or []:
                names[(date, str(r.get("SECURITY_CODE")))] = r.get("SECURITY_NAME_ABBR")
        holders = defaultdict(list)
        for p in sorted((raw / "top10" / date).glob("*.json")):
            try:
                d = json.loads(p.read_text())
            except Exception:
                continue
            rows = (d.get("result") or {}).get("data") or []
            sha = hashlib.sha256(p.read_bytes()).hexdigest()
            for r in rows:
                n = (r.get("HOLDER_NAME") or "").replace("\u3000", " ").strip()
                typ = classify(n)
                if not typ:
                    continue
                holders[p.stem].append((n, typ, fnum(r.get("HOLD_NUM")),
                                        int(r.get("HOLDER_RANK") or 0),
                                        str(r.get("UPDATE_DATE"))[:10], sha))
        per_date[date] = holders
        print(date, "codes", len(holders), "rows", sum(len(v) for v in holders.values()), flush=True)

    bonus = load_bonus({c for h in per_date.values() for c in h}, dates[0], dates[-1])
    total = 0
    for prev, cur in zip(dates, dates[1:]):
        q, p = per_date.get(cur, {}), per_date.get(prev, {})
        events = []
        for code in sorted(set(q) | set(p)):
            qh = {n: (t, sh, sha) for n, t, sh, rk, up, sha in q.get(code, [])}
            ph = {n: (t, sh, sha) for n, t, sh, rk, up, sha in p.get(code, [])}
            nm = names.get((cur, code)) or names.get((prev, code))
            for n in sorted(set(qh) | set(ph)):
                bns = sum(v for d, v in bonus.get(code, []) if prev < d <= cur)
                if n in qh and n in ph:
                    t, sh, sha = qh[n]
                    _, psh, psha = ph[n]
                    delta = sh - psh
                    cls = "increase" if delta > 0 else "decrease" if delta < 0 else "unchanged"
                    events.append((cur, prev, code, nm, n, n, psh, sh, delta, None, None, None,
                                   bns, cls, psha, sha))
                elif n in qh:
                    t, sh, sha = qh[n]
                    events.append((cur, prev, code, nm, n, n, None, sh, None, None, None, None,
                                   bns, "new_visible", None, sha))
                else:
                    t, psh, psha = ph[n]
                    events.append((cur, prev, code, nm, n, n, psh, None, None, None, None, None,
                                   bns, "exit", psha, None))
        con.executemany("insert or replace into top10_event values (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)", events)
        total += len(events)
        print(prev, "->", cur, "events", len(events), dict(Counter(e[13] for e in events)), flush=True)
    con.commit()
    con.close()
    print("total", total)


if __name__ == "__main__":
    main()
