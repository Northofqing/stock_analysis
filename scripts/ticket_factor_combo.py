#!/usr/bin/env python3
"""多因子组合：连板 × 龙虎榜净买 × 市场 phase。只读。

PIT：涨停池/龙虎榜/市场 phase 取触发日的前一交易日；盘中触发时当日收盘后
才生成的数据不可见。概念数仍是当前快照（非 PIT），只作线索。

在 ticket_factor_buckets.py 的单因子基础上，测组合与简单打分：
- A 连板(>=2)
- B 龙虎榜净买(>0)
- C ferment 阶段
- D 连板+净买
- E 连板+ferment
- F 净买+ferment
- G 三项打分 0/1/2/3
输出 n / D+1 / 胜率 / D+3（净，扣 0.112%）。
"""
from __future__ import annotations

import argparse
import re
import sqlite3
from collections import defaultdict

PRICE_RE = re.compile(r"现价\s*([0-9]+(?:\.[0-9]+)?)")
DB_DEFAULT = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"
COST = 0.112


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--db", default=DB_DEFAULT)
    args = ap.parse_args()
    conn = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
    conn.row_factory = sqlite3.Row
    dates = [r[0] for r in conn.execute("SELECT DISTINCT date FROM stock_daily ORDER BY date")]
    idx = {d: i for i, d in enumerate(dates)}
    events = conn.execute(
        """SELECT l.code, substr(e.event_at,1,10) AS d, e.summary
           FROM ticket_event e JOIN ticket_lifecycle l ON l.id=e.ticket_id
           WHERE e.event_kind='entry_triggered'
             AND e.occurrence_identity IS NOT NULL AND e.occurrence_identity <> ''
           ORDER BY e.event_at"""
    ).fetchall()

    def close_on(code: str, date: str):
        r = conn.execute("SELECT close FROM stock_daily WHERE code=? AND date=?", (code, date)).fetchone()
        return r[0] if r else None

    combos: dict[str, list[tuple[float, float | None]]] = defaultdict(list)
    total = 0
    for ev in events:
        m = PRICE_RE.search(ev["summary"] or "")
        if not m or ev["d"] not in idx:
            continue
        p = float(m.group(1))
        i = idx[ev["d"]]
        if i + 1 >= len(dates) or p <= 0:
            continue
        n1 = close_on(ev["code"], dates[i + 1])
        if n1 is None:
            continue
        n3 = close_on(ev["code"], dates[i + 3]) if i + 3 < len(dates) else None
        r1 = (n1 / p - 1.0) * 100.0 - COST
        r3 = (n3 / p - 1.0) * 100.0 - COST if n3 else None
        total += 1
        code, d = ev["code"], ev["d"]
        prev = dates[i - 1] if i > 0 else None
        if prev is None:
            continue

        # PIT：盘中触发时当日涨停池/龙虎榜/phase 尚未生成，取前一交易日。
        lu = conn.execute(
            "SELECT streak FROM limit_up_pool_daily WHERE trade_date=? AND code=?", (prev, code)
        ).fetchone()
        streak = lu["streak"] if lu and lu["streak"] is not None else 0
        lhb = conn.execute(
            "SELECT net_amount FROM lhb_daily WHERE trade_date=? AND code=?", (prev, code)
        ).fetchone()
        net_buy = lhb is not None and (lhb["net_amount"] or 0.0) > 0
        regime = conn.execute(
            "SELECT phase FROM market_regime_daily WHERE trade_date=?", (prev,)
        ).fetchone()
        phase = regime["phase"] if regime and regime["phase"] else ""
        ferment = phase == "ferment"

        if streak >= 2:
            combos["A 连板>=2"].append((r1, r3))
        if net_buy:
            combos["B 净买"].append((r1, r3))
        if ferment:
            combos["C ferment"].append((r1, r3))
        if streak >= 2 and net_buy:
            combos["D 连板+净买"].append((r1, r3))
        if streak >= 2 and ferment:
            combos["E 连板+ferment"].append((r1, r3))
        if net_buy and ferment:
            combos["F 净买+ferment"].append((r1, r3))
        score = int(streak >= 2) + int(net_buy) + int(ferment)
        combos[f"G 打分{score}"].append((r1, r3))
    conn.close()

    print(f"样本 {total} 条；净收益（成本 {COST}%）")
    print(f"{'组合':<18}{'n':>5}{'D+1':>9}{'胜率':>8}{'D+3':>9}")
    for name in sorted(combos):
        vals = combos[name]
        r1 = [v[0] for v in vals]
        r3 = [v[1] for v in vals if v[1] is not None]
        win = sum(1 for x in r1 if x > 0) / len(r1) * 100.0
        m1 = sum(r1) / len(r1)
        m3 = sum(r3) / len(r3) if r3 else 0.0
        print(f"{name:<18}{len(r1):>5}{m1:>+8.2f}%{win:>7.1f}%{m3:>+8.2f}%")
    print("\n说明：组合样本很小，只用于筛假设；涨停/龙虎榜/phase/新闻已取触发日前一交易日，概念数仍是当前快照（非 PIT）。")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
