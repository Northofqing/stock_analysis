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

    def test_historical_evidence_excludes_undated_monitor_and_other_day_quotes(self):
        logs = self.root / "logs"
        logs.mkdir()
        (logs / "monitor-launchd.stderr.log").write_text(
            "[09:25:05 INFO] [盘口] 09:25 验证 provider=Stale\n"
            "[10:30:00 INFO] [多周期] 无共振信号\n")
        (logs / "grpc-market-server.stderr.log").write_text(
            f"[{DAY}T01:37:00Z] [MarketOrderBooks] outcome=available provider=Tencent "
            "source_at=2026-12-24T09:36:59+08:00\n"
            f"[{DAY}T01:38:00Z] [MarketOrderBooks] outcome=available provider=Tencent "
            f"source_at={DAY}T09:37:59+08:00\n")
        (self.data / "minute_review").mkdir()
        (self.data / "minute_review" / f"{DAY}-1030.done").touch()
        result = self.run_daily()
        self.assertNotIn("Stale", result.stdout)
        self.assertIn("连续竞价成功 1 次", result.stdout)
        self.assertIn("FAIL    7.4 盘中多周期槽位", result.stdout)

    def test_current_manual_log_discards_previous_day_and_ignores_obsolete_launchd(self):
        from scripts import ticket_readiness
        from datetime import datetime
        from zoneinfo import ZoneInfo
        import os
        logs = self.root / "logs"
        logs.mkdir()
        old = logs / "monitor-launchd.stderr.log"
        old.write_text("[09:25:01 INFO] [盘口] 09:25 验证 provider=Old\n")
        os.utime(old, (1,1))
        current = logs / "monitor-manual.log"
        current.write_text("[09:25:06 INFO] [盘口] 09:25 验证 provider=Yesterday\n"
                           "[23:59:58 INFO] heartbeat\n[00:00:04 INFO] heartbeat\n"
                           "[09:25:06 INFO] [盘口] 09:25 验证 provider=Tencent\n")
        now = datetime.now(ZoneInfo("Asia/Shanghai"))
        self.assertEqual(ticket_readiness.monitor_log(self.root), current)
        text = ticket_readiness.today_evidence(current, now.date())
        self.assertIn("Tencent", text)
        self.assertNotIn("Yesterday", text)
        os.utime(current, (1, 1))
        self.assertEqual(ticket_readiness.today_evidence(current, now.date()), "")
