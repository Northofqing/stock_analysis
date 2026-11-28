-- 2026-11-28 回滚：只撤索引，不恢复被去重的 2 行事件。
-- 需要恢复行时用 data/backup/ticket_event-20261128-pre-dedupe.sql（CREATE TABLE 版 dump）。
DROP INDEX IF EXISTS idx_ticket_event_occurrence_unique;
