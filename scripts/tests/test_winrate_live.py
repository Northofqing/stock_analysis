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

    def test_verified_old_lot_closes_then_same_symbol_reopens_and_counts_once(self):
        for i, day, action, qty, amount in [
            (2, "21", "buy", 100, 900), (3, "22", "sell", 200, 2500),
            (4, "23", "buy", 100, 1200), (5, "24", "sell", 100, 1100),
            (6, "25", "buy", 100, 1000),
        ]:
            self.fill(i, "2026-12-"+day, action, qty, amount, "000001")
        self.close_snapshot()
        r = winrate_live.report(self.db, self.settlement())
        self.assertEqual(r["blockers"], [])
        self.assertEqual((r["opened"], r["closed"], r["carry_fills"]), (2,1,2))
        self.assertEqual((r["wins"], r["net_yuan"]), (0,"-110.00"))
        self.assertEqual(r["closed_drawdown_yuan"], "110.00")
        self.assertEqual(r["open_cash_outflow_yuan"], "1005.00")
        self.assertEqual(r["unlinked_entries"], 2)
        self.assertIsNone(r["without_best_entry_day_yuan"])

    def test_drop_best_open_day_and_realization_order_drawdown(self):
        self.fill(2,"2026-12-21","buy",100,1000)
        self.fill(3,"2026-12-22","buy",100,1000,"600003")
        self.fill(4,"2026-12-23","sell",100,1060,"600003")
        self.fill(5,"2026-12-24","sell",100,960)
        self.fill(6,"2026-12-25","buy",100,1000)
        self.fill(7,"2026-12-28","sell",100,990)
        self.close_snapshot()
        r = winrate_live.report(self.db, self.settlement())
        self.assertEqual(r["closed_drawdown_yuan"], "70.00")
        self.assertEqual(r["without_best_entry_day_yuan"], "-70.00")
        self.assertEqual(r["net_yuan"], "-20.00")

    def test_explicit_prior_registration_requires_frozen_batch_and_exact_order(self):
        self.db.executescript("""
            CREATE TABLE pushed_stocks(id,push_time,push_kind,code,push_price,metric_json);
            INSERT INTO pushed_stocks VALUES(8,'2026-12-21 09:26:01','P-02','600002',10,
              '{"auction_round_id":"R1","vol_ratio":7,"price_chg_pct":1}');
        """)
        snapshot = dict(date="2026-12-21", version=2, round_id="R1", rows=[
            dict(code="600002", rank=1, price=10, ratio=7, gap_pct=1, reason="qualified")])
        stamp = "2026-12-21 09:40:00"
        with self.assertRaises(ValueError):
            winrate_live.register(self.db, 8, "order1", dict(snapshot,round_id="R2"),stamp,True)
        winrate_live.register(self.db, 8, "order1", snapshot, stamp, False)
        self.assertFalse(self.db.execute("SELECT 1 FROM sqlite_master WHERE name='winrate_intent'").fetchone())
        winrate_live.register(self.db,8,"order1",snapshot,stamp,True)
        self.fill(2,"2026-12-21","buy",100,1010)
        self.fill(3,"2026-12-22","sell",100,999)
        self.close_snapshot()
        self.assertEqual(winrate_live.report(self.db)["linked_entries"],0)
        self.db.execute("UPDATE trades SET reason='券商成交；委托编号 order1；成交编号 E1' WHERE id=2")
        r = winrate_live.report(self.db,self.settlement())
        self.assertEqual(r["entry_review"][0]["entry_gap_pct"],1.0)
        self.assertEqual(r["wins"],0)
        self.db.execute("UPDATE winrate_intent SET registered_at='2026-12-21 10:00:00'")
        self.assertEqual(winrate_live.report(self.db)["linked_entries"],0)

    def test_shadow_and_live_are_separate_unfilled_is_not_a_loss(self):
        self.db.execute("CREATE TABLE stock_daily(date,code,close,is_suspended,volume)")
        self.db.execute("INSERT INTO stock_daily VALUES('2026-12-22','600002',11,0,100)")
        with TemporaryDirectory() as folder:
            root = Path(folder)
            def arm(name):
                return dict(arm=name, cash=100000, open={}, closed=[],
                            equity=100000, max_drawdown_pct=0)
            state = dict(version="p02-forward-1",day="2026-12-22",round_id=None,
                         decisions={},books=[arm(k) for k in ('A','B','C','A+5','B+5','C+5')],
                         attempts=[],session_count=2)
            state["books"][0].update(closed=[dict(net=10.,stress=5.958,lot=dict(
                entry="2026-12-21T02:00:00Z",shares=100,price=10.,fee=5.),fee=6.,price=10.21)],
                cash=100010,equity=100010)
            (root/"2026-12-21-session.json").write_text(json.dumps(dict(
                version=state["version"], day="2026-12-21", decisions=dict(
                    {"600002":dict(price=10.,arms=dict(B=dict(status="rejected",reason="weak")))}))))
            result = winrate_live.daily(self.db, root, state, ["2026-12-21"])
            self.assertEqual(result["simulation"]["A"]["net_win_pct"],100.)
            self.assertEqual(result["simulation"]["A"]["stress_win_pct"],100.)
            self.assertIsNone(result["simulation"]["B"]["net_win_pct"])
            self.assertIsNone(result["live"]["net_win_pct"])
            self.assertEqual(result["filtered_marks"]["D+1"][0]["gross_pct"],10.)
            self.assertEqual(result["status"],"missing_round")
            state["books"][0]["cash"] = 1
            with self.assertRaises(ValueError):
                winrate_live.daily(self.db, root, state, [])
