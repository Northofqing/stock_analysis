"""Check frozen auction watchlists against subsequent daily bars."""
import datetime as dt
import json
import sqlite3
import tempfile
import unittest
from pathlib import Path

from scripts import auction_selection_review as review


class SelectionReview(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.db = sqlite3.connect(":memory:")
        self.addCleanup(self.db.close)
        self.db.executescript("""
            CREATE TABLE stock_daily(code, date, open, close, is_suspended);
            INSERT INTO stock_daily VALUES
              ('A','2026-12-11',10,11,0), ('B','2026-12-11',20,19,0),
              ('C','2026-12-11',10,11,0), ('A','2026-12-14',10,11,0),
              ('B','2026-12-14',20,18,0), ('C','2026-12-14',10,10,0),
              ('A','2026-12-18',10,12,0), ('B','2026-12-18',20,10,1),
              ('C','2026-12-18',10,9,0), ('B','2026-12-21',20,22,0);
            ALTER TABLE stock_daily ADD COLUMN volume REAL DEFAULT 100;
        """)
        self.day = dt.date(2026, 12, 11)
        self.snap = dict(version=1, date=str(self.day), batch_id="test", verified_empty=False,
                         requested=["A", "B", "C"], top2=["A", "B"], trend_top2=["A"], rows=[
            dict(code="A", rank=1, ratio=20, trend="pass", selected=True, reason="qualified"),
            dict(code="B", rank=2, ratio=12, trend="weak", selected=False, reason="qualified"),
            dict(code="C", rank=3, ratio=5, trend="pass", selected=False, reason="qualified"),
        ])

    def run_review(self, as_of, end=None):
        (self.root / f"{self.day}.json").write_text(json.dumps(self.snap))
        return review.review(self.db, self.root, self.day, end or self.day, as_of)

    def test_exact_day_suspension_unavailable_and_no_promotion(self):
        report = self.run_review(dt.date(2026, 12, 21))
        self.assertEqual(report["D+1"]["top2"]["evaluated"], 2)
        self.assertEqual(report["D+5"]["top2"]["missing"], 1)
        self.assertEqual(report["watchlists"][str(self.day)], {"top2":["A","B"], "trend_top2":["A"]})
        self.assertEqual(report["D+5"]["trend_top2"]["evaluated"], 1)
        self.assertEqual(report["D+5"]["trend_top2"]["mean_pct"], 20.0)
        self.assertEqual(report["D+5"]["rest"]["mean_pct"], -10.0)
        self.assertEqual(report["D+5"]["paired_top2_vs_rest"]["days"], 0)
        self.assertEqual(report["D+1"]["paired_top2_vs_rest"]["days"], 1)
        self.assertEqual(report["D+1"]["top2_weak"]["mean_pct"], -10.0)
        pair = report["D+1"]["paired_trend_top2_vs_top2_weak"]
        self.assertEqual((pair["days"], pair["mean_difference_pp"]), (1, 20.0))
        self.assertIsNone(pair["without_best_day_pp"])
        self.assertEqual(report["D+5"]["paired_trend_top2_vs_top2_weak"]["days"], 0)

    def test_missing_history_is_not_a_weak_trend_or_a_replacement(self):
        self.snap["rows"][1]["trend"] = "history_unavailable"
        report = self.run_review(dt.date(2026, 12, 14))
        self.assertEqual(report["D+1"]["top2"]["evaluated"], 2)
        self.assertEqual(report["D+1"]["top2_weak"]["evaluated"], 0)
        self.assertEqual(report["reasons"]["trend_history_unavailable"], 1)
        self.assertEqual(report["D+1"]["trend_top2"]["evaluated"], 1)

    def test_no_turnover_or_bad_ranking(self):
        self.db.execute("UPDATE stock_daily SET volume=0 WHERE code='A'")
        report = self.run_review(dt.date(2026, 12, 14))
        self.assertEqual(report["D+1"]["top2"]["missing"], 1)
        self.snap["rows"][2]["ratio"] = 100
        with self.assertRaises(ValueError):
            self.run_review(self.day)

    def test_threshold_control_and_single_day_dependence(self):
        self.snap["rows"][2].update(rank=None, ratio=4.9, trend="not_evaluated",
                                    reason="below_threshold")
        self.snap["requested"].append("D")
        self.snap["rows"].append(dict(code="D", rank=None, ratio=None, trend="not_evaluated",
                                      reason="missing_ratio", selected=False))
        last = dt.date(2026, 12, 18)
        self.run_review(last)
        self.day = dt.date(2026, 12, 14)
        self.snap["date"] = str(self.day)
        self.run_review(last)
        self.db.executescript("""
            INSERT INTO stock_daily VALUES ('A','2026-12-15',10,12,0,50),
                ('B','2026-12-15',20,20,0,100), ('C','2026-12-15',10,9,0,100);
        """)
        report = review.review(self.db, self.root, dt.date(2026, 12, 11), self.day, last)
        self.assertEqual(report["D+1"]["below_threshold"]["evaluated"], 2)
        self.assertEqual(report["reasons"]["missing_ratio"], 2)
        self.assertEqual(report["D+1"]["paired_qualified_vs_below_threshold"],
                         {"days": 2, "mean_difference_pp": 10.0, "without_best_day_pp": 0.0})

    def test_future_bars_do_not_leak_and_missing_is_not_a_loss(self):
        report = self.run_review(dt.date(2026, 12, 14), dt.date(2026, 12, 14))
        self.assertEqual(report["missing_days"], ["2026-12-14"])
        self.assertIsNone(report["D+5"]["trend_top2"]["up_pct"])
        self.assertEqual(report["D+5"]["trend_top2"]["pending"], 1)
        self.assertEqual(report["D+1"]["rest"]["up_pct"], 0)

    def test_verified_empty_distinct_from_missing_day(self):
        self.snap.update(rows=[], top2=[], trend_top2=[], verified_empty=True)
        report = self.run_review(self.day)
        self.assertEqual(report["missing_days"], [])
        self.assertEqual(report["verified_empty_days"], ["2026-12-11"])
        self.assertIsNone(report["D+1"]["qualified"]["mean_pct"])

    def test_native_batches_must_cover_exactly_one_round(self):
        self.snap.pop("batch_id")
        self.snap.update(version=2, round_id="round", parts=[
            dict(batch_id="one", requested=["A", "B"], verified_empty=False),
            dict(batch_id="two", requested=["C"], verified_empty=False),
        ])
        self.snap.update(received_at="2026-12-11T01:26:01Z", frozen_at="2026-12-11T01:26:02Z")
        for part in self.snap["parts"]:
            part["received_at"] = self.snap["received_at"]
        for row, batch in zip(self.snap["rows"], ("one", "one", "two")):
            row["batch_id"] = batch
        self.assertEqual(self.run_review(self.day)["D+1"]["qualified"]["pending"], 3)
        self.snap["parts"][0]["received_at"] = "2026-12-10T01:26:01Z"
        with self.assertRaises(ValueError):
            self.run_review(self.day)
        self.snap["parts"][0]["received_at"] = self.snap["received_at"]
        self.snap["rows"][2]["batch_id"] = "one"
        with self.assertRaises(ValueError):
            self.run_review(self.day)
        self.snap["parts"].pop()
        with self.assertRaises(ValueError):
            self.run_review(self.day)

    def test_wrong_day_or_inconsistent_selection_rejected(self):
        self.snap["date"] = "2026-12-10"
        with self.assertRaises(ValueError):
            self.run_review(self.day)
        self.snap.update(date=str(self.day), trend_top2=["C"])
        with self.assertRaises(ValueError):
            self.run_review(self.day)
        self.snap.update(top2=["A", "C"], trend_top2=["A"])
        with self.assertRaises(ValueError):
            self.run_review(self.day)


class Inspection(unittest.TestCase):
    def test_missing_invalid_and_verified_empty_are_distinct(self):
        from scripts import ticket_ops_check as ops
        with tempfile.TemporaryDirectory() as tmp:
            day = dt.date(2026, 12, 11)
            path = Path(tmp) / "auction_selection/2026-12-11.json"
            path.parent.mkdir()
            self.assertFalse(ops.due_at("opening", "auction_selection", 574))
            self.assertTrue(ops.due_at("opening", "auction_selection", 575))
            self.assertEqual(ops.auction_status(Path(tmp), day)["state"], "missing")
            path.write_text("{}")
            self.assertEqual(ops.auction_status(Path(tmp), day)["state"], "invalid")
            snapshot = dict(date=str(day), version=2, round_id="id", requested=["600000"],
                rows=[], verified_empty=True, top2=[], trend_top2=[],
                received_at="2026-12-11T01:26:00Z", frozen_at="2026-12-11T01:26:00.800Z",
                parts=[dict(requested=["600000"], verified_empty=True, batch_id="a",
                            received_at="2026-12-11T01:26:00Z", observed_at="2026-12-11T01:26:00.735Z")])
            path.write_text(json.dumps(snapshot))
            self.assertEqual(ops.auction_status(Path(tmp), day)["state"], "verified_empty")
            snapshot["parts"][0]["observed_at"] = "2026-12-11T01:26:00.801Z"
            path.write_text(json.dumps(snapshot))
            self.assertEqual(ops.auction_status(Path(tmp), day)["state"], "invalid")
