-- Phase 2 outcome 成本/成交证据列（2026-12-07）。
-- 生产 decision_outcome 目前 0 行；只加列，不改数据行。
-- 盘中不执行；收盘后备份并确认 decision_outcome 行数不变再跑。

BEGIN;

ALTER TABLE decision_outcome ADD COLUMN observed_fill_price REAL;
ALTER TABLE decision_outcome ADD COLUMN modeled_slippage REAL;
ALTER TABLE decision_outcome ADD COLUMN cost_model_version TEXT;

COMMIT;
