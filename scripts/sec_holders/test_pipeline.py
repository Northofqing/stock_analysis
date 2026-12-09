#!/usr/bin/env python3
"""8 期社保面板/策略的自动校验（research pipeline acceptance tests）。

运行：
  python3 -m unittest discover -s scripts/sec_holders -p 'test_*.py' -v
"""
from __future__ import annotations

import csv
import json
import sqlite3
import statistics
import sys
import tempfile
import unittest
from pathlib import Path
from datetime import date

sys.path.insert(0, str(Path(__file__).resolve().parent))
import after_close_job as job  # noqa: E402

RAW = Path("data/sec_holders/raw")
PANEL = Path("data/sec_holders/sec_holders_panel.sqlite")
STATS = Path("data/sec_holders/panel_event_stats.csv")
CAL = Path("data/sec_holders/calendar_backtest.csv")
EVT = Path("data/sec_holders/event_time_index.csv")
DATES = ["2021-12-31", "2022-03-31", "2022-06-30", "2022-09-30",
         "2022-12-31", "2023-03-31", "2023-06-30", "2023-09-30",
         "2023-12-31", "2024-03-31", "2024-06-30", "2024-09-30",
         "2024-12-31", "2025-03-31", "2025-06-30", "2025-09-30",
         "2025-12-31", "2026-03-31", "2026-06-30", "2026-09-30"]


class PanelIntegrityTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.con = sqlite3.connect(f"file:{PANEL}?mode=ro", uri=True)

    @classmethod
    def tearDownClass(cls):
        cls.con.close()

    def test_detail_rows_equal_hould_sum(self):
        for date in DATES:
            rows = []
            for p in sorted((RAW / "list" / date).glob("page-*.json")):
                rows += json.loads(p.read_text()).get("data") or []
            hould = sum(int(r.get("HOULD_NUM") or 0) for r in rows)
            detail = 0
            for p in sorted((RAW / "detail" / date).glob("*.json")):
                d = json.loads(p.read_text())
                if isinstance(d, dict):
                    detail += len(d.get("data") or [])
            self.assertEqual(detail, hould, f"{date}: detail={detail} hould={hould}")

    def test_no_duplicate_events(self):
        bad = self.con.execute(
            "select report_date,code,holder_code,count(*) c from holder_event "
            "group by report_date,code,holder_code having c>1"
        ).fetchall()
        self.assertEqual(bad, [])

    def test_event_count(self):
        n = self.con.execute("select count(*) from holder_event").fetchone()[0]
        self.assertEqual(n, 18449)

    def test_no_lookahead(self):
        bad = self.con.execute(
            "select count(*) from holder_event where report_date <= prev_report_date"
        ).fetchone()[0]
        self.assertEqual(bad, 0)

    def test_industry_coverage(self):
        n = self.con.execute("select count(*) from industry_map").fetchone()[0]
        self.assertEqual(n, 2087)

    def test_top10_coverage(self):
        for date in DATES:
            n = len(list((RAW / "top10" / date).glob("*.json")))
            self.assertEqual(n, 2087, f"{date}: top10={n}")


class SignalRegressionTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        with STATS.open(encoding="utf-8-sig") as f:
            cls.rows = list(csv.DictReader(f))

    def get(self, signal, h):
        for r in self.rows:
            if r["signal"] == signal and int(r["horizon"]) == h:
                return r
        self.fail(f"missing {signal} h={h}")

    def test_multi_new_counts(self):
        self.assertEqual(int(self.get("multi_new", 10)["n"]), 135)
        self.assertEqual(int(self.get("multi_new_genuine", 10)["n"]), 91)
        self.assertEqual(int(self.get("multi_new_rank", 10)["n"]), 17)

    def test_multi_new_edge(self):
        g = self.get("multi_new_genuine", 10)
        self.assertGreater(float(g["abn_mean"]), 0)
        self.assertGreater(float(g["t_cluster"]), 2.0)

    def test_inc_not_signal(self):
        r = self.get("multi_inc", 10)
        self.assertLess(float(r["t_cluster"]), 1.0)


class BenchmarkRegressionTest(unittest.TestCase):
    """锁定 No-Go 结论：long-only 跑不赢中证 500。数据变好/变坏都必须先改验收文档。"""

    def test_calendar_long_only_underperforms_csi500(self):
        with CAL.open(encoding="utf-8-sig") as f:
            rows = list(csv.DictReader(f))
        for h in ("5", "10"):
            xs = [float(r["excess500"]) for r in rows
                  if r["signal"] == "multi_new_genuine" and r["h"] == h and r["excess500"] != ""]
            self.assertTrue(xs)
            self.assertLess(statistics.mean(xs), 0.0, f"h={h} calendar excess500 turned positive")

    def test_event_time_long_only_weak(self):
        with EVT.open(encoding="utf-8-sig") as f:
            rows = list(csv.DictReader(f))
        for h in ("5", "10"):
            xs = [r for r in rows if r["genuine"] == "True" and r["h"] == h]
            self.assertTrue(xs)
            ex = [float(r["excess500"]) for r in xs]
            hit = sum(1 for x in ex if x > 0) / len(ex)
            self.assertLess(statistics.mean(ex), 0.02, f"h={h} event-time excess500 too high")
            self.assertLess(hit, 0.55, f"h={h} event-time hit too high")


class JobLogicTest(unittest.TestCase):
    def test_auto_report_date_after_deadline(self):
        self.assertEqual(job.auto_report_date(date(2027, 5, 4)), "2027-03-31")
        self.assertEqual(job.auto_report_date(date(2027, 9, 1)), "2027-06-30")
        self.assertEqual(job.auto_report_date(date(2027, 11, 3)), "2027-09-30")
        self.assertIsNone(job.auto_report_date(date(2027, 12, 7)))

    def test_revision_detects_composition_change_without_total_change(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "panel.sqlite"
            con = sqlite3.connect(path)
            con.execute(
                "create table institutional_holdings(report_date text, code text, rank int,"
                " holder_name text, holder_type text, holder_type_rule_version text, shares real,"
                " free_float_ratio real, notice_date text, revision text, name text, provider text)")
            rows = [
                ("2026-09-30", "600031", 5, "组合A", "social", "v1", 100.0, 0.1, "2026-10-30", "r1", "三一重工", "Eastmoney"),
                ("2026-09-30", "600031", 6, "组合B", "social", "v1", 100.0, 0.1, "2026-10-30", "r1", "三一重工", "Eastmoney"),
            ]
            con.executemany("insert into institutional_holdings values (?,?,?,?,?,?,?,?,?,?,?,?)", rows)
            con.commit(); con.close()
            old = job.PANEL
            job.PANEL = path
            try:
                first = job.revision("2026-09-30")
                con = sqlite3.connect(path)
                con.execute("update institutional_holdings set holder_name='组合C' where holder_name='组合A'")
                con.commit(); con.close()
                second = job.revision("2026-09-30")
                con = sqlite3.connect(path)
                con.execute("update institutional_holdings set name='三一重工X'")
                con.commit(); con.close()
                third = job.revision("2026-09-30")
            finally:
                job.PANEL = old
            self.assertNotEqual(first, second)
            self.assertNotEqual(second, third)


if __name__ == "__main__":
    unittest.main()
