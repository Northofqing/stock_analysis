-- 2026-12-09: 按现有数据闭合的持仓成本口径。
-- 4 只完整 FIFO；002131/002421 只能用 12/7 快照 anchor，标 ESTIMATED，
-- 不得用于成本型止损。
PRAGMA busy_timeout = 60000;
BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS position_cost_basis (
  code TEXT PRIMARY KEY,
  as_of TEXT NOT NULL,
  shares INTEGER NOT NULL,
  avg_cost REAL NOT NULL,
  basis_kind TEXT NOT NULL CHECK (basis_kind IN ('FIFO','ANCHOR','DILUTED')),
  confidence TEXT NOT NULL CHECK (confidence IN ('exact','estimated','display_only')),
  source TEXT NOT NULL,
  note TEXT NOT NULL DEFAULT '',
  updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);

INSERT OR REPLACE INTO position_cost_basis(code,as_of,shares,avg_cost,basis_kind,confidence,source,note)
VALUES
 ('001216','2026-12-09T18:30:00+08:00',100,16.5047,'FIFO','exact','fifo_cost_report_20261209','full trade history closes'),
 ('002131','2026-12-09T18:30:00+08:00',1100,4.8564,'ANCHOR','estimated','fifo_cost_report_20261209','anchor 2026-12-07 6800@5.370; full history oversell'),
 ('002421','2026-12-09T18:30:00+08:00',3100,4.7552,'ANCHOR','estimated','fifo_cost_report_20261209','anchor 2026-12-07 100@65.161; full history oversell'),
 ('600396','2026-12-09T18:30:00+08:00',500,9.0551,'FIFO','exact','fifo_cost_report_20261209','full trade history closes'),
 ('600667','2026-12-09T18:30:00+08:00',100,12.0101,'FIFO','exact','fifo_cost_report_20261209','full trade history closes'),
 ('600703','2026-12-09T18:30:00+08:00',100,8.3322,'FIFO','exact','fifo_cost_report_20261209','full trade history closes');
COMMIT;
