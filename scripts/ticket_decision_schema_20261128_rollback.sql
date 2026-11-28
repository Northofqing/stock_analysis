-- 2026-11-28 schema 窗口：回滚 ticket_decision 四列
-- 仅在四列没有生产写入时使用；先备份当前库。
DROP INDEX IF EXISTS idx_ticket_decision_target;
ALTER TABLE ticket_decision DROP COLUMN target_price;
ALTER TABLE ticket_decision DROP COLUMN trail_pct;
ALTER TABLE ticket_decision DROP COLUMN exit_rule;
ALTER TABLE ticket_decision DROP COLUMN expected_r;
