"""只读核对指定日期以来的 Ticket 模拟执行链。退出码 1 表示流程验收未通过。"""

import argparse
import hashlib
import json
import sqlite3
from collections import Counter
from contextlib import closing
from datetime import date
from pathlib import Path

TARGET = 20

# 起点取触发日。重复事件按 decision 折叠，保留计数以便发现异常。
TRIGGERS = """
WITH triggers AS (
    SELECT COALESCE(occurrence_identity, 'legacy-' || id) AS id,
           MIN(ticket_id) AS ticket, COUNT(*) AS events
    FROM ticket_event WHERE event_kind='entry_triggered' AND event_at >= ?
    GROUP BY COALESCE(occurrence_identity, 'legacy-' || id)
    UNION ALL
    SELECT id, NULL, 0 FROM (
        SELECT decision_id AS id FROM ticket_decision
          WHERE proposal_status='triggered' AND updated_at >= ?1
        UNION
        SELECT decision_id AS id FROM ticket_paper_intent WHERE created_at >= ?1
    ) d WHERE NOT EXISTS (
        SELECT 1 FROM ticket_event e
        WHERE e.event_kind='entry_triggered' AND e.occurrence_identity=d.id
    )
)
SELECT e.id, e.events, e.ticket, d.ticket_id, d.code, d.qty, d.config_hash,
       d.output_kind, d.proposal_status, d.context_json, d.valid_until,
       i.status, i.code AS intent_code, i.ticket_id AS intent_ticket,
       i.qty AS intent_qty, i.limit_price, i.valid_until AS intent_until,
       i.paper_plan_id, i.paper_trade_id, i.reject_reason,
       p.id AS trade, p.status AS trade_status, p.quantity, p.fill_price,
       p.code AS trade_code, p.direction, l.decision_id AS linked,
       o.outcome_id, o.filled_qty, o.lot_ref, o.avg_entry, o.no_fill_reason
FROM triggers e
LEFT JOIN ticket_decision d ON d.decision_id=e.id
LEFT JOIN ticket_paper_intent i ON i.decision_id=e.id
LEFT JOIN paper_trades p ON p.plan_id=i.paper_plan_id
LEFT JOIN paper_trade_decision l ON l.plan_id=i.paper_plan_id
LEFT JOIN decision_outcome o ON o.decision_id=e.id AND o.source='paper' AND o.exit_leg=1
"""


def classify(row):
    if row["events"] == 0:
        return "missing_trigger"
    if not row["output_kind"]:
        return "missing_decision"
    if row["events"] != 1 or row["ticket"] != row["ticket_id"] or row["proposal_status"] != "triggered":
        return "trigger_conflict"
    if row["output_kind"] != "executable":
        return "reference_executed" if row["status"] or row["outcome_id"] else "reference"
    payload = row["context_json"]
    digest = hashlib.sha256(payload.replace(row["id"], "", 1).encode()).hexdigest()
    if row["id"] != "td-" + digest:
        return "context_hash_mismatch"
    context = json.loads(payload)
    if (context.get("output_kind") != "executable_price" or not row["config_hash"]
            or not row["qty"] or row["qty"] <= 0 or row["qty"] % 100
            or any(context.get(k) != row[k] for k in ("ticket_id", "code", "config_hash", "qty", "valid_until"))
            or context.get("decision_id") != row["id"]):
        return "context_conflict"
    status = row["status"]
    if not status:
        return "missing_intent"
    if (row["code"], row["qty"], row["ticket_id"], row["valid_until"]) != (
            row["intent_code"], row["intent_qty"], row["intent_ticket"], row["intent_until"]):
        return "intent_conflict"
    if status in ("pending", "submitted"):
        return status
    if not row["outcome_id"]:
        return "missing_outcome"
    no_fill = (row["filled_qty"] == 0 and row["avg_entry"] is None
               and (row["no_fill_reason"] or "").strip() and row["no_fill_reason"] == row["reject_reason"])
    if status in ("rejected", "expired"):
        if no_fill and all(row[k] is None for k in ("lot_ref", "trade", "linked", "paper_trade_id")):
            return status
        return "no_order_conflict"
    plan = row["paper_plan_id"] or ""
    if (not plan.startswith("paper:") or not plan.endswith(":ticket-buy-v1:" + row["id"])
            or row["lot_ref"] != plan or row["linked"] != row["id"]
            or not row["trade"] or row["trade"] != row["paper_trade_id"]
            or row["trade_code"] != row["code"] or row["direction"] != "buy"
            or row["quantity"] != row["qty"]):
        return "trade_link_conflict"
    if (status == "filled" and row["trade_status"] == "Filled" and row["filled_qty"] == row["qty"]
            and row["fill_price"] == row["avg_entry"] and 0 < (row["avg_entry"] or 0) <= row["limit_price"]
            and not row["no_fill_reason"]):
        return status
    if status == "not_filled" and no_fill and row["trade_status"] in ("NotFilled", "Invalidated"):
        return status
    return "trade_outcome_conflict"


def audit(db, since):
    db.row_factory = sqlite3.Row
    states, reasons = {}, Counter()
    for row in db.execute(TRIGGERS, (since,)):
        key = row["id"]
        states[key] = "duplicate_outcome" if key in states else classify(row)
        if row["status"] == "rejected":
            reason = row["reject_reason"] or ""
            if reason.startswith("quote unavailable"):
                reasons["quote_unavailable"] += 1
            elif "above limit" in reason:
                reasons["above_limit"] += 1
            elif "concentration" in reason:
                reasons["concentration"] += 1
            else:
                reasons["other"] += 1
    counts = Counter(states.values())
    complete = sum(counts[k] for k in ("filled", "not_filled", "rejected", "expired"))
    gaps = len(states) - complete - counts["reference"]
    return dict(since=since, target=TARGET, complete=complete, gaps=gaps,
                states=dict(counts), rejections=dict(reasons), passed=complete >= TARGET and gaps == 0)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--db", required=True, type=Path)
    parser.add_argument("--since", required=True, type=date.fromisoformat)
    args = parser.parse_args()
    with closing(sqlite3.connect(args.db.resolve().as_uri() + "?mode=ro", uri=True)) as db:
        db.execute("PRAGMA query_only=ON")
        result = audit(db, args.since.isoformat())
    print(json.dumps(result, ensure_ascii=False, sort_keys=True))
    raise SystemExit(0 if result["passed"] else 1)
