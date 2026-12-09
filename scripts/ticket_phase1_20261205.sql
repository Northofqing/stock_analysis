-- Ticket 决策主脊 Phase 1（目标：2026-12-05 周六窗口）
-- 只做最小 schema：决策合同列、outcome、paper/持仓回链、context 不可变。
-- 不建 OMS / decision_order / position_lot / decision_input_snapshot。

BEGIN;

ALTER TABLE ticket_decision ADD COLUMN qty INTEGER;
ALTER TABLE ticket_decision ADD COLUMN output_kind TEXT NOT NULL DEFAULT 'reference';
ALTER TABLE ticket_decision ADD COLUMN sizing_model_version TEXT;
ALTER TABLE ticket_decision ADD COLUMN context_schema_version INTEGER NOT NULL DEFAULT 1;
ALTER TABLE ticket_decision ADD COLUMN config_hash TEXT;

ALTER TABLE stock_position ADD COLUMN entry_decision_id TEXT;
ALTER TABLE stock_position ADD COLUMN exit_decision_id TEXT;

-- paper_trades 是 PaperLedgerV1 冻结源目录的一部分，不能加列。
-- 回链放独立侧表，避免改变 paper_trades 的 sqlite_master SQL。
CREATE TABLE IF NOT EXISTS paper_trade_decision (
  plan_id TEXT PRIMARY KEY,
  decision_id TEXT NOT NULL,
  linked_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE INDEX IF NOT EXISTS idx_paper_trade_decision_decision
  ON paper_trade_decision(decision_id);

CREATE INDEX IF NOT EXISTS idx_ticket_decision_output_kind
  ON ticket_decision(output_kind, proposal_status);
CREATE INDEX IF NOT EXISTS idx_stock_position_entry_decision
  ON stock_position(entry_decision_id);

CREATE TABLE IF NOT EXISTS decision_outcome (
  outcome_id TEXT PRIMARY KEY,
  decision_id TEXT NOT NULL,
  source TEXT NOT NULL CHECK (source IN ('real','paper','calibration')),
  lot_ref TEXT,
  exit_leg INTEGER NOT NULL DEFAULT 1,
  filled_qty INTEGER NOT NULL DEFAULT 0,
  avg_entry REAL,
  exit_kind TEXT,
  exit_price REAL,
  exit_at TIMESTAMP,
  gross_pct REAL,
  net_pct REAL,
  fees REAL,
  mfe_pct REAL,
  mae_pct REAL,
  holding_days INTEGER,
  opportunity_cost_pct REAL,
  no_fill_reason TEXT,
  evaluated_at TIMESTAMP,
  data_version TEXT,
  UNIQUE (decision_id, source, lot_ref, exit_leg)
);
CREATE INDEX IF NOT EXISTS idx_decision_outcome_decision
  ON decision_outcome(decision_id, source);
ALTER TABLE decision_outcome ADD COLUMN observed_fill_price REAL;
ALTER TABLE decision_outcome ADD COLUMN modeled_slippage REAL;
ALTER TABLE decision_outcome ADD COLUMN cost_model_version TEXT;

-- context_json 写后不可改；修正走 supersedes 新 decision。
CREATE TRIGGER IF NOT EXISTS decision_context_immutable
BEFORE UPDATE OF context_json ON ticket_decision
WHEN OLD.context_json IS NOT NEW.context_json
BEGIN
  SELECT RAISE(ABORT, 'context_json immutable');
END;

COMMIT;
