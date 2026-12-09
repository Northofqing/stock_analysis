-- 2026-12-09: 让裸代码修复在当日也生效；cache_stock_names 只在 09:25 竞价
-- build 路径建表，午间重启不会触发。这里从已有权威名称列做一次幂等回填。
BEGIN;
CREATE TABLE IF NOT EXISTS stock_name (
    code TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

INSERT OR IGNORE INTO stock_name (code, name, updated_at)
SELECT code, trim(name), strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
  FROM stock_position
 WHERE length(trim(name)) > 0 AND trim(name) <> code;

INSERT OR IGNORE INTO stock_name (code, name, updated_at)
SELECT code, trim(name), strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
  FROM pushed_stocks
 WHERE length(trim(name)) > 0 AND trim(name) <> code;

INSERT OR IGNORE INTO stock_name (code, name, updated_at)
SELECT code, trim(name), strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
  FROM user_position_snapshot_item
 WHERE length(trim(name)) > 0 AND trim(name) <> code;

INSERT OR IGNORE INTO stock_name (code, name, updated_at)
SELECT code, trim(name), strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
  FROM catalyst_watchlist_daily
 WHERE length(trim(name)) > 0 AND trim(name) <> code;
COMMIT;
