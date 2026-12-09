-- 一次性修复：把 paper_trade_decision / decision_outcome 里的短 plan_id
-- 回填成 paper_trades 的 PaperLedger 全前缀 plan_id。
-- 背景：生产者 plan_id 是 `pushed-stock-buy-v1:<id>`，PaperLedger 落库会加
-- `paper:<epoch>:`；侧表若存短 id，无法和 paper_trades JOIN。
-- 只在唯一后缀匹配时更新；多义行保持原样。

BEGIN;

CREATE TEMP TABLE ticket_plan_map AS
SELECT l.plan_id AS old_plan_id, p.plan_id AS new_plan_id
FROM paper_trade_decision l
JOIN paper_trades p ON substr(p.plan_id, -length(l.plan_id)) = l.plan_id
WHERE l.plan_id <> p.plan_id;

UPDATE decision_outcome
SET outcome_id = decision_id || ':paper:' || (
        SELECT substr(new_plan_id, 7) FROM ticket_plan_map
        WHERE old_plan_id = decision_outcome.lot_ref
    ) || ':' || exit_leg,
    lot_ref = (
        SELECT new_plan_id FROM ticket_plan_map
        WHERE old_plan_id = decision_outcome.lot_ref
    )
WHERE lot_ref IN (SELECT old_plan_id FROM ticket_plan_map);

UPDATE paper_trade_decision
SET plan_id = (
    SELECT new_plan_id FROM ticket_plan_map
    WHERE old_plan_id = paper_trade_decision.plan_id
)
WHERE plan_id IN (SELECT old_plan_id FROM ticket_plan_map);

COMMIT;
