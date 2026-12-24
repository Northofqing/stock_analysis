import csv
import json
import sqlite3
import unittest
from contextlib import redirect_stdout
from datetime import date, timedelta
from io import StringIO
from pathlib import Path
from tempfile import TemporaryDirectory

from scripts import winrate_live


class ForwardAccount(unittest.TestCase):
    def setUp(self):
        self.db = sqlite3.connect(":memory:")
        self.addCleanup(self.db.close)
        self.db.row_factory = sqlite3.Row
        self.db.executescript("""
            CREATE TABLE user_position_snapshot(snapshot_id,effective_at,item_count,confirm_empty);
            CREATE TABLE user_position_snapshot_item(snapshot_id,code,quantity);
            CREATE TABLE trades(id,code,direction,shares,amount,traded_at,source,reason,snapshot_id);
            INSERT INTO user_position_snapshot VALUES('old','2026-12-18T16:00:00+08:00',1,0);
            INSERT INTO user_position_snapshot_item VALUES('old','000001',100);
            INSERT INTO trades VALUES(1,'000001','buy',100,1000,'2026-12-18 09:35:00','manual_broker','',NULL);
        """)

    def fill(self, i, day, side, qty, amount, code="600002", source="manual_broker"):
        self.db.execute("INSERT INTO trades VALUES(?,?,?,?,?,?,?,'',NULL)",
                        (i, code, side, qty, amount, day + " 10:00:00", source))

    def settlement(self):
        template = StringIO()
        winrate_live.template(self.db, template)
        records = list(csv.reader(StringIO(template.getvalue())))
        filled = StringIO()
        writer = csv.writer(filled)
        writer.writerow(records[0])
        for row in records[1:]:
            self.assertEqual(row[-2:], ["", ""])
            writer.writerow(row[:-2] + ["receipt-" + row[0], "5.00"])
        filled.seek(0)
        return filled

    def close_snapshot(self):
        self.db.execute("INSERT INTO user_position_snapshot VALUES('end','2027-12-31T16:00:00+08:00',1,0)")
        self.db.execute("INSERT INTO user_position_snapshot_item VALUES('end','000001',100)")

    def test_new_sample_starts_empty_and_old_lot_cannot_score(self):
        empty = winrate_live.report(self.db)
        self.assertEqual(empty["opened"], 0)
        self.assertIsNone(empty["net_win_pct"])
        self.fill(2, "2026-12-21", "sell", 100, 1500, code="000001")
        self.fill(3, "2026-12-21", "buy", 200, 2000)
        self.fill(4, "2026-12-22", "sell", 100, 1100)
        r = winrate_live.report(self.db)
        self.assertEqual((r["opened"], r["closed"], r["open"]), (1, 0, 1))
        self.assertEqual(r["carry_fills"], 1)
        self.assertIsNone(r["net_win_pct"])

    def test_split_fills_fee_break_even_and_new_cycle(self):
        self.fill(2, "2026-12-21", "buy", 200, 2000)
        self.fill(3, "2026-12-22", "sell", 100, 1100)
        self.fill(4, "2026-12-23", "sell", 100, 915)
        self.fill(5, "2026-12-24", "buy", 100, 1000)
        self.fill(6, "2026-12-25", "sell", 100, 1011)
        self.close_snapshot()
        self.assertIsNone(winrate_live.report(self.db)["net_win_pct"])
        r = winrate_live.report(self.db, self.settlement())
        self.assertEqual((r["opened"], r["closed"], r["open"]), (2, 2, 0))
        self.assertEqual((r["net_win_pct"], r["net_yuan"], r["stress_win_pct"]), (50, "1.00", 0))
        self.assertEqual(r["wins_needed"], 79)
        self.assertEqual(r["remaining_nonwins"], 19)
        self.assertEqual(r["required_win_pct"], 80.61)

    def test_first_hundred_are_fixed_at_open_and_a_high_win_rate_can_lose_money(self):
        days = [date(2026, 12, 21) + timedelta(days=i) for i in range(155)]
        days = [d.isoformat() for d in days if d.weekday() < 5]
        for i in range(101):
            code = str(600100+i)
            self.fill(2*i+2, days[i], "buy", 100, 1000, code)
            if i:
                self.fill(2*i+3, days[i+1], "sell", 100, 1020 if i<=80 or i==100 else 900, code)
        self.close_snapshot()
        self.db.execute("UPDATE user_position_snapshot SET item_count=2 WHERE snapshot_id='end'")
        self.db.execute("INSERT INTO user_position_snapshot_item VALUES('end','600100',100)")
        r = winrate_live.report(self.db, self.settlement())
        self.assertEqual((r["opened"], r["closed"], r["open"], r["later_opened"]), (100, 99, 1, 1))
        self.assertEqual(r["status"], "样本未完成")
        self.fill(204, days[103], "sell", 100, 900, "600100")
        self.db.execute("UPDATE user_position_snapshot SET item_count=1 WHERE snapshot_id='end'")
        self.db.execute("DELETE FROM user_position_snapshot_item WHERE code='600100'")
        r = winrate_live.report(self.db, self.settlement())
        self.assertEqual((r["wins"], r["net_yuan"], r["net_win_pct"]), (80, "-1400.00", 80))
        self.assertEqual(r["status"], "胜率达标但净额未过关")

    def test_newer_holdings_must_agree_and_estimates_cannot_be_substituted(self):
        self.fill(2, "2026-12-21", "buy", 100, 1000)
        self.fill(3, "2026-12-22", "sell", 100, 1100)
        r = winrate_live.report(self.db, self.settlement())
        self.assertIsNone(r["net_win_pct"])
        self.assertIn("期末持仓快照滞后", r["blockers"])
        self.close_snapshot()
        self.db.execute("UPDATE user_position_snapshot_item SET quantity=200 WHERE snapshot_id='end'")
        r = winrate_live.report(self.db, self.settlement())
        self.assertIsNone(r["net_win_pct"])
        self.assertIn("持仓数量不符", r["blockers"])
        self.db.execute("UPDATE user_position_snapshot_item SET quantity=100 WHERE snapshot_id='end'")
        self.fill(4, "2026-12-23", "buy", 100, 1000, source="snapshot_inferred")
        r = winrate_live.report(self.db, self.settlement())
        self.assertIn("存在待核实的其他来源流水", r["blockers"])
        self.assertIsNone(r["net_win_pct"])

    def test_old_position_addition_and_activity_after_opening_snapshot_need_review(self):
        self.fill(2, "2026-12-21", "buy", 100, 1000, code="000001")
        self.fill(3, "2026-12-22", "sell", 200, 2100, code="000001")
        r = winrate_live.report(self.db)
        self.assertEqual(r["opened"], 0)
        self.assertIn("期初仓位有新增买入", r["blockers"])
        self.fill(4, "2026-12-19", "buy", 100, 1000)
        self.assertIn("期初快照后还有窗口前成交", winrate_live.report(self.db)["blockers"])

    def test_cli_reads_a_complete_statement_and_rejects_duplicate_or_missing_receipts(self):
        self.fill(2, "2026-12-21", "buy", 100, 1000)
        self.fill(3, "2026-12-22", "sell", 100, 1100)
        self.close_snapshot()
        raw = self.settlement().getvalue()
        for bad in (raw.replace("receipt-3", "receipt-2"), raw.replace("5.00", ""),
                    raw.replace("1100.00", "1200.00"), raw.rsplit("\r\n", 2)[0]):
            with self.assertRaises(ValueError):
                winrate_live.report(self.db, StringIO(bad))
        with TemporaryDirectory() as folder:
            db_file = Path(folder) / "audit.db"
            dest = sqlite3.connect(db_file)
            self.db.commit()
            self.db.backup(dest)
            dest.close()
            statement = Path(folder) / "check.csv"
            statement.write_text(raw)
            with redirect_stdout(StringIO()) as out:
                winrate_live.main(["--db", str(db_file), "--statement", str(statement)])
            self.assertEqual(json.loads(out.getvalue())["net_yuan"], "90.00")

    def test_unimported_change_in_holdings_is_not_a_quiet_day(self):
        self.close_snapshot()
        self.db.execute("UPDATE user_position_snapshot_item SET quantity=200 WHERE snapshot_id='end'")
        self.assertIn("持仓数量不符", winrate_live.report(self.db)["blockers"])

    def test_progress_reports_required_rate_and_worst_loss_instead_of_resetting(self):
        for i in range(22):
            code = str(600200+i)
            self.fill(2*i+2, "2026-12-21", "buy", 100, 1000, code)
            self.fill(2*i+3, "2026-12-22", "sell", 100, 1020 if i == 0 else 990, code)
        self.close_snapshot()
        r = winrate_live.report(self.db, self.settlement())
        self.assertEqual(r["status"], "本组已无法达到80%")
        self.assertIsNone(r["required_win_pct"])
        self.assertEqual(r["worst_net_yuan"], "-20.00")
        self.assertEqual(r["avg_win_yuan"], "10.00")
        self.assertEqual(r["avg_loss_yuan"], "-20.00")
        self.assertEqual(r["entry_days"], 1)
