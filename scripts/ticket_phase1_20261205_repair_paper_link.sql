-- 一次性修复：撤销 paper_trades.decision_id，改用 paper_trade_decision 侧表。
-- 背景：paper_trades 属于 PaperLedgerV1 冻结源目录，加列会让
-- paper_snapshot_activation 的 source_catalog 校验失败。
-- 只对已经执行过 ticket_phase1_20261205.sql 的生产库使用；新库直接用主迁移脚本。

BEGIN;

DROP INDEX IF EXISTS idx_paper_trades_decision;
ALTER TABLE paper_trades DROP COLUMN decision_id;

CREATE TABLE IF NOT EXISTS paper_trade_decision (
  plan_id TEXT PRIMARY KEY,
  decision_id TEXT NOT NULL,
  linked_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE INDEX IF NOT EXISTS idx_paper_trade_decision_decision
  ON paper_trade_decision(decision_id);

COMMIT;
