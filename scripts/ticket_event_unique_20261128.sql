-- 2026-11-28 D10：ticket_event occurrence_identity 部分唯一索引
-- 执行前已把 ticket_event 全表 dump 到
--   data/backup/ticket_event-20261128-pre-dedupe.sql
-- 去重保留每组 (ticket_id,event_kind,occurrence_identity) 的最新一行（最大 id），
-- 因为重算后的 evidence_bundle 以最新 summary 为准。
BEGIN IMMEDIATE;

DELETE FROM ticket_event
 WHERE occurrence_identity IS NOT NULL
   AND id NOT IN (
       SELECT MAX(id) FROM ticket_event
        WHERE occurrence_identity IS NOT NULL
        GROUP BY ticket_id, event_kind, occurrence_identity
   );

CREATE UNIQUE INDEX IF NOT EXISTS idx_ticket_event_occurrence_unique
    ON ticket_event(ticket_id, event_kind, occurrence_identity)
 WHERE occurrence_identity IS NOT NULL;

COMMIT;
