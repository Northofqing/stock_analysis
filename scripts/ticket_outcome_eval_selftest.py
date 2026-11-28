#!/usr/bin/env python3
"""ticket_outcome_eval_fill 的成熟/版本回归（自测，不触碰生产库）。

覆盖：
1. 5 根窗口 -> 1 条 complete；
2. 补第 6 根（窗口外）-> 仍 1 条，data_version 不变；
3. 窗口内一根改停牌 -> 旧结果被删除，0 条，不能留下陈旧 complete。
"""
from __future__ import annotations

import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent


def main() -> int:
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)
        db = base / "main.db"
        research = base / "research.db"
        con = sqlite3.connect(db)
        con.executescript(
            """
            CREATE TABLE ticket_decision (
              decision_id TEXT PRIMARY KEY, code TEXT, as_of TEXT, source TEXT,
              entry_mode TEXT, price_low REAL, price_high REAL, trigger_level REAL,
              abandon REAL, rule_version TEXT, target_price REAL, trail_pct REAL,
              exit_rule TEXT);
            CREATE TABLE stock_daily (
              code TEXT, date TEXT, open REAL, high REAL, low REAL, close REAL,
              volume REAL, pct_chg REAL, is_suspended INTEGER, data_source TEXT);
            """
        )
        con.execute(
            "INSERT INTO ticket_decision VALUES "
            "('td-test','TEST01','2026-11-19','news_catalyst','breakout',10.0,10.5,10.6,9.5,"
            "'ticket_decision_v1',NULL,NULL,NULL)"
        )
        bars = [
            ("2026-11-16", 10, 10.2, 9.8, 10),
            ("2026-11-17", 10, 10.3, 9.9, 10.1),
            ("2026-11-18", 10.1, 10.4, 10, 10.2),
            ("2026-11-19", 10.2, 10.5, 10.1, 10.3),
            ("2026-11-20", 10.3, 10.8, 10.2, 10.7),
            ("2026-11-23", 10.7, 11, 10.6, 10.9),
            ("2026-11-24", 10.9, 11.2, 10.8, 11.1),
            ("2026-11-25", 11.1, 11.3, 11, 11.2),
            ("2026-11-26", 11.2, 11.4, 11.1, 11.3),
        ]
        for date, o, h, l, c in bars:
            con.execute(
                "INSERT INTO stock_daily VALUES (?,?,?,?,?,?,?,?,?,?)",
                ("TEST01", date, o, h, l, c, 1, 1, 0, "fixture"),
            )
        con.commit()
        con.close()

        con = sqlite3.connect(research)
        con.executescript((HERE / "ticket_outcome_eval.sql").read_text(encoding="utf8"))
        con.commit()
        con.close()

        def run() -> tuple[int, int | None, str | None]:
            result = subprocess.run(
                [
                    sys.executable,
                    str(HERE / "ticket_outcome_eval_fill.py"),
                    "--db",
                    str(db),
                    "--research-db",
                    str(research),
                ],
                cwd=HERE,
                capture_output=True,
                text=True,
            )
            assert result.returncode == 0, result.stderr
            con = sqlite3.connect(research)
            rows = con.execute(
                "SELECT COUNT(*), SUM(complete), MIN(data_version) FROM ticket_outcome_eval"
            ).fetchone()
            con.close()
            return rows

        rows, complete, version = run()
        assert (rows, complete) == (1, 1), (rows, complete)
        con = sqlite3.connect(db)
        con.execute(
            "INSERT INTO stock_daily VALUES ('TEST01','2026-11-27',11.3,11.5,11.2,11.4,1,1,0,'fixture')"
        )
        con.commit()
        con.close()
        rows2, complete2, version2 = run()
        assert (rows2, complete2) == (1, 1), (rows2, complete2)
        assert version2 == version, (version, version2)

        # 提案日收盘变动：pre3 会变，data_version 必须跟着变，不能复用旧版本。
        con = sqlite3.connect(db)
        con.execute(
            "UPDATE stock_daily SET close=11.5 WHERE code='TEST01' AND date='2026-11-19'"
        )
        con.commit()
        con.close()
        rows4, complete4, version4 = run()
        assert (rows4, complete4) == (1, 1), (rows4, complete4)
        assert version4 != version, (version, version4)

        # 提案前一根停牌：隔离窗口必须包含 pre3，不能只查前向 bar。
        con = sqlite3.connect(db)
        con.execute(
            "UPDATE stock_daily SET is_suspended=1 WHERE code='TEST01' AND date='2026-11-18'"
        )
        con.commit()
        con.close()
        rows5, complete5, _ = run()
        assert rows5 == 0, (rows5, complete5)

        con = sqlite3.connect(db)
        con.execute(
            "UPDATE stock_daily SET is_suspended=0 WHERE code='TEST01' AND date='2026-11-18'"
        )
        con.execute(
            "UPDATE stock_daily SET is_suspended=1 WHERE code='TEST01' AND date='2026-11-23'"
        )
        con.commit()
        con.close()
        rows3, complete3, _ = run()
        assert rows3 == 0, (rows3, complete3)
    print("ticket_outcome_eval self-test OK")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
