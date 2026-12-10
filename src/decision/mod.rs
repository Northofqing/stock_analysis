//! Decision Context — 策略决策引擎。
//!
//! 在 v3 数据层之上做投资决策：排除 → 分档 → 资金验证 → 龙头识别 → 轮动。

pub mod action_fact_snapshot;
pub(crate) mod approved_paper_intent_v1;
pub mod capital_verify;
pub mod decision_decide;
pub mod decision_panel;
pub mod decision_render;
pub mod exclusion;
pub mod holding_plan; // v12 PR4-4.1
pub mod intraday_monitor; // v16.3 Commit 3: 盘中监控 + 盘后整盘 (R4+R5)
                          // v16.4 #3: Decision Engine 3 子层 (FeatureBuilder + ScoreCalculator + DecisionPolicy)
pub(crate) mod candidate_scope_observation_v1;
pub mod layers;
pub mod leader;
pub mod live_plan; // v12 PR4-4.2
pub mod pre_trade_filter; // v12 PR2-2.3
pub(crate) mod pushed_candidate_scope_v1;
pub mod rotation;
pub mod sector_score;
pub mod t0_advisor; // v12 MVP2-2.1
pub mod ticket_paper_execution;
pub mod trading_fact_denial;

mod investment_decision_codec_v1;
pub(crate) mod investment_decision_v1;
