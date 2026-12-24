import csv
import json
import sqlite3
import subprocess
import sys
import unittest
from io import StringIO
from pathlib import Path
from tempfile import TemporaryDirectory


SCRIPTS = Path(__file__).resolve().parents[1]


class BrokerWorkflow(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.path = self.root / "stock_analysis.db"
        self.db = sqlite3.connect(self.path)
        self.addCleanup(self.db.close)
        self.db.executescript("""
            CREATE TABLE user_position_snapshot(id INTEGER PRIMARY KEY,snapshot_id,effective_at,item_count,confirm_empty);
            CREATE TABLE user_position_snapshot_item(snapshot_id,code,quantity);
            CREATE TABLE trades(id INTEGER PRIMARY KEY,code,name,direction,price,shares,amount,reason,
                traded_at,source,snapshot_id,commission_amount,stamp_tax_amount,slippage_amount);
            INSERT INTO user_position_snapshot VALUES(1,'initial','2026-12-18T16:00:00+08:00',1,0);
            INSERT INTO user_position_snapshot VALUES(2,'last','2026-12-23T16:00:00+08:00',1,0);
            INSERT INTO user_position_snapshot_item VALUES('initial','000001',100),('last','000001',100);
            INSERT INTO trades(code,direction,shares,amount,traded_at,source)
            VALUES('600002','buy',100,1000,'2026-12-21 10:00:00','manual_broker'),
                  ('600002','sell',100,1100,'2026-12-22 10:00:00','manual_broker');
        """)

    def cli(self, name, *args, rc=0):
        self.db.commit()
        proc = subprocess.run([sys.executable, "-B", str(SCRIPTS / (name + ".py")),
                               "--db", str(self.path), *args], capture_output=True, text=True)
        self.assertEqual(proc.returncode, rc, proc.stdout + proc.stderr)
        return proc.stdout

    def test_existing_reconcile_has_live_section_even_with_old_inventory_gap(self):
        out = self.cli("broker_ledger_reconcile", rc=1)
        self.assertIn("仍有 1 个代码不一致", out)
        self.assertIn("实盘新仓", out)
        self.assertIn("已平 1", out)
        self.assertIn("待核实交割单", out)
        self.assertNotIn("胜率 0%", out)
        content = self.cli("broker_ledger_reconcile", "--template")
        self.assertEqual(len(list(csv.reader(StringIO(content)))), 3)
        self.assertTrue(content.startswith("trade_id,"))

    def checked(self):
        content = self.cli("broker_ledger_reconcile", "--template")
        rows = list(csv.reader(StringIO(content)))
        path = self.root / "checked.csv"
        with path.open("w", newline="") as f:
            writer = csv.writer(f)
            writer.writerow(rows[0])
            for row in rows[1:]:
                writer.writerow(row if row[-2] else row[:-2] + ["R-" + row[0], "5.20"])
        return str(path)

    def test_statement_preview_commit_and_replay_are_separate_from_trades(self):
        path = self.checked()
        before = list(self.db.execute("SELECT * FROM trades"))
        cmd = ("import_broker_fills", "--statement", path)
        self.assertIn("预览", self.cli(*cmd))
        self.assertIn("待核实交割单", self.cli("broker_ledger_reconcile", rc=1))
        self.assertIn("新增核对 2", self.cli(*cmd, "--apply"))
        self.assertIn("新增核对 0", self.cli(*cmd, "--apply"))
        self.assertEqual(before, list(self.db.execute("SELECT * FROM trades")))
        out = self.cli("broker_ledger_reconcile", rc=1)
        self.assertIn("胜率 100.00%", out)
        self.assertIn("净额 89.60 元", out)
        self.assertEqual(self.cli("broker_ledger_reconcile", "--template"), Path(path).read_text())
        Path(path).write_text(Path(path).read_text().replace("5.20", "0.00"))
        self.cli(*cmd, "--apply", rc=2)
        self.assertIn("净额 89.60 元", self.cli("broker_ledger_reconcile", rc=1))

    def test_ops_keeps_latest_live_progress_out_of_alerts_and_paper_results(self):
        self.db.executescript("""
            CREATE TABLE stock_daily(date,close);
            CREATE TABLE ticket_decision(as_of,proposal_status,entry_mode,context_json,created_at);
            CREATE TABLE ticket_event(event_kind,event_at);
            CREATE TABLE ticket_lifecycle(stage,close_date);
            CREATE TABLE delivery_decisions(state,business_date,push_kind,updated_at);
            CREATE TABLE paper_ledger_event(seq,command_id,payload);
            CREATE TABLE pushed_stocks(id,code,push_kind,push_time,metric_json);
            INSERT INTO pushed_stocks VALUES
              (1,'000001','P-02','2026-12-23 09:25:00','{"vol_ratio":null}'),
              (2,'000001','P-02','2026-12-23 09:25:03','{"vol_ratio":13}'),
              (3,'000002','P-02','2026-12-23 09:26:00','{"vol_ratio":4.5}'),
              (4,'000003','P-02','2026-12-23 09:29:59','{"vol_ratio":5}'),
              (5,'000004','P-02','2026-12-23 09:30:00','{"vol_ratio":7}'),
              (6,'000005','P-02','2026-12-22 09:26:00','{"vol_ratio":5}');
        """)
        out = self.root / "ops.json"
        cmd = ("ticket_ops_check", "--delivery-db", str(self.path), "--log", str(self.root / "log"),
               "--out", str(out), "--notify", "dry-run", "--expect-date", "2026-12-23")
        before = json.loads(self.cli(*cmd, rc=1))
        self.assertEqual(before["live_winrate"]["pending_receipts"], 2)
        self.assertEqual(before["p02_volume"], dict(date="2026-12-23", observations=3, valid=2,
                                                   unavailable=1, valid_pct=66.67, at_least_five=1))
        self.cli("import_broker_fills", "--statement", self.checked(), "--apply")
        after = json.loads(self.cli(*cmd, rc=1))
        self.assertEqual(after["live_winrate"]["net_win_pct"], 100)
        self.assertEqual(after["live_winrate"], json.loads(out.read_text())["live_winrate"])
        for key in ("critical", "warnings", "status", "paper_close", "expectations"):
            self.assertEqual(before[key], after[key])
        self.assertNotIn("胜率", after["notify"].get("message", ""))
        self.assertNotIn("net_yuan", after["live_winrate"])
        self.assertNotIn("R-1", out.read_text())
        self.db.execute("UPDATE trades SET amount=999 WHERE id=1")
        stale = json.loads(self.cli(*cmd, rc=1))
        self.assertIsNone(stale["live_winrate"]["net_win_pct"])
        self.assertEqual(stale["live_winrate"]["status"], "待对账")

    def test_new_fill_invalidates_old_score_until_new_receipts_are_reconciled(self):
        self.cli("import_broker_fills", "--statement", self.checked(), "--apply")
        raw = self.root / "deals.txt"
        raw.write_text("20261223 09:31:00 600003 测试 证券买入 10 100 A 10 100 1000 E1\n"
                       "20261223 10:00:00 600004 测试 证券买入 16 100 B 16 100 1600 E2\n")
        cmd = ("import_broker_fills", "--text-file", str(raw))
        self.assertIn("未写库", self.cli(*cmd))
        self.assertIn("待核对 2 条", self.cli(*cmd, "--apply"))
        self.assertIn("写入 0 笔", self.cli(*cmd, "--apply"))
        out = self.cli("broker_ledger_reconcile", rc=1)
        self.assertIn("持仓数量不符", out)
        self.assertNotIn("胜率 100", out)
        template = self.cli("broker_ledger_reconcile", "--template")
        self.assertIn("R-1,5.20", template)
        self.assertIn("1600.00,,", template)

    def test_inferred_buy_is_only_a_cross_check_at_the_linked_snapshot(self):
        self.db.executescript("""
            INSERT INTO user_position_snapshot VALUES(3,'buyday','2026-12-21T15:10:00+08:00',2,0);
            INSERT INTO user_position_snapshot_item VALUES('buyday','600002',100),('buyday','000001',100);
            INSERT INTO trades(code,direction,shares,amount,traded_at,source,snapshot_id)
               VALUES('600002','buy',100,1005,'2026-12-21 15:10:00','snapshot_inferred','buyday');
        """)
        self.cli("import_broker_fills", "--statement", self.checked(), "--apply")
        r = json.loads(self.cli("winrate_live"))
        self.assertEqual((r["closed"], r["net_yuan"]), (1, "89.60"))
        self.db.execute("UPDATE trades SET shares=200 WHERE source='snapshot_inferred'")
        mismatch = json.loads(self.cli("winrate_live"))
        self.assertIsNone(mismatch["net_win_pct"])
        self.db.execute("UPDATE trades SET shares=100, snapshot_id='last' WHERE source='snapshot_inferred'")
        mismatch = json.loads(self.cli("winrate_live"))
        self.assertIsNone(mismatch["net_win_pct"])

    def test_snapshot_import_reports_progress_only_after_both_rust_imports(self):
        release = SCRIPTS.parent / "target/release"
        if not all((release / f"import_user_{name}").is_file()
                   for name in ("position_snapshot", "account_summary")):
            self.skipTest("需要两个 release 快照导入工具")
        self.path = self.root / "account.db"
        initial = self.root / "init.json"
        initial.write_text(json.dumps(dict(effective_at="2026-12-18T16:00:00+08:00", total_assets=2000,
                                           securities_market_value=1000, available_cash=1000,
                                           position_ratio_pct=50, daily_pnl=0)))
        subprocess.run([str(release / "import_user_account_summary"), "--database", str(self.path),
                        "--summary", str(initial)], check=True, capture_output=True, cwd=self.root)
        account = sqlite3.connect(self.path)
        self.addCleanup(account.close)
        account.execute("INSERT INTO stock_daily(code,date,close) VALUES('000001','2026-12-18',10)")
        account.commit()
        source = self.root / "account.txt"
        source.write_text("可用：1000.00 资产：2000.00\n000001 测试 100 100 100 10 10 1000 0 0\n")
        cmd = ("import_broker_snapshot", "--text-file", str(source))
        self.assertNotIn("实盘新仓", self.cli(*cmd))
        self.assertIn("实盘新仓", self.cli(*cmd, "--apply"))
