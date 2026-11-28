#!/usr/bin/env python3
"""按触发分支（legacy / new_ctx）对比 pre/post 11-16 的 pre3 收益。只读。

分支标记：ticket_event.occurrence_identity 为空 = legacy，非空 = new_ctx（decision_id）。
三组对比：
1. pre-new_ctx vs post-new_ctx（同一判据，不同时间）
2. pre-legacy vs post-new_ctx（老判据 vs 新判据）
3. post-new_ctx 按 source 再分
"""
from __future__ import annotations

import argparse
import re
import sqlite3
from collections import defaultdict

PRICE_RE = re.compile(r"现价\s*([0-9]+(?:\.[0-9]+)?)")
DB_DEFAULT = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--db", default=DB_DEFAULT)
    ap.add_argument("--split", default="2026-11-16")
    ap.add_argument("--cost", type=float, default=0.112)
    args = ap.parse_args()

    conn = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
    dates = [r[0] for r in conn.execute("SELECT DISTINCT date FROM stock_daily ORDER BY date")]
    idx = {d: i for i, d in enumerate(dates)}
    rows = conn.execute(
        "SELECT l.code, l.source, substr(e.event_at,1,10) AS d, e.occurrence_identity, "
        "e.summary, e.created_at "
        "FROM ticket_event e JOIN ticket_lifecycle l ON l.id=e.ticket_id "
        "WHERE e.event_kind='entry_triggered' ORDER BY e.created_at"
    ).fetchall()

    closes: dict[tuple[str, str], float | None] = {}

    def close_on(code: str, date: str) -> float | None:
        key = (code, date)
        if key not in closes:
            r = conn.execute("SELECT close FROM stock_daily WHERE code=? AND date=?", (code, date)).fetchone()
            closes[key] = r[0] if r else None
        return closes[key]

    groups: dict[tuple, list] = defaultdict(list)
    skipped = 0
    for code, source, date, occ, summary, created_at in rows:
        m = PRICE_RE.search(summary or "")
        if not m or date not in idx:
            skipped += 1
            continue
        price = float(m.group(1))
        i = idx[date]
        if i < 4 or i + 1 >= len(dates):
            skipped += 1
            continue
        base, prev = close_on(code, dates[i - 4]), close_on(code, dates[i - 1])
        if not base or not prev:
            skipped += 1
            continue
        pre3 = (prev / base - 1.0) * 100.0
        group = ">10%" if pre3 > 10 else "3~10%" if pre3 >= 3 else "<=3%"
        n1 = close_on(code, dates[i + 1])
        n3 = close_on(code, dates[i + 3]) if i + 3 < len(dates) else None
        f1 = (n1 / price - 1.0) * 100.0 if n1 else None
        f3 = (n3 / price - 1.0) * 100.0 if n3 else None
        # 11-16 15:15:40 CST = 07:15:40 UTC 前是 shadow：实际按 legacy 触发，
        # decision_id 只是影子上下文；不能按 occurrence_identity 非空判成新判据。
        policy = "new" if created_at >= "2026-11-16 07:15:40" else "shadow_legacy"
        groups[(policy, group)].append((f1, f3, source))
    conn.close()

    print(f"触发 {len(rows)} 条；跳过 {skipped}；成本 {args.cost}%")
    print(f"{'策略':<14}{'pre3':<7}{'n':>5}{'D+1毛':>9}{'D+1净':>9}{'D+3毛':>9}")
    for policy in ("shadow_legacy", "new"):
        for group in ("<=3%", "3~10%", ">10%"):
            vals = groups.get((policy, group), [])
            f1 = [v[0] for v in vals if v[0] is not None]
            f3 = [v[1] for v in vals if v[1] is not None]
            if not f1:
                continue
            m1 = sum(f1) / len(f1)
            m3 = sum(f3) / len(f3) if f3 else 0.0
            print(f"{policy:<14}{group:<7}{len(f1):>5}{m1:>+9.2f}{m1 - args.cost:>+9.2f}{m3:>+9.2f}")

    print("\nnew 策略按 source：")
    by_src: dict[tuple[str, str], list] = defaultdict(list)
    for (policy, group), vals in groups.items():
        if policy == "new":
            for v in vals:
                if v[0] is not None:
                    by_src[(v[2], group)].append(v[0])
    print(f"{'source':<20}{'pre3':<7}{'n':>5}{'D+1毛':>9}{'D+1净':>9}")
    for (source, group), vals in sorted(by_src.items(), key=lambda kv: -len(kv[1])):
        if len(vals) < 5:
            continue
        m = sum(vals) / len(vals)
        print(f"{source:<20}{group:<7}{len(vals):>5}{m:>+9.2f}{m - args.cost:>+9.2f}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
