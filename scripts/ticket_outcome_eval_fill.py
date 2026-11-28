#!/usr/bin/env python3
"""ticket_outcome_eval 填充（只读主库，写独立 research 库）。

口径：trail3 + T+1 + 前日 peak + 跳空开盘，hold=5，成本默认 0.084%。
study_id 固定 rr_trail3_exploratory；确认组 6.8_confirmatory 不在这里写。
"""
from __future__ import annotations

import argparse
import datetime as dt
import sqlite3
import sys

from ticket_rr_eval import (
    DB_DEFAULT,
    data_version,
    entry_price,
    ex_rights_blocked,
    next_days,
    pre3_bucket,
    prior_days,
    simulate_exit,
)

RESEARCH_DEFAULT = "/Users/zhangzhen/.local/share/stock-analysis-runtime/data/research.sqlite3"
STUDY_ID = "rr_trail3_exploratory"
HOLD = 5


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--db", default=DB_DEFAULT)
    ap.add_argument("--research-db", default=RESEARCH_DEFAULT)
    ap.add_argument("--cost", type=float, default=0.084)
    ap.add_argument("--hold", type=int, default=HOLD)
    ap.add_argument("--dry-run", action="store_true")
    args = ap.parse_args()

    src = sqlite3.connect(f"file:{args.db}?mode=ro", uri=True)
    src.row_factory = sqlite3.Row
    dst = sqlite3.connect(args.research_db)
    dst.row_factory = sqlite3.Row

    decisions = src.execute(
        "SELECT decision_id, code, as_of, source, entry_mode, price_low, price_high, "
        "trigger_level, abandon, rule_version, target_price, trail_pct, exit_rule "
        "FROM ticket_decision "
        "WHERE price_low IS NOT NULL AND abandon IS NOT NULL AND trigger_level IS NOT NULL "
        "ORDER BY as_of, decision_id"
    ).fetchall()

    now = dt.datetime.now().astimezone().replace(microsecond=0).isoformat()
    written = skipped = no_bar = quarantine = complete_n = 0
    for d in decisions:
        # 每个决策在当前 study 下只保留一条“当前有效”评估；旧 data_version /
        # 旧规则的结果先删除，避免补一根 bar 后同一决策被重复计成熟样本。
        if not args.dry_run:
            dst.execute(
                "DELETE FROM ticket_outcome_eval WHERE decision_id=? AND study_id=?",
                (d["decision_id"], STUDY_ID),
            )
        days = next_days(src, d["code"], d["as_of"], args.hold)
        if not days:
            no_bar += 1
            continue
        as_of_bar = src.execute(
            "SELECT date, open, high, low, close, pct_chg, is_suspended, volume, data_source "
            "FROM stock_daily WHERE code=? AND date=?",
            (d["code"], d["as_of"]),
        ).fetchone()
        pre_window = list(reversed(prior_days(src, d["code"], d["as_of"], 3)))
        if as_of_bar is not None:
            pre_window.append(as_of_bar)
        if ex_rights_blocked(pre_window + list(days)):
            quarantine += 1
            continue
        entry = entry_price(
            d["entry_mode"], days[0], d["price_low"], d["price_high"], d["trigger_level"]
        )
        if entry is None or entry <= d["abandon"]:
            skipped += 1
            continue
        # D16：优先使用提案写入的退出参数；历史行为 NULL 时按 trail3 兜底。
        trail = float(d["trail_pct"]) if d["trail_pct"] is not None else 3.0
        eval_rule_version = f"trail{trail:g}_t1_v1"
        result = simulate_exit(days, entry, d["abandon"], exit="trail", trail=trail, hold=args.hold)
        gross = (result.exit_price - entry) / entry * 100.0
        net = gross - args.cost
        complete = 1 if len(days) >= args.hold else 0
        complete_n += complete
        peak = entry * (1.0 + result.mfe_pct / 100.0) if result.mfe_pct is not None else None
        row = (
            d["decision_id"], STUDY_ID, eval_rule_version,
            data_version(src, d["code"], d["as_of"], args.hold),
            d["rule_version"], d["source"], d["entry_mode"], pre3_bucket(src, d["code"], d["as_of"]),
            entry, d["abandon"], peak, result.exit_kind, result.exit_price, result.exit_date,
            gross, args.cost, net, len(days), complete, now,
        )
        if args.dry_run:
            written += 1
            continue
        dst.execute(
            "INSERT INTO ticket_outcome_eval (decision_id, study_id, eval_rule_version, data_version, "
            "decision_rule_version, source, entry_mode, pre3, entry, stop, trail_peak, exit_kind, "
            "exit_price, exit_date, gross_pct, cost_pct, net_pct, window_days, complete, evaluated_at) "
            "VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) "
            "ON CONFLICT(decision_id, study_id, eval_rule_version, data_version) DO UPDATE SET "
            "decision_rule_version=excluded.decision_rule_version, source=excluded.source, "
            "entry_mode=excluded.entry_mode, pre3=excluded.pre3, entry=excluded.entry, "
            "stop=excluded.stop, trail_peak=excluded.trail_peak, exit_kind=excluded.exit_kind, "
            "exit_price=excluded.exit_price, exit_date=excluded.exit_date, gross_pct=excluded.gross_pct, "
            "cost_pct=excluded.cost_pct, net_pct=excluded.net_pct, window_days=excluded.window_days, "
            "complete=excluded.complete, evaluated_at=excluded.evaluated_at",
            row,
        )
        written += 1
    if not args.dry_run:
        dst.commit()
    print(
        f"decisions={len(decisions)} written={written} skipped_no_entry={skipped} "
        f"no_bar={no_bar} quarantine={quarantine} complete={complete_n} dry_run={args.dry_run}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
