-- ticket_outcome_eval（设计稿，未执行）
-- 建表窗口：11-28 周六（D11/D12）。
-- 建议独立 research.sqlite3，不写主库；主库只读。
CREATE TABLE IF NOT EXISTS ticket_outcome_eval (
  decision_id TEXT NOT NULL,
  study_id TEXT NOT NULL,            -- 6.8_confirmatory | rr_trail3_exploratory
  eval_rule_version TEXT NOT NULL,   -- rr_t1_gap_trail3_v1 ...
  data_version TEXT NOT NULL,        -- sha256(窗口 OHLC + data_source)
  decision_rule_version TEXT,        -- ticket_decision.rule_version
  source TEXT, entry_mode TEXT, pre3 TEXT,
  entry REAL, stop REAL, trail_peak REAL,
  exit_kind TEXT, exit_price REAL, exit_date TEXT,
  gross_pct REAL, cost_pct REAL, net_pct REAL,
  window_days INTEGER, complete INTEGER, evaluated_at TEXT,
  PRIMARY KEY (decision_id, study_id, eval_rule_version, data_version)
);
CREATE INDEX IF NOT EXISTS idx_ticket_outcome_eval_study
  ON ticket_outcome_eval(study_id, complete);
