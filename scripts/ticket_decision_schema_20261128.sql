-- 2026-11-28 schema 窗口：ticket_decision 四列
-- 执行前：主库已备份 + integrity_check 通过。
-- 回滚见 ticket_decision_schema_20261128_rollback.sql。
ALTER TABLE ticket_decision ADD COLUMN target_price REAL;
ALTER TABLE ticket_decision ADD COLUMN trail_pct REAL;
ALTER TABLE ticket_decision ADD COLUMN exit_rule TEXT;
ALTER TABLE ticket_decision ADD COLUMN expected_r REAL;
CREATE INDEX IF NOT EXISTS idx_ticket_decision_target ON ticket_decision(code, as_of);
