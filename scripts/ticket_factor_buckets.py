#!/usr/bin/env python3
"""第一档因子分桶：涨停/连板、龙虎榜、概念、公司行动、新闻、市场状态。只读。

样本：new_ctx 的 entry_triggered 事件（有 decision context）。
收益：D+1 / D+3 收盘 / 触发日现价 P - 1，扣 0.112% 成本。
PIT：涨停/龙虎榜/phase/新闻取触发日前一交易日；概念数仍是当前快照，非 PIT。
每个因子单独分桶，输出 n / 均值 / 胜率；不做多因子组合，不写库。
"""
from __future__ import annotations

import argparse
import json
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

    buckets: dict[tuple[str, str], list[tuple[float, float | None]]] = defaultdict(list)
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

        # PIT：盘中触发时，当日涨停池/龙虎榜/市场 phase 尚未生成；
        # 一律取触发日的前一交易日，避免用收盘后才知道的信息排序。
        lu = conn.execute(
            "SELECT streak, sealed_amount, break_count FROM limit_up_pool_daily WHERE trade_date=? AND code=?",
            (prev, code),
        ).fetchone()
        streak = lu["streak"] if lu and lu["streak"] is not None else 0
        lu_bucket = "0(未涨停)" if streak <= 0 else "1(首板)" if streak == 1 else "2-3" if streak <= 3 else ">=4"
        buckets[("涨停/连板", lu_bucket)].append((r1, r3))

        lhb = conn.execute(
            "SELECT net_amount FROM lhb_daily WHERE trade_date=? AND code=?", (prev, code)
        ).fetchone()
        if lhb is None:
            lhb_bucket = "未上榜"
        else:
            net = lhb["net_amount"] or 0.0
            lhb_bucket = "净买>0" if net > 0 else "净卖<=0"
        buckets[("龙虎榜", lhb_bucket)].append((r1, r3))

        con = conn.execute("SELECT concepts FROM stock_concepts WHERE code=?", (code,)).fetchone()
        n_con = 0
        if con and con["concepts"]:
            try:
                n_con = len(json.loads(con["concepts"]))
            except json.JSONDecodeError:
                n_con = 0
        con_bucket = "0" if n_con == 0 else "1-10" if n_con <= 10 else "11-20" if n_con <= 20 else ">20"
        buckets[("概念数", con_bucket)].append((r1, r3))

        corp = conn.execute(
            "SELECT COUNT(*) FROM corporate_action WHERE code=? AND effective_on BETWEEN date(?, '-30 day') AND ?",
            (code, d, d),
        ).fetchone()
        buckets[("公司行动(30d)", "有" if corp and corp[0] > 0 else "无")].append((r1, r3))

        news = conn.execute(
            "SELECT COUNT(*), SUM(impact='positive') FROM news_ai_assessment "
            "WHERE target_code=? AND date(created_at) BETWEEN date(?, '-3 day') AND ?",
            (code, prev, prev),
        ).fetchone()
        cnt = news[0] if news and news[0] else 0
        news_bucket = "0" if cnt == 0 else "1-2" if cnt <= 2 else ">=3"
        buckets[("新闻条数(3d)", news_bucket)].append((r1, r3))

        regime = conn.execute(
            "SELECT phase, limit_up_count FROM market_regime_daily WHERE trade_date=?", (prev,)
        ).fetchone()
        phase = regime["phase"] if regime and regime["phase"] else "无数据"
        buckets[("市场phase", phase)].append((r1, r3))
    conn.close()

    print(f"样本 {total} 条；成本 {COST}%；D+1/D+3 均为净收益")
    current = None
    for (factor, bucket), vals in sorted(buckets.items(), key=lambda kv: (kv[0][0], -len(kv[1]))):
        if factor != current:
            print(f"\n[{factor}]")
            current = factor
        r1 = [v[0] for v in vals]
        r3 = [v[1] for v in vals if v[1] is not None]
        win = sum(1 for x in r1 if x > 0) / len(r1) * 100.0
        m1 = sum(r1) / len(r1)
        m3 = sum(r3) / len(r3) if r3 else 0.0
        print(f"  {bucket:<12} n={len(r1):<4} D+1={m1:+6.2f}% 胜率={win:5.1f}% D+3={m3:+6.2f}%")
    print("\n说明：单因子分桶，未做多因子/显著性；概念为当前快照非 PIT；公司行动窗口 30 天。")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
