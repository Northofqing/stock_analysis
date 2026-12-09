-- Phase 2 outcome 成本列回滚（2026-12-07）。
BEGIN;

ALTER TABLE decision_outcome DROP COLUMN cost_model_version;
ALTER TABLE decision_outcome DROP COLUMN modeled_slippage;
ALTER TABLE decision_outcome DROP COLUMN observed_fill_price;

COMMIT;
