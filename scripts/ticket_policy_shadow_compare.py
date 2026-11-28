#!/usr/bin/env python3
"""影子对照：legacy 老判据 vs 修好的新判据（入场价改用区间/触发位）。只读。

对每条 new_ctx 的 entry_triggered：
- legacy: 老判据入场价 = 触发日昨高 H（仅当现价 P >= H 才会触发）；
- new_actual: 新判据实际入场价 = 事件 summary 的现价 P；
- new_fixed: 修好的新判据 = 决策自己的区间上沿/触发位（共享 ticket_rr_eval.entry_price）。

三者用同一出场（D+1 / D+3 收盘），比较同一只票、同一天的收益。
不写库、不改生产、不碰 6.8 确认窗口。
"""
from __future__ import annotations

import argparse
import re
import sqlite3
import sys
from collections import defaultdict
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from ticket_rr_eval import entry_price  # noqa: E402

PRICE_RE = re.compile(r"现价\s*([0-9]+(?:\.[0-9]+)?)")
DB_DEFAULT = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--db", default=DB_DEFAULT)
    ap.add_argument("--split", default="2026-11-16")
    ap.add_argument("--cost", type=float, default=0.112)
    args = ap.parse_args()

    conn = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
    conn.row_factory = sqlite3.Row
    dates = [r[0] for r in conn.execute("SELECT DISTINCT date FROM stock_daily ORDER BY date")]
    idx = {d: i for i, d in enumerate(dates)}
    rows = conn.execute(
        "SELECT l.code, substr(e.event_at,1,10) AS d, e.occurrence_identity, e.summary, "
        "e.created_at "
        "FROM ticket_event e JOIN ticket_lifecycle l ON l.id=e.ticket_id "
        "WHERE e.event_kind='entry_triggered' AND e.occurrence_identity IS NOT NULL "
        "AND e.occurrence_identity <> '' ORDER BY e.created_at"
    ).fetchall()

    def bar_on(code: str, date: str):
        return conn.execute(
            "SELECT date, open, high, low, close FROM stock_daily WHERE code=? AND date=?",
            (code, date),
        ).fetchone()

    closes: dict[tuple[str, str], float | None] = {}

    def close_on(code: str, date: str) -> float | None:
        key = (code, date)
        if key not in closes:
            r = conn.execute("SELECT close FROM stock_daily WHERE code=? AND date=?", (code, date)).fetchone()
            closes[key] = r[0] if r else None
        return closes[key]

    groups: dict[str, dict] = defaultdict(lambda: {
        "n": 0, "legacy_n": 0, "fixed_n": 0,
        "legacy_sum": 0.0, "actual_sum": 0.0, "fixed_sum": 0.0,
        "legacy_ret1": 0.0, "actual_ret1": 0.0, "fixed_ret1": 0.0,
        "legacy_ret3": 0.0, "actual_ret3": 0.0, "fixed_ret3": 0.0,
        "n1": 0, "n3": 0, "legacy_n3": 0, "fixed_n3": 0, "actual_n3": 0,
        "fixed_missing": 0,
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
        day = bar_on(code, date)
        prev_day = bar_on(code, dates[i - 1])
        n1 = close_on(code, dates[i + 1])
        n3 = close_on(code, dates[i + 3]) if i + 3 < len(dates) else None
        if day is None or prev_day is None or n1 is None or p <= 0:
            skipped += 1
            continue
        h = prev_day["high"]
        # 按事件自带的 decision_id 回原提案；code+as_of 会拿到另一份提案。
        decision = None
        if occ.startswith("td-"):
            decision = conn.execute(
                "SELECT entry_mode, price_low, price_high, trigger_level, abandon, valid_until "
                "FROM ticket_decision WHERE decision_id=?",
                (occ,),
            ).fetchone()
        fixed = None
        if decision is not None:
            mode, low, high, trigger, abandon, valid_until = decision
            valid_until = (valid_until or "")[:10]
            if high is not None and trigger is not None and not (valid_until and date > valid_until):
                # 触发日只用现价 P；P 在区间内/已过触发线才算当日可成交。
                # 不能用当日 open/low 去博触发前的价格。
                if mode == "pullback":
                    fixed = p if low is not None and low <= p <= high else None
                else:
                    fixed = p if p >= trigger else None
                if fixed is not None and abandon is not None and fixed <= abandon:
                    fixed = None
        policy = "new" if created_at >= "2026-11-16 07:15:40" else "shadow_legacy"
        seg = policy
        g = groups[seg]
        g["n"] += 1
        g["actual_sum"] += p
        g["actual_ret1"] += (n1 / p - 1.0) * 100.0 - args.cost
        if n3:
            g["actual_ret3"] += (n3 / p - 1.0) * 100.0 - args.cost
        g["n1"] += 1
        if n3:
            g["n3"] += 1
            g["actual_n3"] += 1
        if p >= h and h > 0:
            g["legacy_n"] += 1
            g["legacy_sum"] += h
            g["legacy_ret1"] += (n1 / h - 1.0) * 100.0 - args.cost
            if n3:
                g["legacy_ret3"] += (n3 / h - 1.0) * 100.0 - args.cost
                g["legacy_n3"] += 1
        if fixed is not None and fixed > 0:
            g["fixed_n"] += 1
            g["fixed_sum"] += fixed
            g["fixed_ret1"] += (n1 / fixed - 1.0) * 100.0 - args.cost
            if n3:
                g["fixed_ret3"] += (n3 / fixed - 1.0) * 100.0 - args.cost
                g["fixed_n3"] += 1
        else:
            g["fixed_missing"] += 1
    conn.close()

    print(f"触发（带 decision_id）{len(rows)} 条；跳过 {skipped}；成本 {args.cost}%（净 = 毛 - 成本）")
    print(f"{'段':<5}{'n':>5}{'legacy n':>9}{'fixed n':>8}{'均价H':>8}{'均价P':>8}{'均价fix':>8}{'老D+1净':>9}{'新D+1净':>9}{'修D+1净':>9}{'老D+3净':>9}{'新D+3净':>9}{'修D+3净':>9}")
    for seg in ("shadow_legacy", "new"):
        g = groups.get(seg)
        if not g or not g["n1"]:
            continue
        ln = g["legacy_n"] or 1
        an = g["n1"] or 1
        fn = g["fixed_n"] or 1
        ln3 = g["legacy_n3"] or 1
        an3 = g["actual_n3"] or 1
        fn3 = g["fixed_n3"] or 1
        print(
            f"{seg:<5}{g['n']:>5}{g['legacy_n']:>9}{g['fixed_n']:>8}"
            f"{g['legacy_sum'] / ln:>8.2f}{g['actual_sum'] / an:>8.2f}{g['fixed_sum'] / fn:>8.2f}"
            f"{g['legacy_ret1'] / ln:>+8.2f}{g['actual_ret1'] / an:>+8.2f}{g['fixed_ret1'] / fn:>+8.2f}"
            f"{g['legacy_ret3'] / ln3:>+8.2f}{g['actual_ret3'] / an3:>+8.2f}{g['fixed_ret3'] / fn3:>+8.2f}"
        )
    print("\n说明：老=买在昨高 H；新=实际现价 P；修=决策区间/触发位；三者同一 D+1/D+3 收盘出场。")
    print("legacy n = 当天 P>=H、老判据会触发的条数；fixed n = 决策能给出有效入场价的条数。")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
