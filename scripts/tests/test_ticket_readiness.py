"""Readiness at the daily CLI / cron boundary."""
import json
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parents[1]
DAY = "2026-12-25"


def coverage(n=9):
    return {"date": DAY, "total": 10, "snapshot_rows": 1000, "failed": 10 - n,
            "confirmed": [[f"板块{i}", f"BK{i:04}", 20] for i in range(n)]}


class DailyCheck(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.data = self.root / "data"
        (self.data / "board_coverage").mkdir(parents=True)
        self.manifest = self.data / "board_coverage" / f"{DAY}.json"
        db = sqlite3.connect(self.data / "stock_analysis.db")
        db.executescript("""
            CREATE TABLE stock_daily(date TEXT);
            INSERT INTO stock_daily VALUES('2026-12-25');
            CREATE TABLE ticket_event(event_kind TEXT,event_at TEXT);
            CREATE TABLE ticket_lifecycle(close_date TEXT);
            CREATE TABLE news_ai_assessment(created_at TEXT,target_code TEXT);
        """)
        db.close()

    def run_daily(self):
        return subprocess.run(
            [sys.executable, "-B", str(SCRIPTS / "ticket_acceptance_check.py"),
             "--root", str(self.root), "--date", DAY, "--phase", "close"],
            text=True, capture_output=True, check=False,
        )

    def test_daily_uses_dated_manifest_not_historical_pool_size(self):
        self.manifest.write_text(json.dumps(coverage(5)))
        result = self.run_daily()
        self.assertIn("FAIL    B2 收盘板块成分: 确认 5/10", result.stdout)
        self.assertIn("至少 9", result.stdout)
        self.manifest.write_text(json.dumps(coverage()))
        self.assertIn("PASS    B2 收盘板块成分: 确认 9/10", self.run_daily().stdout)

    def test_malformed_manifests_never_count_as_ready(self):
        from scripts.ticket_readiness import board_coverage
        for column, bad in [(0, "板块1"), (1, "BK0001"), (2, 0), (2, True), (0, ""), (1, None)]:
            with self.subTest(column=column, value=bad):
                obj = coverage()
                obj["confirmed"][0][column] = bad
                self.manifest.write_text(json.dumps(obj))
                self.assertFalse(board_coverage(self.data, DAY)[0])
        for changes in [{"total": 9, "failed": 0}, {"failed": 0}, {"snapshot_rows": 179},
                        {"confirmed": [None] * 9}, {"date": "2026-12-24"}, {"total": True}]:
            self.manifest.write_text(json.dumps({**coverage(), **changes}))
            self.assertFalse(board_coverage(self.data, DAY)[0], changes)

    def test_checked_date_is_not_a_filesystem_path(self):
        result = subprocess.run([sys.executable, "-B", str(SCRIPTS / "ticket_acceptance_check.py"),
                                 "--root", str(self.root), "--date", "../2026-12-25"],
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 2)
        self.assertNotIn("Traceback", result.stderr)
