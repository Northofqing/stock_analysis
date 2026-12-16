"""仅在内存库检验统计口径，不作为前瞻样本。"""

import hashlib
import json
import sqlite3
import unittest

from scripts.ticket_paper_pilot import audit


class TicketPilot(unittest.TestCase):
    def setUp(self):
        self.db = sqlite3.connect(":memory:")
        self.addCleanup(self.db.close)
        self.db.executescript("""
            CREATE TABLE ticket_event(id INTEGER PRIMARY KEY, occurrence_identity, ticket_id, event_kind, event_at);
            CREATE TABLE ticket_decision(decision_id, ticket_id, code, qty, config_hash,
                output_kind, proposal_status, context_json, valid_until, updated_at);
            CREATE TABLE ticket_paper_intent(decision_id, status, code, ticket_id, qty,
                limit_price, valid_until, paper_plan_id, paper_trade_id, reject_reason, created_at, updated_at);
            CREATE TABLE paper_trades(plan_id, id, status, quantity, fill_price, code, direction);
            CREATE TABLE paper_trade_decision(plan_id, decision_id);
            CREATE TABLE decision_outcome(decision_id, outcome_id, filled_qty, lot_ref,
                avg_entry, no_fill_reason, source, exit_leg);
        """)

    def reject(self, ticket, reason="above limit"):
        ctx = dict(decision_id="", ticket_id=ticket, code="TEST", qty=100,
                   config_hash="test", output_kind="executable_price", valid_until="2026-12-11")
        key = "td-" + hashlib.sha256(json.dumps(ctx).encode()).hexdigest()
        ctx["decision_id"] = key
        self.db.execute("INSERT INTO ticket_event VALUES(NULL,?,?,'entry_triggered','2026-12-11')", (key, ticket))
        self.db.execute("""INSERT INTO ticket_decision VALUES(?,?,'TEST',100,'test',
            'executable','triggered',?,'2026-12-11','2026-12-11')""", (key, ticket, json.dumps(ctx)))
        self.db.execute("""INSERT INTO ticket_paper_intent VALUES(?,'rejected','TEST',?,100,
            10,'2026-12-11',NULL,NULL,?,
            '2026-12-11T01:30:00.000Z','2026-12-11T01:30:01.250Z')""", (key, ticket, reason))
        self.db.execute("""INSERT INTO decision_outcome VALUES(?,?,0,NULL,NULL,?,
            'paper',1)""", (key, key, reason))
        return key

    def test_only_distinct_complete_paper_decisions_count(self):
        for ticket in range(19):
            self.reject(ticket)
        self.assertFalse(audit(self.db, "2026-12-11")["passed"])
        key = self.reject(19)
        self.db.execute("PRAGMA query_only=ON")
        self.assertTrue(audit(self.db, "2026-12-11")["passed"])
        strict = audit(self.db, "2026-12-11", require_fill=True)
        self.assertTrue(strict["sample_passed"])
        self.assertFalse(strict["passed"])
        self.db.execute("PRAGMA query_only=OFF")
        self.db.execute("INSERT INTO decision_outcome SELECT * FROM decision_outcome WHERE decision_id=?", (key,))
        report = audit(self.db, "2026-12-11")
        self.assertEqual((report["complete"], report["gaps"]), (19, 1))
        self.assertEqual(report["states"]["duplicate_outcome"], 1)
        self.assertEqual(report["rejections"], {"above_limit": 20})
        self.assertEqual(report["evaluated"], 19)
        self.assertFalse(report["passed"])

    def test_missing_trigger_and_tampered_context_are_gaps(self):
        self.reject(1)
        self.reject(2)
        self.db.execute("DELETE FROM ticket_event WHERE ticket_id=1")
        self.db.execute("UPDATE ticket_decision SET context_json='{}' WHERE ticket_id=2")
        self.assertEqual(audit(self.db, "2026-12-11")["states"],
                         {"missing_trigger": 1, "context_hash_mismatch": 1})

    def test_quote_failures_are_traceable_but_cannot_pass_the_pilot(self):
        for ticket in range(20):
            self.reject(ticket)
        reason = "quote unavailable: realtime quote for TEST is stale: age_ms=5288"
        self.db.execute("UPDATE ticket_paper_intent SET reject_reason=?", (reason,))
        self.db.execute("UPDATE decision_outcome SET no_fill_reason=?", (reason,))
        result = audit(self.db, "2026-12-11")
        self.assertEqual((result["complete"], result["gaps"]), (20, 0))
        self.assertFalse(result["passed"])
        self.assertEqual((result["evaluated"], result["technical_failures"]), (0, 20))
        for ticket in range(20, 40):
            self.reject(ticket)
        result = audit(self.db, "2026-12-11")
        self.assertEqual((result["evaluated"], result["technical_failures"]), (20, 20))
        self.assertEqual(result["technical_failure_rate"], 0.5)
        self.assertFalse(result["fill_observed"])

    def test_twenty_receipts_with_eight_quote_failures_are_only_twelve_samples(self):
        reasons = (["quote unavailable: stale"] * 8 +
                   ["post-trade concentration exceeds pretrade-equity policy"] * 3 +
                   ["above limit"] * 9)
        for i, reason in enumerate(reasons):
            self.reject(i, reason)
        self.db.execute("UPDATE ticket_paper_intent SET updated_at='2026-12-11T05:15:24Z' WHERE ticket_id=0")
        self.db.execute("PRAGMA query_only=ON")
        report = audit(self.db, "2026-12-11")
        self.assertEqual((report["complete"], report["evaluated"], report["gaps"]), (20, 12, 0))
        self.assertEqual(report["rejections"], {"quote_unavailable": 8, "concentration": 3, "above_limit": 9})
        self.assertEqual(report["technical_failure_rate"], 0.4)
        self.assertEqual(report["resolution_ms"]["p95"], 1250)
        self.assertGreater(report["resolution_ms"]["max"], 10000000)
        self.assertFalse(report["passed"])

    def test_latency_and_failure_rate_exclude_missing_receipts(self):
        for ticket in range(3):
            self.reject(ticket)
        self.db.execute("""UPDATE ticket_paper_intent SET updated_at='2026-12-11T01:35:00.000Z'
            WHERE ticket_id=2""")
        self.db.execute("DELETE FROM decision_outcome WHERE decision_id IN "
                        "(SELECT decision_id FROM ticket_paper_intent WHERE ticket_id=2)")
        result = audit(self.db, "2026-12-11")
        self.assertEqual(result["gaps"], 1)
        self.assertEqual(result["resolution_ms"], {"n": 2, "median": 1250, "p95": 1250, "max": 1250})

    def test_unknown_or_expired_does_not_count_as_evaluated(self):
        self.reject(1, "execution session elapsed")
        self.reject(2, "unclassified")
        self.db.execute("UPDATE ticket_paper_intent SET status='expired' WHERE ticket_id=1")
        result = audit(self.db, "2026-12-11")
        self.assertEqual((result["complete"], result["evaluated"], result["gaps"]), (2, 0, 0))
        self.assertEqual(result["session_expired"], 1)

    def test_fill_requires_matching_lot_trade_and_decision(self):
        key = self.reject(1)
        plan = "paper:epoch:ticket-buy-v1:" + key
        self.db.execute("""UPDATE ticket_paper_intent SET status='filled',paper_plan_id=?,
            paper_trade_id=7,reject_reason=NULL""", (plan,))
        self.db.execute("""UPDATE decision_outcome SET lot_ref=?,filled_qty=100,
            avg_entry=10,no_fill_reason=NULL""", (plan,))
        self.db.execute("INSERT INTO paper_trades VALUES(?,7,'Filled',100,10,'TEST','buy')", (plan,))
        self.assertEqual(audit(self.db, "2026-12-11")["states"], {"trade_link_conflict": 1})
        self.db.execute("INSERT INTO paper_trade_decision VALUES(?,?)", (plan, key))
        report = audit(self.db, "2026-12-11")
        self.assertEqual(report["states"], {"filled": 1})
        self.assertTrue(report["fill_observed"])
        self.assertFalse(audit(self.db, "2026-12-11", require_fill=True)["passed"])
        self.db.execute("SAVEPOINT full_sample")
        for i in range(2, 21):
            self.reject(i)
        self.assertTrue(audit(self.db, "2026-12-11", require_fill=True)["passed"])
        self.db.execute("ROLLBACK TO full_sample")
        self.db.execute("UPDATE ticket_paper_intent SET limit_price=9.99")
        self.assertEqual(audit(self.db, "2026-12-11")["states"], {"trade_outcome_conflict": 1})
        self.db.execute("UPDATE decision_outcome SET source='calibration'")
        self.assertEqual(audit(self.db, "2026-12-11")["states"], {"missing_outcome": 1})
