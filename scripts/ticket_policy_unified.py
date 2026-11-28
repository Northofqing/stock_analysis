#!/usr/bin/env python3
"""统一触发与入场的影子回放。只读。

问题：新判据“现价触发、区间买入”两套脱节——触发日价格已在区间之上，
区间买点永远等不到（pre 115 条 0 成交）。

本脚本把触发和入场统一成一套，对每条 new_ctx 事件回放三种口径：
- legacy: 触发日买在昨高 H（仅当现价 P >= H）；
- new_actual: 触发日买在现价 P；
- unified: 从触发日起最多看 5 个交易日，按决策自己的方式成交——
    pullback: 某日最低 <= price_high，买 price_high；
    auction_reference: 某日开盘 >= trigger_level，买开盘；
    breakout: 某日最高 >= trigger_level，买 max(trigger, 开盘)；
  5 日内都没触发则“不成交”，不计入收益。

三者同一出场（成交后 D+1 / D+3 收盘）。不写库、不改生产、不碰 6.8。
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
WINDOW = 5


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

    bars: dict[tuple[str, str], sqlite3.Row | None] = {}

    def bar_on(code: str, date: str):
        key = (code, date)
        if key not in bars:
            bars[key] = conn.execute(
                "SELECT date, open, high, low, close FROM stock_daily WHERE code=? AND date=?",
                (code, date),
            ).fetchone()
        return bars[key]

    def ret_from(code: str, entry: float, entry_date: str, offset: int) -> float | None:
        i = idx[entry_date]
        if i + offset >= len(dates):
            return None
        bar = bar_on(code, dates[i + offset])
        if bar is None or entry <= 0:
            return None
        return (bar["close"] / entry - 1.0) * 100.0 - args.cost

    def same_day_entry(mode: str, p: float, low: float, high: float, trigger: float):
        """触发时刻已知现价 P；只用 P，不拿当日开盘/最低做前视。"""
        if mode == "pullback":
            return p if low <= p <= high else None
        return p if p >= trigger else None

    stats = defaultdict(lambda: {
        "events": 0, "legacy": 0, "actual": 0, "unified": 0, "no_fill": 0,
        "legacy_r1": 0.0, "actual_r1": 0.0, "unified_r1": 0.0,
        "legacy_r3": 0.0, "actual_r3": 0.0, "unified_r3": 0.0,
        "legacy_n3": 0, "actual_n3": 0, "unified_n3": 0,
        "legacy_entry": 0.0, "actual_entry": 0.0, "unified_entry": 0.0,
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
        prev = bar_on(code, dates[i - 1])
        if day is None or prev is None or p <= 0:
            skipped += 1
            continue
        # 事件带的是 decision_id（td-<hash>）；必须按 decision_id 回原提案，
        # 不能用 code+as_of 猜最新一条（会拿错提案）。
        decision = None
        if occ.startswith("td-"):
            decision = conn.execute(
                "SELECT entry_mode, price_low, price_high, trigger_level, abandon, valid_until "
                "FROM ticket_decision WHERE decision_id=?",
                (occ,),
            ).fetchone()
        # 11-16 15:15:40 CST = 07:15:40 UTC 切到 new；之前是 shadow（legacy 实际触发），
        # 不能把带 decision_id 的事件都算成 new 判据。
        policy = "new" if created_at >= "2026-11-16 07:15:40" else "shadow_legacy"
        seg = policy
        g = stats[seg]
        g["events"] += 1

        h = prev["high"]
        if p >= h and h > 0:
            g["legacy"] += 1
            g["legacy_entry"] += h
            r1 = ret_from(code, h, date, 1)
            if r1 is not None:
                g["legacy_r1"] += r1
                r3 = ret_from(code, h, date, 3)
                if r3 is not None:
                    g["legacy_r3"] += r3
                    g["legacy_n3"] += 1

        g["actual"] += 1
        g["actual_entry"] += p
        r1 = ret_from(code, p, date, 1)
        if r1 is not None:
            g["actual_r1"] += r1
            r3 = ret_from(code, p, date, 3)
            if r3 is not None:
                g["actual_r3"] += r3
                g["actual_n3"] += 1

        unified = None
        if decision is not None and decision["price_high"] is not None and decision["trigger_level"] is not None:
            mode = decision["entry_mode"]
            low = decision["price_low"]
            high, trigger = decision["price_high"], decision["trigger_level"]
            abandon = decision["abandon"]
            valid_until = (decision["valid_until"] or "")[:10]
            if valid_until and date > valid_until:
                unified = None
            else:
                # 触发日只用事件现价 P；P 已含触发时刻信息，不能拿当日 open/low
                # 回看触发前价格。P 不在区间/未过触发线就等后续交易日。
                price = same_day_entry(mode, p, low, high, trigger)
                if price is not None:
                    if abandon is not None and price <= abandon:
                        unified = None
                    else:
                        unified = (price, date)
                else:
                    for j in range(1, WINDOW):
                        if i + j >= len(dates):
                            break
                        cand_date = dates[i + j]
                        if valid_until and cand_date > valid_until:
                            break
                        cand = bar_on(code, cand_date)
                        if cand is None:
                            continue
                        price = entry_price(mode, cand, low, high, trigger)
                        if price is None or price <= 0:
                            continue
                        if abandon is not None and price <= abandon:
                            break
                        unified = (price, cand_date)
                        break
        if unified is None:
            g["no_fill"] += 1
            continue
        price, fill_date = unified
        g["unified"] += 1
        g["unified_entry"] += price
        r1 = ret_from(code, price, fill_date, 1)
        if r1 is not None:
            g["unified_r1"] += r1
            r3 = ret_from(code, price, fill_date, 3)
            if r3 is not None:
                g["unified_r3"] += r3
                g["unified_n3"] += 1
    conn.close()

    print(f"触发（带 decision_id）{len(rows)}；跳过 {skipped}；成本 {args.cost}%（净 = 毛 - 成本）")
    print(f"{'段':<5}{'事件':>5}{'老成交':>7}{'新成交':>7}{'统一成交':>9}{'统一未成交':>11}"
          f"{'均价老':>8}{'均价新':>8}{'均价统一':>9}{'老D+1净':>9}{'新D+1净':>9}{'统D+1净':>9}{'老D+3净':>9}{'新D+3净':>9}{'统D+3净':>9}")
    for seg in ("shadow_legacy", "new"):
        g = stats.get(seg)
        if not g or not g["events"]:
            continue
        ln = g["legacy"] or 1
        an = g["actual"] or 1
        un = g["unified"] or 1
        l3 = g["legacy_n3"] or 1
        a3 = g["actual_n3"] or 1
        u3 = g["unified_n3"] or 1
        print(
            f"{seg:<5}{g['events']:>5}{g['legacy']:>7}{g['actual']:>7}{g['unified']:>9}{g['no_fill']:>11}"
            f"{g['legacy_entry'] / ln:>8.2f}{g['actual_entry'] / an:>8.2f}{g['unified_entry'] / un:>9.2f}"
            f"{g['legacy_r1'] / ln:>+8.2f}{g['actual_r1'] / an:>+8.2f}{g['unified_r1'] / un:>+8.2f}"
            f"{g['legacy_r3'] / l3:>+8.2f}{g['actual_r3'] / a3:>+8.2f}{g['unified_r3'] / u3:>+8.2f}"
        )
    print("\n说明：统一口径从触发日起最多看 5 个交易日；未触发=不成交，不计收益。")
    print("老/新只用了触发日一天，样本数与统一口径不同，比较时以“同事件”看方向。")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
