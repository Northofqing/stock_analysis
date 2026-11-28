#!/usr/bin/env python3
"""因子可用性审计：251 条 new_ctx 事件上，六个因子各有多少覆盖。只读。

因子与数据源：
- 趋势: ticket_decision.context_json.selection（pre20_return/dist_hi60）+ regime
- 量能: stock_daily.volume_ratio / amount（触发日）
- 新闻: news_ai_assessment（target_code，触发日前 3 天）；news_items（code，published_at）
- 财报: financial_statement（code，announced_on <= 触发日）
- 预期: 无估值/PE/目标价表（closing_valuation_item 是持仓估值，不是因子）
- 交易单: 无市场盘口/逐笔（order_audit 是券商委托）
"""
from __future__ import annotations

import argparse
import json
import sqlite3
from collections import defaultdict

DB_DEFAULT = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/stock_analysis.db"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--db", default=DB_DEFAULT)
    args = ap.parse_args()

    conn = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
    conn.row_factory = sqlite3.Row
    events = conn.execute(
        """SELECT l.code, substr(e.event_at,1,10) AS d, d.context_json
           FROM ticket_event e
           JOIN ticket_lifecycle l ON l.id=e.ticket_id
           LEFT JOIN ticket_decision d ON d.decision_id = (
               SELECT d2.decision_id FROM ticket_decision d2
               WHERE d2.code=l.code AND d2.as_of <= substr(e.event_at,1,10)
               ORDER BY d2.as_of DESC, d2.created_at DESC LIMIT 1
           )
           WHERE e.event_kind='entry_triggered'
             AND e.occurrence_identity IS NOT NULL AND e.occurrence_identity <> ''
           ORDER BY e.event_at"""
    ).fetchall()

    total = 0
    stats = defaultdict(int)
    detail = defaultdict(lambda: defaultdict(int))
    for ev in events:
        code, date = ev["code"], ev["d"]
        total += 1
        ctx = {}
        if ev["context_json"]:
            try:
                ctx = json.loads(ev["context_json"])
            except json.JSONDecodeError:
                ctx = {}
        selection = ctx.get("selection") or {}
        if selection.get("pre20_return") is not None or selection.get("dist_hi60") is not None:
            stats["trend"] += 1
            detail[ctx.get("source", "?")]["trend"] += 1
        bar = conn.execute(
            "SELECT volume_ratio, amount FROM stock_daily WHERE code=? AND date=?", (code, date)
        ).fetchone()
        if bar is not None and bar["volume_ratio"] is not None:
            stats["volume"] += 1
        if bar is not None and bar["amount"] is not None:
            stats["amount"] += 1
        news = conn.execute(
            "SELECT COUNT(*) FROM news_ai_assessment WHERE target_code=? "
            "AND date(created_at) BETWEEN date(?, '-3 day') AND ?",
            (code, date, date),
        ).fetchone()
        if news and news[0] > 0:
            stats["news_ai"] += 1
            detail[ctx.get("source", "?")]["news_ai"] += 1
        fin = conn.execute(
            "SELECT COUNT(*) FROM financial_statement WHERE code=? AND announced_on <= ?",
            (code, date),
        ).fetchone()
        if fin and fin[0] > 0:
            stats["financial"] += 1
            detail[ctx.get("source", "?")]["financial"] += 1
        stats["events"] += 1

    print(f"new_ctx 事件 {total} 条\n")
    print(f"{'因子':<10}{'可用条数':>8}{'覆盖率':>9}{'数据源':<40}{'PIT可行性':<12}{'建议'}")
    rows = [
        ("趋势", stats["trend"], "context.selection(pre20/dist_hi60)/regime", "是", "保留"),
        ("量能", stats["volume"], "stock_daily.volume_ratio", "是", "保留（缺失率高时降级）"),
        ("成交额", stats["amount"], "stock_daily.amount", "是", "保留为辅助"),
        ("新闻", stats["news_ai"], "news_ai_assessment(target_code, -3d)", "是（需校验时间）", "保留，先做情绪分桶"),
        ("财报", stats["financial"], "financial_statement(announced_on<=d)", "是（覆盖稀）", "只作过滤，不作主因子"),
        ("预期/估值", 0, "无 PE/目标价/一致预期表", "否", "淘汰或补数据"),
        ("交易单", 0, "无市场盘口/逐笔；order_audit 是券商委托", "否", "淘汰"),
    ]
    for name, n, source, pit, advice in rows:
        print(f"{name:<10}{n:>8}{n / total * 100:>8.1f}%  {source:<40}{pit:<12}{advice}")
    print("\n按来源拆分（可用/总数）：")
    src_total = defaultdict(int)
    for ev in events:
        try:
            ctx = json.loads(ev["context_json"] or "{}")
        except json.JSONDecodeError:
            ctx = {}
        src_total[ctx.get("source", "?")] += 1
    for source, n in sorted(src_total.items(), key=lambda kv: -kv[1]):
        print(f"  {source:<20} n={n:<4} 趋势={detail[source]['trend']:<4} 新闻={detail[source]['news_ai']:<4} 财报={detail[source]['financial']}")
    print("\n说明：预期/估值、交易单两项覆盖为 0，不是“没跑”，是库里没有对应数据源。")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
