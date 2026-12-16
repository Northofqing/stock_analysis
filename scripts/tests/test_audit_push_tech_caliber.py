import io
import json
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

from scripts import audit_push_tech_caliber as audit


class PushCaliberTest(unittest.TestCase):
    def daily_report(self, entries, day="2026-12-14"):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root) / day
            directory.mkdir()
            for i, (kind, content) in enumerate(entries):
                (directory / f"{i}_audit_pending.json").write_text(json.dumps({
                    "durable_push_kind": kind, "rendered_content": content,
                }))
            with redirect_stdout(io.StringIO()) as output:
                status = audit.main(["--root", root, "--date", day, "--json", "--check-daily"])
            return status, json.loads(output.getvalue())

    def test_daily_excludes_today_until_evening_and_counts_stale_lines(self):
        status, report = self.daily_report([
            ("AuctionReference", "  量价 正常（2026-12-11 未复权）"),
            ("AnomalyAlert", "  量价 正常（2026-12-09 未复权）｜提案 等待\n  量价 放量下跌（2026-12-09 未复权）"),
            ("EntryTrigger", "  指标: 量价 正常（2026-12-14 未复权）"),
            ("TomorrowWatch", "  日线: 量价 正常（2026-12-14 未复权）"),
            ("TechCard", "量价 正常"),
        ])
        self.assertEqual(status, 1)
        self.assertEqual(report["daily_lines"], 5)
        self.assertEqual([x["kind"] for x in report["violations"]], ["EntryTrigger"])
        self.assertEqual([x["indicator"] for x in report["warnings"]], ["日线滞后"] * 2)

    def test_daily_needs_evidence_and_accepts_last_session_across_closure(self):
        self.assertEqual(self.daily_report([])[0], 1)
        self.assertEqual(self.daily_report([("HoldingPlan", "技术卡另查")])[0], 1)
        for text in ["上一交易日量价 放量上涨", "量价 正常（2026-12-11）", "量价 正常（2026-12-12 未复权）"]:
            self.assertEqual(self.daily_report([("EntryTrigger", text)])[0], 1)
        status, _ = self.daily_report([
            ("PreopenNewsHot", "  日线: 量价 正常（2026-09-30 未复权）"),
        ], day="2026-10-08")
        self.assertEqual(status, 0)

    def test_attached_chinese_and_periods(self):
        text = "站上MA20均线，触发MACD金叉，KDJ超买，skdj转弱，RSI6超买，ATR14为0.3，5 日量比上升"
        self.assertEqual(
            {name for name, _ in audit.find_flags(text)},
            {"MA20", "MACD", "KDJ", "SKDJ", "RSI", "ATR14", "5日量比"},
        )
        self.assertEqual(audit.find_flags("昨日SKDJ死叉"), [("SKDJ", "昨日SKDJ死叉")])
        self.assertEqual(audit.find_flags("看Ma 10均线")[0][0], "MA10")

    def test_only_one_trigger_price_per_breakout(self):
        row = "站上触发位 4.08（现价 4.16）；触发位 3.44"
        self.assertEqual(audit.find_flags(row), [("触发位冲突", row)])
        self.assertFalse(audit.find_flags("站上触发位 4.08（现价 4.16）；提案参考价 3.44"))
        self.assertFalse(audit.find_flags("触发位 4.08\n触发位 3.44"))
        self.assertFalse(audit.find_flags("高于触发位 3.44；触发位 3.44"))

    def test_distinguishes_allowed_text_and_other_identifiers(self):
        self.assertFalse(audit.find_flags("量价 正常（2026-12-11）｜竞价量比 1.2｜量比 2.3"))
        self.assertFalse(audit.find_flags("SMA20 MA200 NOT_MACD RSI60 15日量比"))
        self.assertFalse(audit.find_soft_warnings("量价 正常（2026-12-11）"))

    def test_strict_mode_checks_both_log_formats_and_skips_analysis(self):
        with tempfile.TemporaryDirectory() as root:
            day = Path(root) / "2026-12-14"
            day.mkdir()
            for kind in ["AuctionReference", "HoldingPlan", "TechCard"]:
                (day / f"{kind}_audit_pending.json").write_text(json.dumps({
                    "durable_push_kind": kind, "rendered_content": "今日RSI24走强",
                }))
            (day / "092500.md").write_text("竞价参考价\n量价 量价正常")
            with redirect_stdout(io.StringIO()) as output:
                status = audit.main(["--root", root, "--date", day.name, "--json", "--fail-on-violation"])
            result = json.loads(output.getvalue())
            self.assertEqual(status, 1)
            self.assertEqual(result["main_records"], 3)
            self.assertEqual([v["indicator"] for v in result["violations"]], ["RSI", "RSI"])
            self.assertEqual([v["indicator"] for v in result["warnings"]], ["量价重复"])
