#!/usr/bin/env python3
"""同一批票、双判据对照。只读。

对每条 new_ctx 的 entry_triggered（有 decision context 的触发）：
- 新判据实际入场价 = 事件 summary 的「现价」P；
- 老判据假设入场价 = 触发日昨高 H（legacy 只在 price >= 昨高时触发）；
- 同一出场 = D+1 / D+3 收盘；
- 比较同一只票、同一天、同一出场下的入场价差与收益差。

这不是完整的老规则回放（老规则可能在别的日子触发），只回答“同一批票，
新判据买在 P、老判据买在 H，谁更便宜、谁收益更高”。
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
        "SELECT l.code, substr(e.event_at,1,10) AS d, e.occurrence_identity, e.summary, "
        "e.created_at "
        "FROM ticket_event e JOIN ticket_lifecycle l ON l.id=e.ticket_id "
        "WHERE e.event_kind='entry_triggered' AND e.occurrence_identity IS NOT NULL "
        "AND e.occurrence_identity <> '' ORDER BY e.created_at"
    ).fetchall()

    closes: dict[tuple[str, str], float | None] = {}
    highs: dict[tuple[str, str], float | None] = {}

    def close_on(code: str, date: str) -> float | None:
        key = (code, date)
        if key not in closes:
            r = conn.execute("SELECT close FROM stock_daily WHERE code=? AND date=?", (code, date)).fetchone()
            closes[key] = r[0] if r else None
        return closes[key]

    def high_on(code: str, date: str) -> float | None:
        key = (code, date)
        if key not in highs:
            r = conn.execute("SELECT high FROM stock_daily WHERE code=? AND date=?", (code, date)).fetchone()
            highs[key] = r[0] if r else None
        return highs[key]

    groups: dict[str, dict] = defaultdict(lambda: {
        "n": 0, "legacy_would": 0,
        "p_sum": 0.0, "h_sum": 0.0,
        "new1": 0.0, "old1": 0.0, "new3": 0.0, "old3": 0.0,
        "n1": 0, "n3": 0, "diff1_sum": 0.0, "diff3_sum": 0.0,
    })
    skipped = 0
    for code, date, occ, summary, created_at in rows:
        m = PRICE_RE.search(summary or "")
        if not m or date not in idx:
            skipped += 1
            continue
        p = float(m.group(1))
        i = idx[date]
        if i < 1 or i + 1 >= len(dates):
            skipped += 1
            continue
        h = high_on(code, dates[i - 1])
        n1 = close_on(code, dates[i + 1])
        n3 = close_on(code, dates[i + 3]) if i + 3 < len(dates) else None
        if not h or not n1 or p <= 0 or h <= 0:
            skipped += 1
            continue
        # 11-16 15:15:40 CST 前是 shadow：事件价 P 实际是 legacy 触发，
        # 只能算“同一事件的 P vs H 对照”，不能算 new 判据绩效。
        seg = "new" if created_at >= "2026-11-16 07:15:40" else "shadow_legacy"
        g = groups[seg]
        g["n"] += 1
        if p >= h:
            g["legacy_would"] += 1
        g["p_sum"] += p
        g["h_sum"] += h
        new1 = (n1 / p - 1.0) * 100.0 - args.cost
        old1 = (n1 / h - 1.0) * 100.0 - args.cost
        g["new1"] += new1
        g["old1"] += old1
        g["n1"] += 1
        g["diff1_sum"] += old1 - new1
        if n3:
            new3 = (n3 / p - 1.0) * 100.0 - args.cost
            old3 = (n3 / h - 1.0) * 100.0 - args.cost
            g["new3"] += new3
            g["old3"] += old3
            g["n3"] += 1
            g["diff3_sum"] += old3 - new3
    conn.close()

    print(f"触发（带 decision_id）{len(rows)} 条；跳过 {skipped}；成本 {args.cost}%（净 = 毛 - 成本）")
    print(f"{'段':<5}{'n':>5}{'P>=H':>7}{'均价P':>8}{'均价H':>8}{'新D+1净':>9}{'老D+1净':>9}{'差':>7}{'老-新D+3净':>11}")
    for seg in ("shadow_legacy", "new"):
        g = groups.get(seg)
        if not g or not g["n1"]:
            continue
        print(
            f"{seg:<5}{g['n']:>5}{g['legacy_would']:>7}{g['p_sum'] / g['n']:>8.2f}"
            f"{g['h_sum'] / g['n']:>8.2f}{g['new1'] / g['n1']:>+9.2f}{g['old1'] / g['n1']:>+9.2f}"
            f"{g['diff1_sum'] / g['n1']:>+7.2f}{(g['diff3_sum'] / g['n3']) if g['n3'] else 0.0:>+10.2f}"
        )
    print("\n说明：老 D+1 = 同一天买在昨高 H 的收益；新 D+1 = 实际买在 P 的收益；差 = 老 - 新。")
    print("P>=H 表示当天确实满足 legacy‘站上昨高’条件的比例；不满足时老判据当天不会触发。")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
