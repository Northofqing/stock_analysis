-- Rollback for ticket_phase1_20261205.sql
-- 仅用于副本/回滚演练；生产回滚优先用同日备份。

BEGIN;

DROP TRIGGER IF EXISTS decision_context_immutable;
DROP INDEX IF EXISTS idx_decision_outcome_decision;
DROP TABLE IF EXISTS decision_outcome;
DROP INDEX IF EXISTS idx_stock_position_entry_decision;
DROP INDEX IF EXISTS idx_paper_trade_decision_decision;
DROP INDEX IF EXISTS idx_ticket_decision_output_kind;
DROP TABLE IF EXISTS paper_trade_decision;

ALTER TABLE stock_position DROP COLUMN exit_decision_id;
ALTER TABLE stock_position DROP COLUMN entry_decision_id;

ALTER TABLE ticket_decision DROP COLUMN config_hash;
ALTER TABLE ticket_decision DROP COLUMN context_schema_version;
ALTER TABLE ticket_decision DROP COLUMN sizing_model_version;
ALTER TABLE ticket_decision DROP COLUMN output_kind;
ALTER TABLE ticket_decision DROP COLUMN qty;

COMMIT;
