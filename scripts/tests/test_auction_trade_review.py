"""模拟账本分组回归。费用和价格用整数微元。"""
import datetime as dt
import json
import sqlite3
import tempfile
import unittest
from pathlib import Path

from scripts.auction_trade_review import paired, review_trades, summary


class TradeReview(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.db = sqlite3.connect(":memory:")
        self.addCleanup(self.db.close)
        self.db.executescript("""
            CREATE TABLE paper_ledger_account(account_id,epoch_id,money_model);
            INSERT INTO paper_ledger_account VALUES ('a','epoch','micro-cny-half-up-v1');
            CREATE TABLE paper_ledger_event(account_id,seq,command_id,business_plan_id,
                is_terminal,payload,paper_trade_id);
            CREATE TABLE paper_trades(id,plan_id,code,direction,status,quantity,fill_price);
            CREATE TABLE pushed_stocks(id,code,push_time,push_kind,push_price,metric_json);
        """)
        self.day = dt.date(2026, 12, 11)
        self.exit = dt.date(2026, 12, 14)
        self.plan = "paper:epoch:pushed-stock-buy-v1:10"
        self.metrics = dict(vol_ratio=12.0, price_chg_pct=1.0, auction_round_id="r")
        self.db.execute("INSERT INTO pushed_stocks VALUES(10,'A','2026-12-11 09:26:10','P-02',10,?)",
                        (json.dumps(self.metrics),))
        self.row = dict(code="A", batch_id="b", ratio=12, rank=1, price=10, gap_pct=1.0,
                        trend="pass", ma20=8, ma60=10, selected=True, reason="qualified")
        self.snap = dict(version=2, date=str(self.day), round_id="r", verified_empty=False,
                         frozen_at="2026-12-11T01:26:02Z", received_at="2026-12-11T01:26:01Z",
                         parts=[dict(requested=["A"], batch_id="b", verified_empty=False,
                                     received_at="2026-12-11T01:26:01Z",observed_at="2026-12-11T01:26:00Z")],
                         requested=["A"], top2=["A"], trend_top2=["A"], rows=[self.row])
        self.lot = dict(lot_id="fill:buy", code="A", basis_price=10_000_000, quantity=100,
                        buy_fee_remaining=5_000_000, acquired_on=str(self.day), sellable_from=str(self.exit))

    def add(self, seq, status="Filled", buy=True, price=10, changes=None, quantity=100):
        filled = status == "Filled"
        fees = 5_000_000 if filled else 0
        cost = price * quantity * 1_000_000
        cash = ((-cost if buy else cost) - fees) if filled else 0
        stamp = f"{self.day if buy else self.exit}T01:3{seq}:00Z"
        plan = self.plan if buy else "sale" + str(seq)
        direction = "buy" if buy else "sell"
        if changes is None:
            changes = [dict(before=None, after=self.lot) if buy else dict(before=self.lot, after=None)]
        order = dict(plan_id=plan, code="A", direction=direction, status=status,
                     quote_price=price * 1_000_000, quote_observed_at=stamp, occurred_at=stamp,
                     decision_basis="VolumeSurge | v1" if buy else "BR-234四大铁律卖出:ATR动态止损",
                     cash_delta=cash, quantity=quantity, commission=fees, stamp=0,
                     lot_changes=changes if filled else [], paper_trade_id=seq if filled else None,
                     realized_delta=0 if buy else cash - quantity * 10_050_000)
        self.db.execute("INSERT INTO paper_ledger_event VALUES('a',?,?,?,?,?,?)",
                        (seq, "buy" if buy and filled else str(seq), plan, status != "Rejected",
                         json.dumps(dict(Order=order)),order["paper_trade_id"]))
        if filled:
            self.db.execute("INSERT INTO paper_trades VALUES(?,?,'A',?,'Filled',?,?)",
                            (seq, plan, direction, quantity, price))

    def run_report(self, cutoff=None):
        (self.root / f"{self.day}.json").write_text(json.dumps(self.snap))
        return review_trades(self.db, self.root, self.day, self.day, cutoff or self.exit)

    def test_rejection_freezes_first_quote_before_later_fill_and_sale(self):
        self.add(1, "Rejected", price=9)
        self.add(2)
        self.add(3, buy=False, price=11)
        report = self.run_report()
        self.assertEqual(report["attempts"], {"Rejected": 1, "Filled": 1})
        self.assertEqual(report["groups"]["A"]["closed"], 1)
        self.assertEqual(report["groups"]["B"]["closed"], 0)
        self.assertEqual(report["groups"]["blocked"]["net_yuan"], 90)
        self.assertEqual(report["groups"]["top2"]["stress_net_yuan"], 85.8)
        self.assertEqual(report["groups"]["all"]["wins"], 1)
        waiting = self.run_report(self.day)["groups"]["all"]
        self.assertEqual(waiting["open"], 1)
        self.assertEqual(waiting["possible_win_pct"], [0, 100])

    def test_one_day_concentration_and_pending_lots_stay_visible(self):
        lots = [dict(day=day, net=net, turnover=5_000_000_000, remaining=remaining)
                for day, net, remaining in [(self.day,-10_000_000,0), (self.day,-5_000_000,0),
                                             (self.exit,12_000_000,0),(self.exit,-1_000_000_000,100)]]
        g = summary(lots)
        self.assertEqual(g["entry_days"], 2)
        self.assertEqual(g["net_without_best_day_yuan"], -15)
        self.assertEqual(g["net_without_worst_day_yuan"], 12)
        self.assertEqual(g["possible_win_pct"], [25, 50])
        self.assertIsNone(summary(lots[:2])["net_without_worst_day_yuan"])

    def test_paired_returns_weight_days_not_trade_counts_or_budget(self):
        def lot(day, cost, net, open_qty=0):
            return dict(day=day, debit=cost, net=net, remaining=open_qty)
        left = [lot(self.day, 200, 10), lot(self.exit, 100, -10), lot(self.exit, 200, -20)]
        right = [lot(self.day, 100, 1), lot(self.exit, 200, 0)]
        result = paired(left, right)
        self.assertEqual(result["days"], 2)
        self.assertEqual(result["mean_difference_pp"], -3.0)
        self.assertEqual(result["without_best_day_pp"], -10.0)
        right.append(lot(self.day, 100, 0, 100))
        self.assertEqual(paired(left, right)["mean_difference_pp"], -10)
        self.assertIsNone(paired(left, [])["mean_difference_pp"])

    def test_stale_quote_or_late_frozen_list_cannot_join_B(self):
        self.add(1)
        self.db.execute("""UPDATE paper_ledger_event SET payload=json_set(payload,
                        '$.Order.quote_observed_at','2026-12-11T01:30:50Z')""")
        self.assertEqual(self.run_report()["excluded"], {"quote_unavailable": 1})
        self.snap["frozen_at"] = "2026-12-11T01:30:00Z"
        with self.assertRaises(ValueError):
            self.run_report()

    def test_unrelated_lot_in_same_sale_does_not_join_the_strategy(self):
        self.add(1)
        other = dict(self.lot, lot_id="other")
        self.add(2, buy=False, quantity=200, price=11, changes=[
            dict(before=other, after=None),dict(before=self.lot, after=None)])
        g = self.run_report()["groups"]["top2_pass"]
        self.assertEqual((g["bought"], g["net_yuan"]), (1, 92.5))

    def test_repeated_plan_cannot_use_other_code_to_pass(self):
        self.add(1, "Rejected", price=11)
        self.db.execute("""UPDATE paper_ledger_event SET payload=json_set(payload,'$.Order.code','X')""")
        self.add(2)
        with self.assertRaises(ValueError):
            self.run_report()

    def test_partial_sale_is_open_and_fees_can_turn_flat_into_loss(self):
        self.add(1)
        half = dict(self.lot, quantity=50, buy_fee_remaining=2_500_000)
        self.add(2, buy=False, quantity=50, changes=[dict(before=self.lot,after=half)])
        group = self.run_report()["groups"]["all"]
        self.assertEqual((group["open"], group["closed"], group["open_shares"]), (1, 0, 50))
        self.assertIsNone(group["net_win_pct"])
        self.add(3, buy=False, quantity=50, changes=[dict(before=half,after=None)])
        group = self.run_report()["groups"]["B"]
        self.assertEqual((group["net_yuan"], group["wins"], group["closed"]), (-15, 0, 1))

    def test_unmatched_round_never_removes_a_loss_from_the_ledger(self):
        self.add(1)
        self.add(2, buy=False, price=9)
        self.snap["round_id"] = "replacement"
        result = self.run_report()
        self.assertEqual(result["groups"]["A"]["closed"], 0)
        self.assertEqual(result["groups"]["all"]["net_yuan"], -110)
        self.assertEqual(result["excluded"], {"round_mismatch": 1})

    def test_no_fill_is_not_a_loss_and_mixed_accounts_are_not_pooled(self):
        self.add(1, "NotFilled")
        result = self.run_report()
        self.assertEqual(result["attempts"], {"NotFilled": 1})
        self.assertIsNone(result["groups"]["all"]["net_win_pct"])
        self.db.execute("INSERT INTO paper_ledger_account SELECT 'b',epoch_id,money_model FROM paper_ledger_account")
        with self.assertRaises(ValueError):
            self.run_report()

    def test_mismatched_trade_or_amount_fails_loudly(self):
        self.add(1)
        self.db.execute("UPDATE paper_trades SET code='X'")
        with self.assertRaises(ValueError):
            self.run_report()
        self.db.execute("UPDATE paper_trades SET code='A'")
        self.add(2, buy=False, price=9)
        self.db.execute("""UPDATE paper_ledger_event SET payload=json_set(payload,
                        '$.Order.realized_delta',0) WHERE seq=2""")
        with self.assertRaises(ValueError):
            self.run_report()
