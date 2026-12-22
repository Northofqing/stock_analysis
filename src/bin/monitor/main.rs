//! Registered business rules: BR-043, BR-045, BR-047, BR-049, BR-051, BR-063, BR-071, BR-074, BR-077, BR-078, BR-082, BR-083, BR-136, BR-140, BR-190, BR-192, BR-196, BR-211, BR-212, BR-213.
//! 实盘监控模式入口。

//!

//! 用法：

//!   cargo run --bin monitor             # 正常监控（等交易日+交易时段）

//!   cargo run --bin monitor -- --test   # 隔离 E2E + 完整模板飞书验收
//!
//!   cargo run --bin monitor -- --test --push-dry-run # 完整模板只渲染/落审计，不外发

//!

//! 依赖 .env 中 MONITOR_ENABLED=true

#![allow(
    clippy::empty_line_after_doc_comments,
    reason = "legacy monitor sections use spaced narrative comments; this style does not change executable behavior"
)]

use once_cell::sync::Lazy;

use serde::{Deserialize, Serialize};

use std::io::Write;

use std::sync::atomic::AtomicBool;

#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};

use stock_analysis::calendar::{self, current_session, is_market_active, MarketSession};

use stock_analysis::app::chain_schedule::{
    run_scheduled_chain_analysis, ChainPhase, ChainScheduleOutcome, ChainScheduleStore,
};
use stock_analysis::push_foundation::{
    observe_chain_post_close_shadow, observe_chain_preopen_shadow,
};

use stock_analysis::monitor::detector::{
    AlertCategory, AlertDetail, AlertEvent, AlertLevel, Detector, DetectorConfig, StockSnapshot,
};

use stock_analysis::monitor::prediction;

use stock_analysis::monitor::scanner::TieredScanner;

use stock_analysis::monitor::signal_state::SignalStateMachine;

pub const DEFAULT_MAGICLAW_API_ADDR: &str = "127.0.0.1:18011";

pub const DEFAULT_MAGICLAW_PROJECT_ID: &str = "stock_analysis";

pub const DEFAULT_MAGICLAW_CLIENT_NAME: &str = "monitor";

pub const DEFAULT_MAGICLAW_TOKEN_TTL_SECS: i64 = 7 * 24 * 3600;

pub const DEFAULT_MAGICLAW_TOKEN_REFRESH_AHEAD_SECS: i64 = 10 * 60;

pub static MAGICLAW_DAEMON_BOOT_LOCK: Lazy<tokio::sync::Mutex<()>> =
    Lazy::new(|| tokio::sync::Mutex::new(()));

pub static MAGICLAW_TOKEN_MEM_CACHE: Lazy<tokio::sync::RwLock<Option<CachedApiToken>>> =
    Lazy::new(|| tokio::sync::RwLock::new(None));

pub static MAGICLAW_TOKEN_ISSUE_LOCK: Lazy<tokio::sync::Mutex<()>> =
    Lazy::new(|| tokio::sync::Mutex::new(()));

pub static MAGICLAW_DISABLE_ENV_TOKEN: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
pub(crate) struct TestEnvGuard {
    previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

#[cfg(test)]
impl TestEnvGuard {
    pub(crate) fn capture(keys: &[&'static str]) -> Self {
        Self {
            previous: keys
                .iter()
                .map(|key| (*key, std::env::var_os(key)))
                .collect(),
        }
    }

    pub(crate) fn dry_run_non_quiet() -> Self {
        let guard = Self::capture(&[
            "V10_DRY_RUN_PUSH",
            "PUSH_VERBOSE",
            "STOCK_ANALYSIS_QUIET_HOUR_OVERRIDE",
            "STOCK_ENV_MODE",
            "EVENT_AUDIT_DIR",
            "DURABLE_DELIVERY_TEST_CODE",
            "PUSH_LOG_DIR",
        ]);
        std::env::set_var("V10_DRY_RUN_PUSH", "1");
        std::env::set_var("PUSH_VERBOSE", "true");
        std::env::set_var("STOCK_ANALYSIS_QUIET_HOUR_OVERRIDE", "0");
        std::env::set_var("STOCK_ENV_MODE", "test");
        std::env::remove_var("EVENT_AUDIT_DIR");
        std::env::remove_var("PUSH_LOG_DIR");
        static TEST_NAMESPACE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let namespace_sequence = TEST_NAMESPACE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let test_code = format!(
            "TEST_CODE_BR192_MONITOR_{}_{}",
            std::process::id(),
            namespace_sequence
        );
        std::env::set_var("DURABLE_DELIVERY_TEST_CODE", &test_code);
        let namespace = crate::durable_delivery_runtime::current_runtime_namespace()
            .expect("resolve isolated BR-192 test delivery namespace");
        crate::notify::eager_bind_push_log_capability(&namespace)
            .expect("bind isolated BR-192 test push-log capability");
        guard
    }
}

#[cfg(test)]
impl Drop for TestEnvGuard {
    fn drop(&mut self) {
        for (key, value) in self.previous.drain(..) {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

mod notify;

use crate::notify::{push_governor_v3, PushKind};

mod br196_test_delivery;
mod br196_transport;

mod presentation_registry;

mod p01;

mod push_templates;

mod review_batch;

mod dryrun_report; // v26: dry-run 自动报告

mod v13_diag; // v13.27: 端到端诊断

mod attribution_daily_intent;
mod attribution_epoch_runtime;
mod blocking_market_data;
#[cfg(test)]
mod paper_scan_runtime_tests;
use stock_analysis::trading::paper_sell::{
    PaperScanFailure, PaperScanPhase, PaperScanSession, PaperSellResult,
};
mod closing_valuation_runtime;
mod data_mode_probe;
mod holdings_sync; // 2026-10-20: Windows 持仓桥同步（15:05 / 16:05）
mod manual_push;
mod market_data; // BR-148: capability probes remain independent from governance DataMode

/// paper 决策循环的 tick 节奏。循环尾部的 sleep 与 g5b 无 provider 的退避
/// 共用此常量, 避免两处 30s 字面量各自漂移。
const PAPER_DECISION_TICK: std::time::Duration = std::time::Duration::from_secs(30);

// A pre-open valuation can lack today's P&L. Do not wait for the news
// loop's five-minute refresh, or revalue the whole account every 30s.
fn paper_refresh_due(
    last: &mut Option<(chrono::NaiveDate, MarketSession)>,
    now: chrono::DateTime<chrono::Utc>,
    complete: bool,
) -> bool {
    if complete {
        return false;
    }
    let local = now
        .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
        .naive_local();
    let session = calendar::session_at(local);
    let key = (local.date(), session);
    if !session.is_trading() || *last == Some(key) {
        return false;
    }
    *last = Some(key);
    true
}

/// g5b 无可用 LLM provider 时的退避: 出声后消耗一个 tick, 再由调用方跳过本
/// tick 的归因。抽成独立异步函数是为了能用暂停时钟做行为测试 —— 常驻循环里的
/// 空转无法直接观察, 而"是否消耗了一个 tick"可以。
async fn g5b_no_provider_backoff() {
    log::warn!("[g5b] 深链归因: 无可用 LLM provider (未配置 DeepSeek/MiniMax?), 本次跳过");
    tokio::time::sleep(PAPER_DECISION_TICK).await;
}

/// Window eligibility grants no day-completion authority. Persistent per-event
/// claims prevent recomputation/resending on subsequent ticks, including after
/// failed or unproven outcomes. Empty ticks remain eligible for later input.
fn g5b_should_analyze(local_now: chrono::NaiveDateTime, eligible_events: usize) -> bool {
    use chrono::Timelike;
    local_now.hour() == 15 && (5..=20).contains(&local_now.minute()) && eligible_events > 0
}

const G5B_RECOVERY_BATCH_DATES: usize = 8;

enum G5bRecoveryTaskOutput {
    Discovered(Vec<chrono::NaiveDate>),
    Recovered(stock_analysis::monitor::attribution_deep::DeepAttributionArchiveRecovery),
}

type G5bRecoveryTask = tokio::task::JoinHandle<
    Result<G5bRecoveryTaskOutput, stock_analysis::monitor::attribution_deep::DeepAttributionError>,
>;

struct G5bArchiveRecoveryState {
    pending: bool,
    ready: bool,
    discovered: bool,
    last_attempt: Option<chrono::NaiveDateTime>,
    remaining_dates: std::collections::VecDeque<chrono::NaiveDate>,
    failed_dates: Vec<chrono::NaiveDate>,
    in_flight_dates: Vec<chrono::NaiveDate>,
    task: Option<G5bRecoveryTask>,
}

impl G5bArchiveRecoveryState {
    const fn new() -> Self {
        Self {
            pending: true,
            ready: false,
            discovered: false,
            last_attempt: None,
            remaining_dates: std::collections::VecDeque::new(),
            failed_dates: Vec::new(),
            in_flight_dates: Vec::new(),
            task: None,
        }
    }

    fn fresh_allowed(&self) -> bool {
        self.ready
            && !self.pending
            && self.task.is_none()
            && self.remaining_dates.is_empty()
            && self.failed_dates.is_empty()
    }

    fn retry_due(&self, now: chrono::NaiveDateTime) -> bool {
        self.pending
            && self.task.is_none()
            && self.last_attempt.is_none_or(|previous| {
                now < previous
                    || now.signed_duration_since(previous) >= chrono::Duration::minutes(5)
            })
    }

    fn discovered_dates(&mut self, dates: Vec<chrono::NaiveDate>) {
        self.discovered = true;
        self.remaining_dates = dates.into();
        self.last_attempt = None;
        self.pending = !self.remaining_dates.is_empty();
        self.ready = !self.pending;
    }

    fn take_batch(&mut self) -> Vec<chrono::NaiveDate> {
        let dates = (0..G5B_RECOVERY_BATCH_DATES)
            .filter_map(|_| self.remaining_dates.pop_front())
            .collect::<Vec<_>>();
        self.in_flight_dates = dates.clone();
        dates
    }

    fn finish_batch(
        &mut self,
        report: &stock_analysis::monitor::attribution_deep::DeepAttributionArchiveRecovery,
        now: chrono::NaiveDateTime,
    ) {
        self.in_flight_dates.clear();
        for (date, _) in &report.failures {
            if !self.failed_dates.contains(date) {
                self.failed_dates.push(*date);
            }
        }
        if !self.remaining_dates.is_empty() {
            self.ready = false;
            self.pending = true;
            self.last_attempt = None;
        } else if self.failed_dates.is_empty() {
            self.ready = true;
            self.pending = false;
        } else {
            self.ready = false;
            self.pending = true;
            self.last_attempt = Some(now);
            self.remaining_dates = self.failed_dates.drain(..).collect();
        }
    }

    fn fail(&mut self, now: chrono::NaiveDateTime) {
        for date in self.in_flight_dates.drain(..).rev() {
            self.remaining_dates.push_front(date);
        }
        self.ready = false;
        self.pending = true;
        self.last_attempt = Some(now);
    }

    fn retry_date(&mut self, date: chrono::NaiveDate, now: chrono::NaiveDateTime) {
        self.ready = false;
        self.pending = true;
        self.last_attempt = Some(now);
        if !self.remaining_dates.contains(&date) {
            self.remaining_dates.push_back(date);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum AttributionDailyPreflight {
    Prepare,
    ExistingClaim {
        decision_identity: String,
        state: stock_analysis::durable_delivery::DecisionState,
    },
    Unavailable(String),
}

fn classify_attribution_daily_preflight(
    claim: Result<
        Option<crate::durable_delivery_runtime::BusinessDateOnceDispatchEvidence>,
        String,
    >,
) -> AttributionDailyPreflight {
    match claim {
        Ok(None) => AttributionDailyPreflight::Prepare,
        Ok(Some(evidence))
            if evidence.state == stock_analysis::durable_delivery::DecisionState::Delivered
                && evidence.authoritative_receipt_sha256.is_none() =>
        {
            AttributionDailyPreflight::Unavailable(
                "Delivered attribution claim has no authoritative receipt".to_owned(),
            )
        }
        Ok(Some(evidence)) => AttributionDailyPreflight::ExistingClaim {
            decision_identity: evidence.decision_identity,
            state: evidence.state,
        },
        Err(error) => AttributionDailyPreflight::Unavailable(error),
    }
}

fn attribution_daily_may_retry_frozen(
    outcome: &crate::notify::PushOutcome,
    postflight: &AttributionDailyPreflight,
) -> bool {
    matches!(postflight, AttributionDailyPreflight::Prepare)
        && matches!(
            outcome,
            crate::notify::PushOutcome::Denied(_) | crate::notify::PushOutcome::SinkError(_)
        )
}

#[cfg(test)]
mod attribution_daily_preflight_tests {
    use super::{
        attribution_daily_may_retry_frozen, classify_attribution_daily_preflight,
        AttributionDailyPreflight,
    };
    use crate::notify::PushOutcome;
    use stock_analysis::durable_delivery::DecisionState;

    fn claim(
        state: DecisionState,
        receipt: Option<&str>,
    ) -> crate::durable_delivery_runtime::BusinessDateOnceDispatchEvidence {
        crate::durable_delivery_runtime::BusinessDateOnceDispatchEvidence {
            decision_identity: "TEST_CODE_attribution_daily_decision".to_owned(),
            state,
            sink_calls: 0,
            current_attempt_identity: None,
            authoritative_receipt_sha256: receipt.map(str::to_owned),
            source_binding_mode: None,
            schedule_hydration: None,
        }
    }

    #[test]
    fn unclaimed_day_can_prepare_but_any_persisted_attempt_blocks_recomputation() {
        assert_eq!(
            classify_attribution_daily_preflight(Ok(None)),
            AttributionDailyPreflight::Prepare
        );
        for state in [
            DecisionState::Reserved,
            DecisionState::AttemptInFlight,
            DecisionState::RejectedDurable,
            DecisionState::UncertainManualReview,
        ] {
            assert!(matches!(
                classify_attribution_daily_preflight(Ok(Some(claim(state, None)))),
                AttributionDailyPreflight::ExistingClaim { state: found, .. } if found == state
            ));
        }
    }

    #[test]
    fn delivered_requires_authoritative_receipt_and_read_error_fails_closed() {
        assert!(matches!(
            classify_attribution_daily_preflight(Ok(Some(claim(
                DecisionState::Delivered,
                Some("TEST_CODE_authoritative_receipt_hash"),
            )))),
            AttributionDailyPreflight::ExistingClaim {
                state: DecisionState::Delivered,
                ..
            }
        ));
        assert!(matches!(
            classify_attribution_daily_preflight(Ok(Some(claim(DecisionState::Delivered, None)))),
            AttributionDailyPreflight::Unavailable(_)
        ));
        assert_eq!(
            classify_attribution_daily_preflight(Err("TEST_CODE storage unavailable".to_owned())),
            AttributionDailyPreflight::Unavailable("TEST_CODE storage unavailable".to_owned())
        );
    }

    #[test]
    fn retry_requires_failed_dispatch_and_proven_absence_of_a_claim() {
        for outcome in [
            PushOutcome::Denied("TEST_CODE_preclaim_gate".to_owned()),
            PushOutcome::SinkError("TEST_CODE_prepare_error".to_owned()),
        ] {
            assert!(attribution_daily_may_retry_frozen(
                &outcome,
                &AttributionDailyPreflight::Prepare,
            ));
            for state in [
                DecisionState::Reserved,
                DecisionState::AttemptInFlight,
                DecisionState::UncertainManualReview,
                DecisionState::RejectedDurable,
                DecisionState::Delivered,
            ] {
                let receipt = (state == DecisionState::Delivered)
                    .then_some("TEST_CODE_authoritative_receipt_hash");
                let postflight =
                    classify_attribution_daily_preflight(Ok(Some(claim(state, receipt))));
                assert!(!attribution_daily_may_retry_frozen(&outcome, &postflight));
            }
            assert!(!attribution_daily_may_retry_frozen(
                &outcome,
                &AttributionDailyPreflight::Unavailable("TEST_CODE_read_error".to_owned()),
            ));
        }
        for outcome in [PushOutcome::Pushed, PushOutcome::Deduped] {
            assert!(!attribution_daily_may_retry_frozen(
                &outcome,
                &AttributionDailyPreflight::Prepare,
            ));
        }
    }
}

#[cfg(test)]
mod g5b_input_gate_tests {
    use super::g5b_should_analyze;

    #[test]
    fn empty_ticks_leave_the_full_window_open_for_a_late_alert() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 9, 29).unwrap();
        let at = |minute, second| day.and_hms_opt(15, minute, second).unwrap();
        assert!(!g5b_should_analyze(at(5, 0), 0));
        assert!(!g5b_should_analyze(at(20, 0), 0));
        assert!(g5b_should_analyze(at(20, 45), 1));
        assert!(!g5b_should_analyze(day.and_hms_opt(15, 21, 0).unwrap(), 1));
    }
}

#[cfg(test)]
mod g5b_archive_recovery_state_tests {
    use super::{G5bArchiveRecoveryState, G5B_RECOVERY_BATCH_DATES};
    use stock_analysis::monitor::attribution_deep::DeepAttributionArchiveRecovery;

    #[test]
    fn fresh_stays_closed_until_failed_dates_are_recovered() {
        let older = chrono::NaiveDate::from_ymd_opt(2026, 9, 20).unwrap();
        let newer = older.succ_opt().unwrap();
        let failed = older + chrono::Duration::days(G5B_RECOVERY_BATCH_DATES as i64);
        let now = newer.and_hms_opt(15, 5, 0).unwrap();
        let mut state = G5bArchiveRecoveryState::new();
        assert!(!state.fresh_allowed());
        let dates = (0..G5B_RECOVERY_BATCH_DATES + 2)
            .map(|offset| older + chrono::Duration::days(offset as i64))
            .collect::<Vec<_>>();
        state.discovered_dates(dates);
        assert!(!state.fresh_allowed());
        assert_eq!(state.take_batch().len(), G5B_RECOVERY_BATCH_DATES);
        state.finish_batch(&DeepAttributionArchiveRecovery::default(), now);
        assert_eq!(state.remaining_dates.len(), 2);
        assert!(!state.fresh_allowed());

        assert_eq!(state.take_batch().len(), 2);
        state.finish_batch(
            &DeepAttributionArchiveRecovery {
                appended: 1,
                failures: vec![(failed, "damaged archive".to_string())],
                ..Default::default()
            },
            now,
        );
        assert!(!state.fresh_allowed());
        assert_eq!(state.remaining_dates.front(), Some(&failed));
        assert!(!state.retry_due(now));
        assert!(state.retry_due(now + chrono::Duration::minutes(5)));

        assert_eq!(state.take_batch(), vec![failed]);
        state.finish_batch(&DeepAttributionArchiveRecovery::default(), now);
        assert!(state.fresh_allowed());
        state.retry_date(newer, now);
        assert!(!state.fresh_allowed());
        assert_eq!(state.remaining_dates.front(), Some(&newer));
        assert!(!state.retry_due(now));
        assert!(state.retry_due(now + chrono::Duration::minutes(5)));
    }

    #[test]
    fn worker_failure_restores_its_batch_and_keeps_fresh_closed() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 9, 20).unwrap();
        let now = day.and_hms_opt(15, 5, 0).unwrap();
        let mut state = G5bArchiveRecoveryState::new();
        state.discovered_dates(vec![day]);
        assert_eq!(state.take_batch(), vec![day]);
        state.fail(now);
        assert_eq!(state.remaining_dates.front(), Some(&day));
        assert!(!state.fresh_allowed());
        assert!(!state.retry_due(now));
        assert!(state.retry_due(now + chrono::Duration::minutes(5)));
    }
}

#[cfg(test)]
mod g5b_no_provider_backoff_tests {
    use super::{g5b_no_provider_backoff, PAPER_DECISION_TICK};

    /// 行为测试 (非源码形状): 该分支必须真的消耗一个 tick。
    /// sleep 被删除、被缩短、或被挪出本函数 (例如挪到 continue 之后) 时本测试失败。
    #[tokio::test(start_paused = true)]
    async fn no_provider_backoff_consumes_one_tick() {
        let before = tokio::time::Instant::now();
        g5b_no_provider_backoff().await;
        let elapsed = before.elapsed();
        assert!(
            elapsed >= PAPER_DECISION_TICK,
            "g5b 无 provider 退避必须消耗一个完整 tick, 实际 {elapsed:?}"
        );
        assert!(
            elapsed < PAPER_DECISION_TICK * 2,
            "g5b 无 provider 退避不应超过一个 tick, 实际 {elapsed:?}"
        );
    }
}

fn audit_full_market_rankings_unavailable(owner: &str) {
    market_data::log_full_market_rankings_unavailable(owner);
    push_templates::log_dispatcher_attempt(
        owner,
        false,
        0,
        market_data::FULL_MARKET_RANKINGS_UNAVAILABLE_AUDIT,
    );
}

mod auction_input_alerts;
mod auction_selection;
mod intraday_market;
mod retained_market_observation;

mod durable_delivery_runtime;
mod g5b_v2;
mod v14_adapter;

mod l6_sink;

mod news_aggregator_init;
mod news_ai_shadow;
mod news_authority_recovery;

mod health;
mod health_cmd;

mod holding_plan;

mod webhook_alert;

// 修复 Top10#3+#4 (2026-06-29 audit): 拆大文件

mod freshness;

mod v17_sources; // v17.7 Task 5: six-source monitor push adapter

pub use freshness::{monitor_freshness_config, validate_position_freshness};

pub enum DaemonReadySource {
    Reused,

    StartedNow,
}

pub enum ApiTokenSource {
    Env,

    DynamicMemCache,

    DynamicFileCache,

    DynamicIssued,
}

#[derive(Clone, Copy)]

pub enum MessageSendType {
    Wechat,

    Feishu,
}

#[derive(Clone, Copy)]

pub enum MessageSendTransport {
    Http,

    Cli,
}

impl MessageSendType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Wechat => "wechat",

            Self::Feishu => "feishu",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Wechat => "微信",

            Self::Feishu => "飞书",
        }
    }
}

impl MessageSendTransport {
    fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",

            Self::Cli => "cli",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]

pub struct CachedApiToken {
    token: String,

    expires_at: Option<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]

pub enum AirRefuelEntryMode {
    Confirm,

    Pilot,
}

fn air_refuel_entry_mode() -> AirRefuelEntryMode {
    let cfg = stock_analysis::config::get_monitor_config();

    let mode = cfg.air_refuel.entry_mode.as_str();

    if mode.trim().eq_ignore_ascii_case("pilot") {
        AirRefuelEntryMode::Pilot
    } else {
        AirRefuelEntryMode::Confirm
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]

pub struct VirtualObservationRecord {
    entry_date: String,

    code: String,

    name: String,

    entry_price: f64,

    shares: u32,

    entry_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]

pub struct VirtualObservationSnapshot {
    created_at: String,

    records: Vec<VirtualObservationRecord>,
}

fn virtual_observation_dir() -> std::path::PathBuf {
    match stock_analysis::risk::env_guard::current_env() {
        stock_analysis::risk::env_guard::TradingEnv::Prod => {
            std::path::PathBuf::from("data/virtual_observation")
        }
        stock_analysis::risk::env_guard::TradingEnv::Test => {
            std::path::PathBuf::from("data/test/virtual_observation")
        }
    }
}

fn validate_virtual_observation_record(
    record: &VirtualObservationRecord,
    expected_date: chrono::NaiveDate,
) -> Result<(), String> {
    stock_analysis::risk::env_guard::validate_symbol_for_current_env(&record.code)?;
    let env = stock_analysis::risk::env_guard::current_env();
    if env == stock_analysis::risk::env_guard::TradingEnv::Prod
        && (record.code.len() != 6 || !record.code.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Err(format!("虚拟观察代码非法: {:?}", record.code));
    }
    if record.name.trim().is_empty() {
        return Err(format!("虚拟观察 {} 名称为空", record.code));
    }
    let entry_date = chrono::NaiveDate::parse_from_str(&record.entry_date, "%Y-%m-%d")
        .map_err(|error| format!("虚拟观察 {} entry_date 非法: {error}", record.code))?;
    if entry_date != expected_date {
        return Err(format!(
            "虚拟观察 {} entry_date={} 与快照日期 {} 不一致",
            record.code, entry_date, expected_date
        ));
    }
    if !record.entry_price.is_finite() || record.entry_price <= 0.0 {
        return Err(format!(
            "虚拟观察 {} entry_price 非法: {}",
            record.code, record.entry_price
        ));
    }
    if record.shares == 0 || !record.shares.is_multiple_of(100) {
        return Err(format!(
            "虚拟观察 {} shares 必须为正数且是 100 股整数手: {}",
            record.code, record.shares
        ));
    }
    if !matches!(record.entry_mode.as_str(), "pilot" | "confirm") {
        return Err(format!(
            "虚拟观察 {} entry_mode 非法: {:?}",
            record.code, record.entry_mode
        ));
    }
    Ok(())
}

fn validate_virtual_observation_snapshot(
    snapshot: &VirtualObservationSnapshot,
    expected_date: chrono::NaiveDate,
) -> Result<(), String> {
    let created_at =
        chrono::NaiveDateTime::parse_from_str(&snapshot.created_at, "%Y-%m-%d %H:%M:%S")
            .map_err(|error| format!("虚拟观察快照 created_at 非法: {error}"))?;
    if created_at.date() != expected_date {
        return Err(format!(
            "虚拟观察快照 created_at 日期 {} 与文件日期 {} 不一致",
            created_at.date(),
            expected_date
        ));
    }
    if snapshot.records.is_empty() {
        return Err("虚拟观察快照 records 为空".to_string());
    }
    let mut codes = std::collections::HashSet::new();
    for record in &snapshot.records {
        validate_virtual_observation_record(record, expected_date)?;
        if !codes.insert(record.code.as_str()) {
            return Err(format!("虚拟观察快照 code 重复: {}", record.code));
        }
    }
    Ok(())
}

fn read_virtual_observation_snapshot(
    path: &std::path::Path,
    expected_date: chrono::NaiveDate,
) -> Result<Option<VirtualObservationSnapshot>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!("读取虚拟观察快照 {} 失败: {error}", path.display()));
        }
    };
    let snapshot: VirtualObservationSnapshot = serde_json::from_str(&raw)
        .map_err(|error| format!("解析虚拟观察快照 {} 失败: {error}", path.display()))?;
    validate_virtual_observation_snapshot(&snapshot, expected_date)
        .map_err(|error| format!("虚拟观察快照 {} 校验失败: {error}", path.display()))?;
    Ok(Some(snapshot))
}

fn atomic_write_virtual_snapshot(path: &std::path::Path, json: &[u8]) -> Result<(), String> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(1);
    let parent = path
        .parent()
        .ok_or_else(|| format!("虚拟观察快照路径无父目录: {}", path.display()))?;
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| format!("虚拟观察快照文件名非法: {}", path.display()))?;
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        sequence
    ));

    let result = (|| -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|error| format!("创建临时快照 {} 失败: {error}", temp.display()))?;
        file.write_all(json)
            .map_err(|error| format!("写入临时快照 {} 失败: {error}", temp.display()))?;
        file.sync_all()
            .map_err(|error| format!("刷盘临时快照 {} 失败: {error}", temp.display()))?;
        std::fs::rename(&temp, path).map_err(|error| {
            format!(
                "原子替换虚拟观察快照 {} -> {} 失败: {error}",
                temp.display(),
                path.display()
            )
        })?;
        std::fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| format!("刷盘虚拟观察目录 {} 失败: {error}", parent.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn merge_virtual_observation_records(
    mut existing: Vec<VirtualObservationRecord>,
    incoming: &[VirtualObservationRecord],
    expected_date: chrono::NaiveDate,
) -> Result<Vec<VirtualObservationRecord>, String> {
    for record in &existing {
        validate_virtual_observation_record(record, expected_date)?;
    }
    for new_record in incoming {
        validate_virtual_observation_record(new_record, expected_date)?;
        if let Some(slot) = existing
            .iter_mut()
            .find(|record| record.code == new_record.code)
        {
            *slot = new_record.clone();
        } else {
            existing.push(new_record.clone());
        }
    }
    Ok(existing)
}

fn persist_virtual_observation_snapshot(
    records: &[VirtualObservationRecord],
) -> Result<(), String> {
    if records.is_empty() {
        return Ok(());
    }

    let dir = virtual_observation_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("[虚拟观察仓] 创建目录 {} 失败: {error}", dir.display()))?;

    let today = chrono::Local::now().date_naive();
    let compact_today = today.format("%Y%m%d").to_string();

    let daily = dir.join(format!("{}.json", compact_today));

    let latest = dir.join("latest.json");

    let existing = read_virtual_observation_snapshot(&daily, today)?
        .map(|snapshot| snapshot.records)
        .unwrap_or_default();
    let merged = merge_virtual_observation_records(existing, records, today)?;

    let snapshot = VirtualObservationSnapshot {
        created_at: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),

        records: merged,
    };
    validate_virtual_observation_snapshot(&snapshot, today)?;
    let json = serde_json::to_vec_pretty(&snapshot)
        .map_err(|error| format!("[虚拟观察仓] 序列化失败: {error}"))?;
    atomic_write_virtual_snapshot(&daily, &json)?;
    atomic_write_virtual_snapshot(&latest, &json)?;

    log::info!(
        "[虚拟观察仓] 已落盘: {} ({}条)",
        daily.display(),
        snapshot.records.len()
    );
    Ok(())
}

#[cfg(test)]
fn t1_close_from_records(
    code: &str,
    records: &[stock_analysis::data_provider::KlineData],
    evidence: &stock_analysis::data_gateway::BatchEvidence,
    base_date: chrono::NaiveDate,
) -> Result<Option<f64>, String> {
    let Some(t1) = records
        .iter()
        .filter(|bar| bar.date > base_date)
        .min_by_key(|bar| bar.date)
    else {
        return Ok(None);
    };
    if !t1.close.is_finite() || t1.close <= 0.0 {
        return Err(format!(
            "[虚拟观察仓] {code} T+1={} close 非正/非法: {} source={} batch_id={}",
            t1.date, t1.close, evidence.source, evidence.batch_id
        ));
    }
    Ok(Some(t1.close))
}

#[cfg(test)]
fn chronological_daily_bars(
    records: &[stock_analysis::data_provider::KlineData],
) -> Vec<stock_analysis::data_provider::KlineData> {
    let mut chronological = records.to_vec();
    chronological.reverse();
    chronological
}

#[cfg(test)]
fn latest_price_change_from_records(
    code: &str,
    records: &[stock_analysis::data_provider::KlineData],
    evidence: &stock_analysis::data_gateway::BatchEvidence,
) -> Result<(f64, f64), String> {
    let latest = records.first().ok_or_else(|| {
        format!(
            "{code} 准入日线批次意外为空: source={} batch_id={}",
            evidence.source, evidence.batch_id
        )
    })?;
    if !latest.close.is_finite() || latest.close <= 0.0 || !latest.pct_chg.is_finite() {
        return Err(format!(
            "{code} 最新日线价格/涨跌幅非法: date={} close={} pct_chg={} source={} batch_id={}",
            latest.date, latest.close, latest.pct_chg, evidence.source, evidence.batch_id
        ));
    }
    Ok((latest.close, latest.pct_chg))
}

#[cfg(test)]
mod tests_monitor_historical_gateway_projection {
    use super::{
        chronological_daily_bars, latest_price_change_from_records, t1_close_from_records,
    };
    use stock_analysis::data_gateway::BatchEvidence;
    use stock_analysis::data_provider::{AdjustType, KlineData};
    use stock_analysis::market_domain::ProviderId;

    fn evidence() -> BatchEvidence {
        BatchEvidence {
            provider: ProviderId::Tdx,
            source: "TEST_CODE_magic_tdx_daily".to_string(),
            source_at: Some("2026-07-28".to_string()),
            observed_at: "2026-07-28T08:00:00Z".to_string(),
            batch_id: "TEST_CODE_monitor_daily_batch".to_string(),
        }
    }

    fn bar(date: chrono::NaiveDate, close: f64, pct_chg: f64) -> KlineData {
        KlineData {
            date,
            open: close,
            high: close,
            low: close,
            close,
            volume: 1_000.0,
            amount: 10_000.0,
            pct_chg,
            intraday_price: None,
            settled: true,
            pe_ratio: None,
            pb_ratio: None,
            turnover_rate: None,
            market_cap: None,
            circulating_cap: None,
            eps: None,
            roe: None,
            revenue_yoy: None,
            net_profit_yoy: None,
            gross_margin: None,
            net_margin: None,
            sharpe_ratio: None,
            financials_history: None,
            valuation_history: None,
            consensus: None,
            industry: None,
            is_limit_up: false,
            is_limit_down: false,
            is_suspended: false,
            adjust: AdjustType::None,
        }
    }

    fn records() -> Vec<KlineData> {
        let newest = chrono::NaiveDate::from_ymd_opt(2026, 7, 28).unwrap();
        vec![
            bar(newest, 28.0, 2.8),
            bar(newest - chrono::Duration::days(1), 27.0, 2.7),
            bar(newest - chrono::Duration::days(2), 26.0, 2.6),
            bar(newest - chrono::Duration::days(3), 25.0, 2.5),
        ]
    }

    #[test]
    fn br164_newest_first_projection_uses_first_bar_and_keeps_t1_semantics() {
        let records = records();
        let evidence = evidence();
        assert_eq!(
            latest_price_change_from_records("TEST_CODE_600001", &records, &evidence).unwrap(),
            (28.0, 2.8)
        );
        let base_date = chrono::NaiveDate::from_ymd_opt(2026, 7, 25).unwrap();
        assert_eq!(
            t1_close_from_records("TEST_CODE_600001", &records, &evidence, base_date).unwrap(),
            Some(26.0)
        );
        assert_eq!(evidence.batch_id, "TEST_CODE_monitor_daily_batch");

        let chronological = chronological_daily_bars(&records);
        assert_eq!(chronological.first().unwrap().close, 25.0);
        assert_eq!(chronological.last().unwrap().close, 28.0);
    }

    #[test]
    fn br164_empty_records_cannot_enter_monitor_computation() {
        let evidence = evidence();
        let error =
            latest_price_change_from_records("TEST_CODE_600001", &[], &evidence).unwrap_err();
        assert!(error.contains("意外为空"));
        assert!(error.contains("TEST_CODE_monitor_daily_batch"));
    }
}

/// 从 snapshot.created_at (格式 "YYYY-MM-DD HH:MM:SS") 解析出 NaiveDate

#[cfg(test)]
fn parse_snapshot_base_date(created_at: &str) -> Option<chrono::NaiveDate> {
    let s = created_at.split_whitespace().next()?;

    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

#[cfg(test)]
fn build_virtual_next_day_review_text(
    snapshot: &VirtualObservationSnapshot,

    close_map: &std::collections::HashMap<String, f64>,
) -> Result<Option<String>, String> {
    if snapshot.records.is_empty() {
        return Ok(None);
    }

    let mut lines = vec![
        format!("📘 虚拟观察仓次日表现（基于 {} 建仓）", snapshot.created_at),
        "━━━━━━━━━━━━━━━━━━━━━━━━".to_string(),
    ];

    let mut win = 0usize;

    let mut n = 0usize;

    let mut pnl_total = 0.0_f64;

    let mut capital_total = 0.0_f64;

    for r in &snapshot.records {
        if r.entry_price <= 0.0 || r.shares == 0 {
            continue;
        }

        let Some(close) = close_map.get(&r.code).copied() else {
            lines.push(format!("  {}({}) 数据不足", r.name, r.code));

            continue;
        };
        if !close.is_finite() || close <= 0.0 {
            return Err(format!("虚拟观察 {} T+1 收盘价非法: {close}", r.code));
        }

        let ret = (close / r.entry_price - 1.0) * 100.0;

        let pnl = (close - r.entry_price) * r.shares as f64;

        if ret > 0.0 {
            win += 1;
        }

        n += 1;

        pnl_total += pnl;

        capital_total += r.entry_price * r.shares as f64;

        lines.push(format!(
            "  {}({}) {}股 入场¥{:.2} -> 收盘¥{:.2} | {:+.2}% | {:+.0}",
            r.name, r.code, r.shares, r.entry_price, close, ret, pnl
        ));
    }

    if n == 0 {
        return Ok(None);
    }

    let hit_rate = win as f64 / n as f64 * 100.0;

    if !capital_total.is_finite() || capital_total <= 0.0 {
        return Err(format!("虚拟观察组合成本非法: {capital_total}"));
    }
    let total_ret = pnl_total / capital_total * 100.0;

    lines.push(String::new());

    lines.push(format!(
        "命中率 {:.1}% ({}/{}) | 组合收益 {:+.2}% | 组合盈亏 {:+.0}",
        hit_rate, win, n, total_ret, pnl_total
    ));

    Ok(Some(lines.join("\n")))
}

#[cfg(test)]
mod virtual_observation_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn record(
        code: &str,
        price: f64,
        shares: u32,
        date: chrono::NaiveDate,
    ) -> VirtualObservationRecord {
        VirtualObservationRecord {
            entry_date: date.format("%Y-%m-%d").to_string(),
            code: code.to_string(),
            name: "测试观察".to_string(),
            entry_price: price,
            shares,
            entry_mode: "pilot".to_string(),
        }
    }

    fn temp_dir(label: &str) -> std::path::PathBuf {
        static SEQUENCE: AtomicU64 = AtomicU64::new(1);
        std::env::temp_dir().join(format!(
            "stock-analysis-virtual-observation-{label}-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn valid_code_for_current_env() -> &'static str {
        match stock_analysis::risk::env_guard::current_env() {
            stock_analysis::risk::env_guard::TradingEnv::Prod => "TEST_CODE_000001",
            stock_analysis::risk::env_guard::TradingEnv::Test => "TEST_CODE_000001",
        }
    }

    #[test]
    fn merge_replaces_same_code_without_duplicate_trade_fact() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 7, 18).expect("valid date");
        let code = valid_code_for_current_env();
        let existing = vec![record(code, 10.0, 100, date)];
        let incoming = vec![record(code, 11.0, 200, date)];

        let merged = merge_virtual_observation_records(existing, &incoming, date)
            .expect("valid observations");

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].entry_price, 11.0);
        assert_eq!(merged[0].shares, 200);
    }

    #[test]
    fn validation_rejects_bad_price_lot_and_date() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 7, 18).expect("valid date");
        assert!(validate_virtual_observation_record(
            &record("TEST_CODE_000001", 0.0, 100, date),
            date
        )
        .is_err());
        assert!(validate_virtual_observation_record(
            &record("TEST_CODE_000001", 10.0, 101, date),
            date
        )
        .is_err());
        assert!(validate_virtual_observation_record(
            &record("TEST_CODE_000001", 10.0, 100, date),
            date.succ_opt().expect("next day")
        )
        .is_err());
    }

    #[test]
    fn corrupt_existing_snapshot_is_an_error() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 7, 18).expect("valid date");
        let dir = temp_dir("corrupt");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("20260718.json");
        std::fs::write(&path, b"{broken").expect("seed corrupt file");

        let error =
            read_virtual_observation_snapshot(&path, date).expect_err("corrupt snapshot must fail");

        assert!(error.contains("解析虚拟观察快照"));
        std::fs::remove_dir_all(dir).expect("cleanup temp dir");
    }

    #[test]
    fn atomic_snapshot_write_replaces_complete_file() {
        let dir = temp_dir("atomic");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("snapshot.json");
        atomic_write_virtual_snapshot(&path, b"first").expect("first write");
        atomic_write_virtual_snapshot(&path, b"second").expect("replacement write");

        assert_eq!(std::fs::read(&path).expect("read snapshot"), b"second");
        assert_eq!(
            std::fs::read_dir(&dir)
                .expect("read temp dir")
                .filter_map(Result::ok)
                .count(),
            1,
            "temporary files must not remain"
        );
        std::fs::remove_dir_all(dir).expect("cleanup temp dir");
    }

    #[test]
    fn review_rejects_invalid_close_instead_of_rendering_zero() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 7, 18).expect("valid date");
        let snapshot = VirtualObservationSnapshot {
            created_at: "2026-07-18 09:30:00".to_string(),
            records: vec![record("TEST_CODE_000001", 10.0, 100, date)],
        };
        let closes = std::collections::HashMap::from([("TEST_CODE_000001".to_string(), 0.0)]);

        let error = build_virtual_next_day_review_text(&snapshot, &closes)
            .expect_err("invalid close must fail");

        assert!(error.contains("T+1 收盘价非法"));
    }

    #[test]
    fn legacy_manual_trade_flags_are_detected_in_any_position() {
        assert!(contains_legacy_manual_trade_flag(&[
            "monitor".to_string(),
            "--buy".to_string(),
            "000001:10:100".to_string(),
        ]));
        assert!(contains_legacy_manual_trade_flag(&[
            "monitor".to_string(),
            "--test".to_string(),
            "--sell".to_string(),
        ]));
        assert!(!contains_legacy_manual_trade_flag(&[
            "monitor".to_string(),
            "--review".to_string(),
        ]));
    }

    #[test]
    fn br112_review_flag_selects_a_terminal_review_run() {
        assert!(terminal_review_requested(&[
            "monitor".to_string(),
            "--review".to_string(),
        ]));
        assert!(!terminal_review_requested(&["monitor".to_string()]));
        assert_eq!(
            review_execution_path(&["monitor".to_string(), "--review".to_string()]),
            ReviewExecutionPath::StrictDispatchers,
            "production --review must never reach the legacy inline review implementation"
        );
    }

    #[test]
    fn br136_bare_test_is_the_only_implicit_e2e_route() {
        assert!(isolated_e2e_requested(&[
            "monitor".to_string(),
            "--test".to_string(),
        ]));
        assert!(isolated_e2e_requested(&[
            "monitor".to_string(),
            "--test".to_string(),
            "--e2e".to_string(),
        ]));
        assert!(!isolated_e2e_requested(&[
            "monitor".to_string(),
            "--test".to_string(),
            "--review".to_string(),
        ]));
        assert!(!isolated_e2e_requested(&[
            "monitor".to_string(),
            "--test".to_string(),
            "--v13-diag".to_string(),
        ]));
        assert!(!isolated_e2e_requested(&["monitor".to_string()]));
    }

    #[test]
    fn br141_only_bare_monitor_requires_service_enablement() {
        assert!(service_enablement_required(&["monitor".to_string()]));
        for argument in ["--test", "--review", "--history", "--unknown"] {
            assert!(!service_enablement_required(&[
                "monitor".to_string(),
                argument.to_string(),
            ]));
        }
    }

    #[test]
    fn br246_position_chain_refresh_is_background_and_cannot_block_main_loops() {
        let source = include_str!("main.rs");
        let production_test_boundary = ["mod tests_post_", "session_review_scheduler"].concat();
        let production = source
            .split(&production_test_boundary)
            .next()
            .expect("production source precedes post-session tests");
        let blocking_refresh = [
            "let position_chain_report = match refresh_startup_",
            "position_chains().await",
        ]
        .concat();
        let background_spawn = ["tokio::spawn(position_chain_", "refresh_loop())"].concat();

        assert!(!production.contains(&blocking_refresh));
        assert_eq!(production.matches(&background_spawn).count(), 1);
        assert!(production.contains("let main_loops = async"));
    }

    #[tokio::test]
    async fn br246_position_chain_refresh_retries_after_explicit_failure() {
        let (observed_tx, mut observed_rx) = tokio::sync::mpsc::unbounded_channel();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let interval = position_chain_refresh_interval(std::time::Duration::from_millis(25));
        let scheduler_calls = std::sync::Arc::clone(&calls);
        let scheduler = tokio::spawn(run_position_chain_refresh_scheduler(interval, move || {
            let observed_tx = observed_tx.clone();
            let call = scheduler_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                observed_tx
                    .send(call)
                    .expect("TEST_CODE scheduler observer remains open");
                if call == 0 {
                    Err("TEST_CODE position-chain unavailable".to_owned())
                } else {
                    Ok(stock_analysis::data_gateway::PositionChainRefreshReport {
                        outcomes: Vec::new(),
                    })
                }
            }
        }));

        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_millis(250), observed_rx.recv())
                .await
                .expect("TEST_CODE immediate refresh")
                .expect("TEST_CODE immediate refresh value"),
            0
        );
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_millis(250), observed_rx.recv())
                .await
                .expect("TEST_CODE retry refresh")
                .expect("TEST_CODE retry refresh value"),
            1
        );
        assert!(!scheduler.is_finished());
        scheduler.abort();
        let error = scheduler
            .await
            .expect_err("intentionally infinite scheduler is aborted by the test");
        assert!(error.is_cancelled());
    }

    #[tokio::test]
    async fn br141_shutdown_propagates_writer_task_failure() {
        let bus = stock_analysis::event::EventBus::new_for_test(1);
        let writer_failure =
            stock_analysis::event::JsonlError::Io(std::io::Error::other("forced writer failure"));
        let mut handle = Some(tokio::spawn(async move { Err(writer_failure) }));

        let error = shutdown_jsonl_writer(&bus, &mut handle)
            .await
            .expect_err("terminal shutdown must expose the writer failure");

        assert!(error.contains("forced writer failure"), "{error}");
        assert!(
            handle.is_none(),
            "writer handle must be consumed exactly once"
        );
        assert_eq!(bus.receiver_count(), 0, "event bus must be closed");
    }

    #[tokio::test]
    async fn br141_writer_shutdown_timeout_is_bounded_and_explicit() {
        let bus = stock_analysis::event::EventBus::new_for_test(1);
        let mut handle = Some(tokio::spawn(async {
            std::future::pending::<()>().await;
            Ok(())
        }));

        let error = shutdown_jsonl_writer_with_timeout(
            &bus,
            &mut handle,
            std::time::Duration::from_millis(10),
        )
        .await
        .expect_err("stuck writer must time out");

        assert!(error.contains("timed out after 10ms"), "{error}");
        assert!(handle.is_none());
        assert_eq!(bus.receiver_count(), 0);
    }

    #[tokio::test]
    async fn br141_unexpected_writer_completion_classifies_every_terminal_state() {
        async fn panicking_writer() -> Result<(), stock_analysis::event::JsonlError> {
            panic!("forced writer panic")
        }

        assert_eq!(
            unexpected_jsonl_writer_completion(Ok(Ok(()))),
            "writer stopped before service shutdown"
        );
        let writer_error =
            stock_analysis::event::JsonlError::Io(std::io::Error::other("forced consume failure"));
        assert!(unexpected_jsonl_writer_completion(Ok(Err(writer_error)))
            .contains("forced consume failure"));

        let join_error = tokio::spawn(panicking_writer())
            .await
            .expect_err("panicking writer must produce JoinError");
        assert!(
            unexpected_jsonl_writer_completion(Err(join_error)).contains("writer task join failed")
        );
    }

    #[tokio::test]
    async fn br141_background_producers_are_aborted_and_joined_before_bus_close() {
        struct DropMarker(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for DropMarker {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task_dropped = std::sync::Arc::clone(&dropped);
        let task = tokio::spawn(async move {
            let _marker = DropMarker(task_dropped);
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;

        quiesce_background_tasks(vec![("TEST_CODE producer", task)])
            .await
            .expect("producer shutdown");

        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn br141_supervisor_orders_signal_producer_stop_bus_close_and_writer_drain() {
        struct OrderMarker(std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>);
        impl Drop for OrderMarker {
            fn drop(&mut self) {
                self.0.lock().unwrap().push("producer");
            }
        }

        let bus = stock_analysis::event::EventBus::new_for_test(8);
        let mut receiver = bus.subscribe().expect("subscribe lifecycle writer");
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer_order = std::sync::Arc::clone(&order);
        let mut writer = Some(tokio::spawn(async move {
            loop {
                match receiver.recv().await {
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        writer_order.lock().unwrap().push("writer");
                        return Ok(());
                    }
                    Err(error) => return Err(stock_analysis::event::JsonlError::Receive(error)),
                }
            }
        }));
        let producer_order = std::sync::Arc::clone(&order);
        let producer = tokio::spawn(async move {
            let _marker = OrderMarker(producer_order);
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;

        supervise_long_running_lifecycle(
            &bus,
            &mut writer,
            &PaperScanSession::new(),
            vec![("TEST_CODE producer", producer)],
            std::future::pending::<()>(),
            async { Ok(()) },
        )
        .await
        .expect("signal shutdown must drain cleanly");

        assert_eq!(*order.lock().unwrap(), vec!["producer", "writer"]);
        assert!(writer.is_none());
        assert_eq!(bus.receiver_count(), 0);
    }

    #[tokio::test]
    async fn br141_supervisor_converts_runtime_writer_failure_to_error_after_quiesce() {
        let bus = stock_analysis::event::EventBus::new_for_test(8);
        let writer_error = stock_analysis::event::JsonlError::Io(std::io::Error::other(
            "forced runtime writer failure",
        ));
        let mut writer = Some(tokio::spawn(async move { Err(writer_error) }));
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task_dropped = std::sync::Arc::clone(&dropped);
        let producer = tokio::spawn(async move {
            struct Marker(std::sync::Arc<std::sync::atomic::AtomicBool>);
            impl Drop for Marker {
                fn drop(&mut self) {
                    self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            let _marker = Marker(task_dropped);
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;

        let error = supervise_long_running_lifecycle(
            &bus,
            &mut writer,
            &PaperScanSession::new(),
            vec![("TEST_CODE producer", producer)],
            std::future::pending::<()>(),
            std::future::pending::<Result<(), String>>(),
        )
        .await
        .expect_err("runtime writer failure must stop the service");

        assert!(error.contains("forced runtime writer failure"), "{error}");
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert!(writer.is_none());
        assert_eq!(bus.receiver_count(), 0);
    }

    #[tokio::test]
    async fn br141_supervisor_rejects_unexpected_main_loop_completion() {
        let bus = stock_analysis::event::EventBus::new_for_test(8);
        let mut receiver = bus.subscribe().expect("subscribe lifecycle writer");
        let mut writer = Some(tokio::spawn(async move {
            while receiver.recv().await.is_ok() {}
            Ok(())
        }));

        let error = supervise_long_running_lifecycle(
            &bus,
            &mut writer,
            &PaperScanSession::new(),
            Vec::new(),
            async {},
            std::future::pending::<Result<(), String>>(),
        )
        .await
        .expect_err("long-running loop completion must not look graceful");

        assert!(error.contains("completed unexpectedly"), "{error}");
        assert!(writer.is_none());
    }

    #[tokio::test]
    async fn br103_missing_real_account_snapshot_blocks_close_review() {
        let error = build_close_review_report()
            .await
            .expect_err("missing real account cash must block the report before ledger reads");
        assert!(error.contains("no_fresh_real_account_cash_snapshot"));
    }

    #[test]
    fn snapshot_validation_read_merge_and_review_cover_complete_local_lifecycle() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 7, 18).unwrap();
        let first = record("TEST_CODE_000001", 10.0, 100, date);
        let second = record("TEST_CODE_000002", 20.0, 200, date);
        let snapshot = VirtualObservationSnapshot {
            created_at: "2026-07-18 15:00:00".to_string(),
            records: vec![first.clone(), second.clone()],
        };
        validate_virtual_observation_snapshot(&snapshot, date).expect("valid snapshot");

        let mut empty = snapshot.clone();
        empty.records.clear();
        assert!(validate_virtual_observation_snapshot(&empty, date).is_err());
        let mut duplicate = snapshot.clone();
        duplicate.records.push(first.clone());
        assert!(validate_virtual_observation_snapshot(&duplicate, date).is_err());
        let mut wrong_created = snapshot.clone();
        wrong_created.created_at = "2026-07-17 15:00:00".to_string();
        assert!(validate_virtual_observation_snapshot(&wrong_created, date).is_err());

        let dir = temp_dir("lifecycle");
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing.json");
        assert!(read_virtual_observation_snapshot(&missing, date)
            .unwrap()
            .is_none());
        let path = dir.join("20260718.json");
        std::fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
        let loaded = read_virtual_observation_snapshot(&path, date)
            .unwrap()
            .expect("complete snapshot");
        assert_eq!(loaded.records.len(), 2);

        let merged = merge_virtual_observation_records(
            vec![first],
            &[record("TEST_CODE_000003", 30.0, 300, date)],
            date,
        )
        .unwrap();
        assert_eq!(merged.len(), 2);

        let closes = std::collections::HashMap::from([
            ("TEST_CODE_000001".to_string(), 11.0),
            ("TEST_CODE_000002".to_string(), 18.0),
        ]);
        let review = build_virtual_next_day_review_text(&snapshot, &closes)
            .unwrap()
            .expect("review text");
        assert!(review.contains("命中率 50.0%"));
        assert!(review.contains("组合收益"));
        assert_eq!(parse_snapshot_base_date("2026-07-18 15:00:00"), Some(date));
        assert!(parse_snapshot_base_date("invalid").is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn message_transport_labels_and_virtual_modes_are_stable() {
        assert_eq!(MessageSendType::Wechat.as_str(), "wechat");
        assert_eq!(MessageSendType::Wechat.label(), "微信");
        assert_eq!(MessageSendType::Feishu.as_str(), "feishu");
        assert_eq!(MessageSendType::Feishu.label(), "飞书");
        assert_eq!(MessageSendTransport::Http.as_str(), "http");
        assert_eq!(MessageSendTransport::Cli.as_str(), "cli");

        let date = chrono::NaiveDate::from_ymd_opt(2026, 7, 18).unwrap();
        let mut invalid_mode = record("TEST_CODE_000001", 10.0, 100, date);
        invalid_mode.entry_mode = "unknown".to_string();
        assert!(validate_virtual_observation_record(&invalid_mode, date).is_err());
    }
}

// ============= 按时段选择 active dispatcher 的 --push 调度入口 ============

/// v14.0: dry-run 模式, 验证 dispatcher 数据源 + 渲染, 不实际推送

async fn run_daily_pushes_dry_run() -> Result<(), String> {
    let now = chrono::Local::now();
    let date = now.format("%Y-%m-%d").to_string();
    let hhmm = now.format("%H:%M").to_string();
    let a01_snapshot = push_templates::load_paper_review_snapshot_real(&date).await;
    let d01_snapshot = push_templates::load_news_to_idea_snapshot_real(&hhmm).await;
    // BR-225: security identity 解析是异步统一 Gateway 调用，必须在进入
    // blocking 段之前完成。
    let p01_names = match stock_analysis::database::DatabaseManager::get()
        .get_latest_chain_clusters_strict()
        .and_then(|clusters| push_templates::preopen_head_codes(&clusters))
    {
        Ok(codes) => push_templates::resolve_preopen_head_names(&codes)
            .await
            .unwrap_or_else(|error| {
                log::warn!("[dry-run][P-01][BR-225] 头股名称回落解析失败: {error}");
                std::collections::HashMap::new()
            }),
        Err(error) => {
            log::warn!("[dry-run][P-01][BR-225] 头股代码集合不可用: {error}");
            std::collections::HashMap::new()
        }
    };
    tokio::task::spawn_blocking(move || {
        run_daily_pushes_dry_run_blocking(a01_snapshot, d01_snapshot, p01_names)
    })
    .await
    .map_err(|error| format!("dry-run blocking task failed: {error}"))?
}

fn run_daily_pushes_dry_run_blocking(
    a01_snapshot: Result<Option<push_templates::PaperReviewSnapshot>, String>,
    d01_snapshot: Result<push_templates::NewsToIdeaSnapshot, String>,
    p01_names: std::collections::HashMap<String, String>,
) -> Result<(), String> {
    use push_templates::{
        build_industry_chain_intraday_from_snapshot, build_intraday_market_from_snapshot,
        build_news_catalyst_from_snapshot, build_news_to_idea_from_snapshot,
        build_paper_review_from_snapshot, build_preopen_news_hot_from_db,
        load_industry_chain_snapshot_real, load_news_catalyst_snapshot_real,
        load_sector_snapshot_real, log_dispatcher_attempt,
    };

    use stock_analysis::database::DatabaseManager;

    let now = chrono::Local::now();

    let hhmm = now.format("%H:%M").to_string();

    let date = now.format("%Y-%m-%d").to_string();

    log::info!("[v14.0 dry-run] 模式启动 ({} {})", date, hhmm);
    let mut failures = Vec::new();

    // P-01 dry-run

    let db = DatabaseManager::get();
    match (
        db.get_latest_chain_clusters_strict(),
        db.get_latest_board_rotations_strict(),
    ) {
        (Ok(clusters), Ok(rotations)) if !clusters.is_empty() && !rotations.is_empty() => {
            match build_preopen_news_hot_from_db(&hhmm, &clusters, &rotations, &p01_names) {
                Ok(_params) => {
                    log_dispatcher_attempt("P-01-dry", true, clusters.len(), "");
                    log::info!("[dry-run] P-01 OK: {} clusters", clusters.len());
                }
                Err(error) => {
                    log_dispatcher_attempt("P-01-dry", false, 0, &error);
                    failures.push(format!("P-01 build: {error}"));
                }
            }
        }
        (Ok(_), Ok(_)) => {
            log_dispatcher_attempt("P-01-dry", false, 0, "no clusters/news");
            log::warn!("[dry-run] P-01 SKIP: no clusters/news");
        }
        (Err(error), _) | (_, Err(error)) => {
            log_dispatcher_attempt("P-01-dry", false, 0, &error);
            failures.push(format!("P-01 source: {error}"));
        }
    }

    // I-01 dry-run

    match load_sector_snapshot_real(&hhmm) {
        Ok(snapshot)
            if !snapshot.main_attack.is_empty()
                || !snapshot.tech_sub.is_empty()
                || !snapshot.power_sub.is_empty()
                || !snapshot.robot_sub.is_empty() =>
        {
            let _p = build_intraday_market_from_snapshot(&snapshot);
            log_dispatcher_attempt("I-01-dry", true, 3, "");
            log::info!(
                "[dry-run] I-01 OK: tech={} power={} robot={}",
                snapshot.tech_sub,
                snapshot.power_sub,
                snapshot.robot_sub
            );
        }
        Ok(_) => {
            log_dispatcher_attempt("I-01-dry", false, 0, "sector empty");
            log::warn!("[dry-run] I-01 SKIP: no sectors");
        }
        Err(error) => {
            log_dispatcher_attempt("I-01-dry", false, 0, &error);
            failures.push(format!("I-01 source: {error}"));
        }
    }

    // I-02/I-03/D-01/A-01 dry-run

    match load_news_catalyst_snapshot_real(&hhmm) {
        Ok(snapshot) if !snapshot.headline.is_empty() => {
            let _p = build_news_catalyst_from_snapshot(&snapshot);
            log_dispatcher_attempt("I-02-dry", true, snapshot.stocks.len(), "");
            log::info!("[dry-run] I-02 OK: {} stocks", snapshot.stocks.len());
        }
        Ok(_) => log_dispatcher_attempt("I-02-dry", false, 0, "snapshot empty"),
        Err(error) => {
            log_dispatcher_attempt("I-02-dry", false, 0, &error);
            failures.push(format!("I-02 source: {error}"));
        }
    }

    let s3 = load_industry_chain_snapshot_real(&hhmm);

    match s3 {
        Ok(snapshot) if !snapshot.chain.is_empty() => {
            let _p = build_industry_chain_intraday_from_snapshot(&snapshot);
            log_dispatcher_attempt("I-03-dry", true, snapshot.supplements.len() + 1, "");
            log::info!("[dry-run] I-03 OK: chain={}", snapshot.chain);
        }
        Ok(_) => log_dispatcher_attempt("I-03-dry", false, 0, "snapshot empty"),
        Err(error) => {
            log_dispatcher_attempt("I-03-dry", false, 0, &error);
            failures.push(format!("I-03 source: {error}"));
        }
    }

    match d01_snapshot {
        Ok(snapshot) if !snapshot.headline.is_empty() => {
            let _params = build_news_to_idea_from_snapshot(&snapshot);
            log_dispatcher_attempt("D-01-dry", true, snapshot.reasons.len(), "");
            log::info!(
                "[dry-run] D-01 OK: name={} code={}",
                snapshot.name,
                snapshot.code
            );
        }
        Ok(_) => log_dispatcher_attempt("D-01-dry", false, 0, "snapshot empty"),
        Err(error) => {
            log_dispatcher_attempt("D-01-dry", false, 0, &error);
            failures.push(format!("D-01 source: {error}"));
        }
    }

    match a01_snapshot {
        Ok(Some(snapshot)) => {
            let _params = build_paper_review_from_snapshot(&snapshot);
            log_dispatcher_attempt("A-01-dry", true, 1, "");
            log::info!(
                "[dry-run] A-01 OK: name={} pnl={:?}",
                snapshot.name,
                snapshot.pnl
            );
        }
        Ok(None) => log_dispatcher_attempt("A-01-dry", false, 0, "snapshot empty"),
        Err(error) => {
            log_dispatcher_attempt("A-01-dry", false, 0, &error);
            failures.push(format!("A-01 source: {error}"));
        }
    }

    log::info!("[v14.0 dry-run] 详见 data/dispatcher_log.jsonl");

    if failures.is_empty() {
        log::info!("[v14.0 dry-run] 完成 ({} {})", date, hhmm);
        Ok(())
    } else {
        log::error!(
            "[v14.0 dry-run] 失败 ({} {}) | {} 个 source/build failures",
            date,
            hhmm,
            failures.len()
        );
        Err(format!(
            "{} dispatcher source/build failures: {}",
            failures.len(),
            failures.join("; ")
        ))
    }
}

/// 按当前时间窗触发 active dispatcher

/// - 盘前 P-01 由常驻 scheduler/专属 compensation 拥有，本入口拒绝

/// - 10:30/11:00/14:30 → I-01/I-02/I-03/D-01/I-04 (盘中)

/// - 19:00 → A-01/A-10 (盘后复盘)

/// - 推送时刻由 `OpportunitySchedule::default()` 统一拥有

async fn run_daily_pushes() -> Result<(), String> {
    use stock_analysis::opportunity::scheduler::{OpportunitySchedule, PushWindow};

    // 推送时刻由 OpportunitySchedule::default() 统一拥有。

    let schedule = OpportunitySchedule::default();

    let now = chrono::Local::now();

    let hhmm = now.format("%H:%M").to_string();

    let date = now.format("%Y-%m-%d").to_string();

    let now_time = now.time();

    log::info!(
        "[v22] --push 模式启动 (当前 {} {}, 时刻由 OpportunitySchedule::default() 提供)",
        date,
        hhmm
    );

    // v22: 用 push_window() 判断当前时刻窗口 (替代 v17.6 写死 hour)

    let window = schedule.push_window(now_time);

    log::info!("[v22] 推送窗口: {:?}", window);

    if matches!(window, PushWindow::Outside) {
        log::warn!(
            "[v22] 当前时间 {} 不在 push 窗口内 (盘前 {} / 盘中 {:?} / 盘后 {}), 仅推 A-01/A-10 兜底",
            hhmm,
            schedule.push_preopen.format("%H:%M"),
            schedule
                .push_intraday
                .iter()
                .map(|time| time.format("%H:%M").to_string())
                .collect::<Vec<_>>(),
            schedule.push_evening.format("%H:%M"),
        );
    }

    let mut effects = manual_push::RealManualPushEffects;
    manual_push::run_manual_push(
        manual_push::ManualPushContext {
            window,
            date: &date,
            hhmm: &hhmm,
        },
        &mut effects,
    )
    .await
}

// ============= v12 PR1-1.7: AccountMode 评估钩子 =============

/// v41: 共享 banner 状态 (v12 §14.0.1 动态化)

/// 周期调 evaluate_account_mode_hook + evaluate_data_mode_hook 写最新 banner

/// 需要账户/数据模式的 dispatcher 在构造 banner 时从这里读

pub static LATEST_BANNER: Lazy<std::sync::Mutex<Option<push_templates::BannerCtx>>> =
    Lazy::new(|| std::sync::Mutex::new(None));

// Bound only after the monitor owns its singleton lease. Unit tests never run
// main and therefore cannot publish a production operational health snapshot.
static HEALTH_SNAPSHOT_OWNER: Lazy<std::sync::Mutex<Option<(bool, String)>>> =
    Lazy::new(|| std::sync::Mutex::new(None));
static HEALTH_SNAPSHOT_WRITE_LOCK: Lazy<std::sync::Mutex<health_cmd::EvaluationTimes>> =
    Lazy::new(|| std::sync::Mutex::new(health_cmd::EvaluationTimes::default()));

/// Read the latest fully evaluated banner.
///
/// Before both account and data health have been evaluated there is no truthful
/// banner to return. Callers must skip the affected push instead of displaying
/// a fabricated Normal/Full/zero state.
pub fn current_banner() -> Result<push_templates::BannerCtx, String> {
    LATEST_BANNER
        .lock()
        .map_err(|_| "latest banner lock poisoned".to_string())?
        .clone()
        .ok_or_else(|| "latest banner unavailable before real health evaluation".to_string())
}

fn current_banner_for(context: &str) -> Option<push_templates::BannerCtx> {
    match current_banner() {
        Ok(banner) => Some(banner),
        Err(error) => {
            log::error!("[{context}] push skipped because banner is unavailable: {error}");
            None
        }
    }
}

/// Assemble a complete real-data T-16 batch before the first dispatch.
async fn dispatch_st_price_limit_batch(hhmm: &str) -> Result<usize, String> {
    let positions = stock_analysis::portfolio::get_st_positions()?;
    if positions.is_empty() {
        return Ok(0);
    }

    let mut prepared = Vec::with_capacity(positions.len());
    for position in positions {
        let code = position.code.clone();
        let quote =
            tokio::task::spawn_blocking(move || stock_analysis::broker::execution_quote(&code))
                .await
                .map_err(|error| format!("T-16 quote task failed for {}: {error}", position.code))?
                .map_err(|error| format!("T-16 quote rejected for {}: {error}", position.code))?;
        let holding_qty = u32::try_from(position.shares)
            .map_err(|_| format!("T-16 holding quantity overflow for {}", position.code))?;
        let (new_stop, new_take_profit) =
            push_templates::recalculate_st_risk_levels(position.cost_price, 0.10)?;
        let st_type = if position.star_st {
            push_templates::StType::StarST
        } else {
            push_templates::StType::ST
        };
        prepared.push((
            position,
            quote.price,
            holding_qty,
            new_stop,
            new_take_profit,
            st_type,
        ));
    }

    let mut pushed = 0;
    for (position, now_price, holding_qty, new_stop, new_take_profit, st_type) in prepared {
        let outcome = push_templates::dispatch_st_price_limit_changed(
            hhmm,
            &position.name,
            &position.code,
            st_type,
            0.05,
            0.10,
            holding_qty,
            position.cost_price,
            now_price,
            Some(new_stop),
            Some(new_take_profit),
        )
        .await;
        // 重试可越过已成功前缀: 同 occurrence 且同事实字节 → decision_identity
        // 回放返回 Pushed (durable 层无 Deduped 状态); Deduped 臂为防御性分支
        // (与其他 counted dispatcher 的成功集合一致)。若事实漂移 (now_price 变)
        // 则新 decision_identity 命中 Rolling 冷却头 → Denied → 仍在首票中止 —
        // 内容寻址 86400s 的固有语义, 严格优于旧 L4 (旧路径对任何同日内重试全挡)。
        match outcome {
            crate::notify::PushOutcome::Pushed | crate::notify::PushOutcome::Deduped => {
                pushed += 1;
            }
            other => {
                return Err(format!(
                    "T-16 dispatch rejected after {pushed} successes for {}: {other:?}",
                    position.code
                ));
            }
        }
    }
    Ok(pushed)
}

fn evaluated_data_health() -> Result<stock_analysis::monitor::data_mode::DataHealth, String> {
    use stock_analysis::monitor::data_mode::{current_data_health_input, evaluate as dm_evaluate};

    let input = current_data_health_input(120, 600)?;
    Ok(dm_evaluate(&input, None))
}

struct AccountModeMetricsBatch {
    metrics: stock_analysis::risk::account_mode::PortfolioMetrics,
    account_fact: Option<push_templates::AccountSnapshotFact>,
}

impl AccountModeMetricsBatch {
    fn incomplete() -> Self {
        Self {
            metrics: stock_analysis::risk::account_mode::PortfolioMetrics::incomplete(),
            account_fact: None,
        }
    }
}

fn build_banner(
    batch: &AccountModeMetricsBatch,
    account_mode: stock_analysis::risk::action_gate::AccountMode,
    data_health: &stock_analysis::monitor::data_mode::DataHealth,
) -> push_templates::BannerCtx {
    let account_mode = match account_mode {
        stock_analysis::risk::action_gate::AccountMode::Normal => {
            push_templates::AccountMode::Normal
        }
        stock_analysis::risk::action_gate::AccountMode::ReduceOnly => {
            push_templates::AccountMode::ReduceOnly
        }
        stock_analysis::risk::action_gate::AccountMode::Frozen => {
            push_templates::AccountMode::Frozen
        }
    };
    let data_mode = match data_health.mode {
        stock_analysis::monitor::data_mode::DataMode::Full => push_templates::DataMode::Full,
        stock_analysis::monitor::data_mode::DataMode::Degraded => {
            push_templates::DataMode::Degraded
        }
        stock_analysis::monitor::data_mode::DataMode::Unsafe => push_templates::DataMode::Unsafe,
    };
    let data_missing_note = (!data_health.missing.is_empty()).then(|| {
        data_health
            .missing
            .iter()
            .map(|capability| capability.label())
            .collect::<Vec<_>>()
            .join("/")
    });

    push_templates::BannerCtx {
        account_mode,
        total_pos: batch.metrics.total_pos_cheng,
        today_pnl: batch.metrics.today_pnl_pct,
        account_metrics_complete: batch.metrics.is_complete(),
        account_fact: batch.account_fact.clone(),
        data_mode,
        data_missing_note,
    }
}

#[cfg(test)]
mod tests_account_banner_values {
    use super::{build_banner, current_day_pnl_pct, push_templates, AccountModeMetricsBatch};
    use stock_analysis::monitor::data_mode::{DataHealth, DataMode};
    use stock_analysis::risk::account_mode::PortfolioMetrics;
    use stock_analysis::risk::action_gate::AccountMode;

    #[test]
    fn build_banner_keeps_only_supplied_metric_values() {
        let cases = [
            (
                PortfolioMetrics::complete(1.25, 2, 6),
                AccountMode::Normal,
                DataMode::Full,
                Some(6),
                Some(1.25),
                true,
            ),
            (
                PortfolioMetrics::incomplete(),
                AccountMode::ReduceOnly,
                DataMode::Degraded,
                None,
                None,
                false,
            ),
            (
                PortfolioMetrics {
                    today_pnl_pct: Some(-2.5),
                    consecutive_stop_loss_n: None,
                    total_pos_cheng: Some(7),
                },
                AccountMode::Frozen,
                DataMode::Unsafe,
                Some(7),
                Some(-2.5),
                false,
            ),
        ];

        for (metrics, account_mode, data_mode, total_pos, today_pnl, complete) in cases {
            let account_mode_label = match account_mode {
                AccountMode::Normal => "Normal",
                AccountMode::ReduceOnly => "ReduceOnly",
                AccountMode::Frozen => "Frozen",
            };
            let data_health = DataHealth {
                mode: data_mode,
                missing: Vec::new(),
                prev_mode: None,
                eta: None,
            };
            let banner = build_banner(
                &AccountModeMetricsBatch {
                    metrics,
                    account_fact: None,
                },
                account_mode,
                &data_health,
            );

            assert_eq!(banner.total_pos, total_pos);
            assert_eq!(banner.today_pnl, today_pnl);
            assert_eq!(banner.account_metrics_complete, complete);
            assert_eq!(banner.account_mode.label(), account_mode_label);
            assert_eq!(banner.data_mode.label(), data_mode.label());
        }
    }

    #[test]
    fn build_banner_carries_the_metric_snapshots_fact_date_and_source() {
        let batch = AccountModeMetricsBatch {
            metrics: PortfolioMetrics::complete(0.3, 0, 5),
            account_fact: Some(push_templates::AccountSnapshotFact {
                effective_at: chrono::DateTime::parse_from_rfc3339("2026-09-21T15:00:00+08:00")
                    .expect("account snapshot time"),
                source: "TEST_CODE_USER_CONFIRMED".to_string(),
                paper_account: None,
            }),
        };
        let banner = build_banner(
            &batch,
            AccountMode::Normal,
            &DataHealth {
                mode: DataMode::Full,
                missing: Vec::new(),
                prev_mode: None,
                eta: None,
            },
        );

        let rendered = banner.render();
        assert!(rendered.contains("2026-09-21截图日盈亏+0.3%"), "{rendered}");
        assert!(
            rendered.contains("source=TEST_CODE_USER_CONFIRMED"),
            "{rendered}"
        );
    }

    #[test]
    fn historical_snapshot_cannot_supply_current_day_risk_pnl() {
        let friday = chrono::DateTime::parse_from_rfc3339("2026-09-18T15:00:00+08:00")
            .expect("friday snapshot");
        let monday = chrono::DateTime::parse_from_rfc3339("2026-09-21T09:00:00+08:00")
            .expect("monday evaluation");
        assert_eq!(current_day_pnl_pct(friday, friday, -1.5), Some(-1.5));
        assert_eq!(current_day_pnl_pct(friday, monday, -1.5), None);
        let metrics = PortfolioMetrics {
            today_pnl_pct: current_day_pnl_pct(friday, monday, -1.5),
            consecutive_stop_loss_n: Some(0),
            total_pos_cheng: Some(5),
        };
        assert!(!metrics.is_complete());
        let evaluation =
            stock_analysis::risk::account_mode::evaluate(&metrics, None, &Default::default());
        assert_eq!(evaluation.mode, AccountMode::ReduceOnly);
    }

    #[test]
    fn account_fact_day_uses_shanghai_time_for_offset_timestamps() {
        let snapshot_utc =
            chrono::DateTime::parse_from_rfc3339("2026-09-21T16:30:00Z").expect("UTC account fact");
        let evaluation = chrono::DateTime::parse_from_rfc3339("2026-09-22T09:00:00+08:00")
            .expect("Shanghai evaluation");
        assert_eq!(
            current_day_pnl_pct(snapshot_utc, evaluation, 0.3),
            Some(0.3)
        );
    }
}

fn store_banner(
    banner: push_templates::BannerCtx,
    evaluation: health_cmd::EvaluationUpdate,
) -> Result<(), String> {
    let mut times = HEALTH_SNAPSHOT_WRITE_LOCK
        .lock()
        .map_err(|_| "health snapshot write lock poisoned".to_string())?;
    let banner = {
        let mut latest = LATEST_BANNER
            .lock()
            .map_err(|_| "latest banner lock poisoned".to_string())?;
        let merged = times.merge_banner(latest.as_ref(), banner, evaluation);
        *latest = Some(merged.clone());
        merged
    };
    let owner = match HEALTH_SNAPSHOT_OWNER.lock() {
        Ok(owner) => owner.clone(),
        Err(_) => {
            log::error!("[health] snapshot owner lock poisoned");
            None
        }
    };
    if let Some((test_mode, boot_id)) = owner {
        if let Err(error) = health_cmd::write_banner_snapshot(test_mode, &boot_id, &banner, *times)
        {
            log::error!("[health] operational banner snapshot unavailable: {error}");
        }
    }
    Ok(())
}

fn publish_raw_news_source_recovery(
    registry: &stock_analysis::news::aggregator::raw_v2::GlobalNewsSourceRegistry,
) {
    let owner = match HEALTH_SNAPSHOT_OWNER.lock() {
        Ok(owner) => owner.clone(),
        Err(_) => {
            log::error!("[health] raw news source snapshot owner lock poisoned");
            return;
        }
    };
    if let Some((test_mode, boot_id)) = owner {
        if let Err(error) =
            health_cmd::write_raw_news_source_snapshot(test_mode, &boot_id, registry)
        {
            log::error!("[health] raw news source recovery snapshot unavailable: {error}");
        }
    }
}

/// 最近交易日（今天若周一至五则为今天，否则回溯到上一工作日）。
fn latest_trading_date(today: chrono::NaiveDate) -> chrono::NaiveDate {
    use chrono::Datelike;
    let mut day = today;
    loop {
        match day.weekday() {
            chrono::Weekday::Sat | chrono::Weekday::Sun => {
                day = day.pred_opt().expect("date before year 1");
            }
            _ => return day,
        }
    }
}

#[derive(Default)]
struct SnapshotReminderGate {
    last_confirmed: Option<chrono::NaiveDate>,
    in_flight: Option<chrono::NaiveDate>,
}

impl SnapshotReminderGate {
    fn try_begin(&mut self, today: chrono::NaiveDate) -> bool {
        if self
            .last_confirmed
            .is_some_and(|confirmed| confirmed >= today)
            || self.in_flight.is_some()
        {
            return false;
        }
        self.in_flight = Some(today);
        true
    }

    fn finish(&mut self, today: chrono::NaiveDate, confirmed: bool) {
        if confirmed
            && self
                .last_confirmed
                .is_none_or(|last_confirmed| today > last_confirmed)
        {
            self.last_confirmed = Some(today);
        }
        if self.in_flight == Some(today) {
            self.in_flight = None;
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SnapshotReminderAttempt {
    AlreadyHandled,
    ExistingClaim {
        decision_identity: String,
        state: stock_analysis::durable_delivery::DecisionState,
    },
    PreflightFailed(String),
    Sent(notify::PushOutcome),
}

/// The in-process gate serializes startup and timer. The durable claim check
/// follows that reservation. An existing claim blocks a second preparation,
/// including after restart when the in-process gate has been reset.
async fn dispatch_snapshot_reminder_with_claim<Inspect, InspectFuture, Send, SendFuture>(
    gate: &std::sync::Mutex<SnapshotReminderGate>,
    today: chrono::NaiveDate,
    inspect: Inspect,
    send: Send,
) -> SnapshotReminderAttempt
where
    Inspect: FnOnce() -> InspectFuture,
    InspectFuture: std::future::Future<
        Output = Result<
            Option<crate::durable_delivery_runtime::BusinessDateOnceDispatchEvidence>,
            String,
        >,
    >,
    Send: FnOnce() -> SendFuture,
    SendFuture: std::future::Future<Output = notify::PushOutcome>,
{
    if !gate
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .try_begin(today)
    {
        return SnapshotReminderAttempt::AlreadyHandled;
    }
    let claim = match inspect().await {
        Ok(claim) => claim,
        Err(error) => {
            gate.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .finish(today, false);
            return SnapshotReminderAttempt::PreflightFailed(error);
        }
    };
    if let Some(claim) = claim {
        let confirmed = claim.state == stock_analysis::durable_delivery::DecisionState::Delivered
            && claim.authoritative_receipt_sha256.is_some();
        gate.lock()
            .unwrap_or_else(|error| error.into_inner())
            .finish(today, confirmed);
        if claim.state == stock_analysis::durable_delivery::DecisionState::Delivered && !confirmed {
            return SnapshotReminderAttempt::PreflightFailed(
                "Delivered snapshot reminder claim has no authoritative receipt".to_owned(),
            );
        }
        return SnapshotReminderAttempt::ExistingClaim {
            decision_identity: claim.decision_identity,
            state: claim.state,
        };
    }
    let outcome = send().await;
    gate.lock()
        .unwrap_or_else(|error| error.into_inner())
        .finish(today, periodic_delivery_confirmed(&outcome));
    SnapshotReminderAttempt::Sent(outcome)
}

/// 任务#3: 持仓快照过期检查 — BR-234b 后快照过期时系统自动估值（持仓×实时价），
/// 快照的唯一用途是反映真实持仓变动。连续 5 个交易日无新快照 → 推送提醒
/// （低频率交易者一周一检；1-4 个交易日仅日志）。触发点: 启动时 + 每日 15:10。
/// 每日最多推 1 次（静态日期和 durable claim 去重）；快照新鲜或无记录时仅日志，不出声推送。
async fn check_snapshot_staleness_and_notify() {
    use stock_analysis::database::user_account_summary;
    let Some(summary) = user_account_summary::latest().ok().flatten() else {
        log::warn!("[快照提醒] user_account_summary 无记录 — 从未上传快照，跳过提醒");
        return;
    };
    let today = chrono::Local::now().date_naive();
    let last_trading = latest_trading_date(today);
    let Ok(snapshot_date) =
        chrono::NaiveDate::parse_from_str(&summary.effective_at[..10], "%Y-%m-%d")
    else {
        log::warn!(
            "[快照提醒] effective_at 解析失败: {}（格式应为 YYYY-MM-DDTHH:MM:SS+08:00）",
            summary.effective_at
        );
        return;
    };
    if snapshot_date >= last_trading {
        log::debug!("[快照提醒] 快照新鲜: effective_at={}", summary.effective_at);
        return;
    }
    // 累计过期交易日数 ≥ 5 才提醒（BR-234b：未传时系统已自动估值，无需每日打扰）
    let days_behind = trading_days_since(snapshot_date, last_trading);
    if days_behind < 5 {
        log::debug!(
            "[快照提醒] 快照过期 {days_behind} 个交易日（<5 不提醒）：系统按持仓×实时价自动估值中"
        );
        return;
    }
    // BR-116: 短锁串行化启动与定时入口，随后只读检查当日 durable claim。
    // 只有尚无 claim 才准备投递；已持久化的失败或不确定结果必须留待人工裁定。
    static LAST: std::sync::Mutex<SnapshotReminderGate> =
        std::sync::Mutex::new(SnapshotReminderGate {
            last_confirmed: None,
            in_flight: None,
        });
    let occurrence_identity = format!("snapshot-stale:{today}");
    let attempt = dispatch_snapshot_reminder_with_claim(
        &LAST,
        today,
        || async {
            crate::durable_delivery_runtime::inspect_business_date_once_claim(
                today,
                stock_analysis::durable_delivery::PushKind::SnapshotStale,
                stock_analysis::durable_delivery::DeliverySubKind::None,
                "GLOBAL",
                &occurrence_identity,
            )
            .await
        },
        || async {
            let text = crate::push_templates::render_snapshot_stale(
                days_behind,
                &summary.effective_at,
                summary.total_assets,
            );
            log::warn!("[快照提醒] {}", text);
            // Counted BusinessDateOnce, retry_authorized=false. The durable claim
            // preflight above keeps a later entry from preparing a second intent.
            match crate::push_templates::build_snapshot_stale_counted_binding(
                today,
                days_behind,
                &summary.effective_at,
                summary.total_assets,
            )
            .and_then(|binding| {
                crate::presentation_registry::acquire_token(
                    "T-20-snapshot-stale",
                    PushKind::SnapshotStale,
                    "snapshot_stale_dispatcher",
                    "render_snapshot_stale",
                )
                .map(|token| (token, binding))
            }) {
                Ok((token, binding)) => {
                    crate::notify::push_counted_with_binding(token, &text, None, binding).await
                }
                Err(reason) => {
                    log::error!("[快照提醒][BR-196] counted 准备失败: {reason}");
                    crate::notify::PushOutcome::Denied(reason)
                }
            }
        },
    )
    .await;
    match attempt {
        SnapshotReminderAttempt::AlreadyHandled => {}
        SnapshotReminderAttempt::ExistingClaim {
            decision_identity,
            state,
        } => {
            log::info!(
                "[快照提醒] 当日 durable claim 已存在，跳过重复准备: decision={decision_identity} state={state:?}"
            );
        }
        SnapshotReminderAttempt::PreflightFailed(error) => {
            log::error!("[快照提醒] durable claim 只读检查失败，跳过投递: {error}");
        }
        SnapshotReminderAttempt::Sent(outcome) => {
            if !periodic_delivery_confirmed(&outcome) {
                log::warn!("[快照提醒] 推送未投递: {:?}", outcome);
            }
        }
    }
}

/// (start, end] 区间内的交易日数（排除周末；不含 start 当天，含 end）。
fn trading_days_since(start: chrono::NaiveDate, end: chrono::NaiveDate) -> i64 {
    use chrono::Datelike;
    let mut days = 0;
    let mut day = start;
    while day < end {
        day = day.succ_opt().expect("date overflow");
        if !matches!(day.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun) {
            days += 1;
        }
    }
    days
}

/// 用户确认账户快照只陈述自身时间点的事实；估值日期和市值不改变账户口径。
fn closing_valuation_account_note(
    account: &stock_analysis::database::user_account_summary::UserAccountSummary,
    _valuation_price_date: chrono::NaiveDate,
    _valuation_market_value: Option<f64>,
) -> String {
    push_templates::format_user_confirmed_account_note(account)
}

fn refresh_closing_valuation_note() {
    let china_offset = chrono::FixedOffset::east_opt(8 * 60 * 60).expect("valid China offset");
    let observed_at = chrono::Utc::now()
        .with_timezone(&china_offset)
        .naive_local();
    let target_price_date = stock_analysis::calendar::latest_completed_trading_day_at(observed_at);

    let account = stock_analysis::database::user_account_summary::latest();
    let compared_position =
        stock_analysis::database::user_position_snapshot::latest_user_position_snapshot();
    let valuation = stock_analysis::database::closing_valuation::persisted_valuation_view_for_date(
        target_price_date,
    );
    let rechecked_position =
        stock_analysis::database::user_position_snapshot::latest_user_position_snapshot();

    if account.is_err() {
        log::warn!("[BR-147] account summary read failed");
    }
    if compared_position.is_err() {
        log::warn!("[BR-147] compared position snapshot read failed");
    }
    if valuation.is_err() {
        log::warn!("[BR-147] target-date closing valuation read failed");
    }
    if rechecked_position.is_err() {
        log::warn!("[BR-147] rechecked position snapshot read failed");
    }

    let note = push_templates::format_bound_closing_valuation_note(
        account.as_ref().ok().and_then(|value| value.as_ref()),
        compared_position
            .as_ref()
            .map(|value| value.as_ref())
            .map_err(|_| "position_snapshot_read_failed"),
        rechecked_position
            .as_ref()
            .map(|value| value.as_ref())
            .map_err(|_| "position_snapshot_recheck_failed"),
        valuation
            .as_ref()
            .map(|value| value.as_ref())
            .map_err(|_| "closing_valuation_read_failed"),
        target_price_date,
    );
    push_templates::set_closing_valuation_note(Some(note));
}

#[cfg(test)]
mod tests_br236_valuation_note {
    use super::closing_valuation_account_note;
    use chrono::NaiveDate;

    /// 快照 8/10 确认 -426.05；后续估值输入不改变该快照事实。
    #[test]
    fn stale_snapshot_keeps_dated_pnl_without_market_value_subtraction() {
        let account = stock_analysis::database::user_account_summary::UserAccountSummary {
            effective_at: "2026-08-10T15:00:00+08:00".to_string(),
            total_assets: 50269.0,
            securities_market_value: 50269.0,
            available_cash: 0.0,
            position_ratio_pct: 67.2,
            daily_pnl: -426.05,
            source: "user_upload".to_string(),
        };
        let note = closing_valuation_account_note(
            &account,
            NaiveDate::from_ymd_opt(2026, 8, 11).expect("date"),
            Some(49399.0),
        );
        assert!(note.contains("2026-08-10T15:00:00+08:00"), "{note}");
        assert!(note.contains("source=user_upload"), "{note}");
        assert!(note.contains("2026-08-10 当日盈亏 -426.05"), "{note}");
        assert!(note.contains("截至快照，非实时账户"), "{note}");
        assert!(!note.contains("-870.00"), "{note}");
        assert!(!note.contains("自算"), "{note}");
        assert!(!note.contains("昨日"), "{note}");
    }

    /// 同日（快照 8/10 确认 -426.05，估值日 8/10）→ 用确认值
    #[test]
    fn same_day_snapshot_uses_confirmed_pnl() {
        let account = stock_analysis::database::user_account_summary::UserAccountSummary {
            effective_at: "2026-08-10T15:00:00+08:00".to_string(),
            total_assets: 50269.0,
            securities_market_value: 50269.0,
            available_cash: 0.0,
            position_ratio_pct: 67.2,
            daily_pnl: -426.05,
            source: "user_upload".to_string(),
        };
        let note = closing_valuation_account_note(
            &account,
            NaiveDate::from_ymd_opt(2026, 8, 10).expect("date"),
            Some(44741.0),
        );
        assert!(note.contains("2026-08-10T15:00:00+08:00"), "{note}");
        assert!(note.contains("source=user_upload"), "{note}");
        assert!(note.contains("2026-08-10 当日盈亏 -426.05"), "{note}");
        assert!(note.contains("截至快照，非实时账户"), "{note}");
        assert!(!note.contains("昨日"), "{note}");
    }

    /// 快照新于估值日（当天新上传快照，估值还是昨天）→ 确认值
    #[test]
    fn newer_snapshot_uses_confirmed_pnl() {
        let account = stock_analysis::database::user_account_summary::UserAccountSummary {
            effective_at: "2026-08-12T09:00:00+08:00".to_string(),
            total_assets: 48000.0,
            securities_market_value: 47000.0,
            available_cash: 1000.0,
            position_ratio_pct: 97.9,
            daily_pnl: 123.45,
            source: "user_upload".to_string(),
        };
        let note = closing_valuation_account_note(
            &account,
            NaiveDate::from_ymd_opt(2026, 8, 11).expect("date"),
            Some(49399.0),
        );
        assert!(note.contains("2026-08-12T09:00:00+08:00"), "{note}");
        assert!(note.contains("source=user_upload"), "{note}");
        assert!(note.contains("2026-08-12 当日盈亏 +123.45"), "{note}");
        assert!(note.contains("截至快照，非实时账户"), "{note}");
        assert!(!note.contains("昨日"), "{note}");
    }

    /// 估值市值缺失不抹掉独立、有效的账户快照事实。
    #[test]
    fn missing_valuation_keeps_independent_dated_account_pnl() {
        let account = stock_analysis::database::user_account_summary::UserAccountSummary {
            effective_at: "2026-08-10T15:00:00+08:00".to_string(),
            total_assets: 50269.0,
            securities_market_value: 50269.0,
            available_cash: 0.0,
            position_ratio_pct: 67.2,
            daily_pnl: -426.05,
            source: "user_upload".to_string(),
        };
        let note = closing_valuation_account_note(
            &account,
            NaiveDate::from_ymd_opt(2026, 8, 11).expect("date"),
            None,
        );
        assert!(note.contains("2026-08-10T15:00:00+08:00"), "{note}");
        assert!(note.contains("source=user_upload"), "{note}");
        assert!(note.contains("2026-08-10 当日盈亏 -426.05"), "{note}");
        assert!(note.contains("截至快照，非实时账户"), "{note}");
        assert!(!note.contains("自算"), "{note}");
    }

    /// effective_at 非标准格式 → 明确不可用，不泄露无法可靠定日的数值。
    #[test]
    fn malformed_effective_at_is_explicitly_unavailable() {
        let account = stock_analysis::database::user_account_summary::UserAccountSummary {
            effective_at: "garbage".to_string(),
            total_assets: 50269.0,
            securities_market_value: 50269.0,
            available_cash: 0.0,
            position_ratio_pct: 67.2,
            daily_pnl: -426.05,
            source: "user_upload".to_string(),
        };
        let note = closing_valuation_account_note(
            &account,
            NaiveDate::from_ymd_opt(2026, 8, 11).expect("date"),
            Some(49399.0),
        );
        assert_eq!(note, "用户确认账户摘要不可用：快照时间格式无效");
        assert!(!note.contains("67.2"), "{note}");
        assert!(!note.contains("-426.05"), "{note}");
        assert!(!note.contains("昨日"), "{note}");
        assert!(!note.contains("当日"), "{note}");

        let invalid_time = stock_analysis::database::user_account_summary::UserAccountSummary {
            effective_at: "2026-08-10Tnot-rfc3339".to_string(),
            ..account
        };
        assert_eq!(
            closing_valuation_account_note(
                &invalid_time,
                NaiveDate::from_ymd_opt(2026, 8, 11).expect("date"),
                Some(49399.0),
            ),
            "用户确认账户摘要不可用：快照时间格式无效"
        );
    }

    #[test]
    fn historical_snapshot_pnl_keeps_its_effective_date() {
        let account = stock_analysis::database::user_account_summary::UserAccountSummary {
            effective_at: "2026-09-14T18:50:00+08:00".to_string(),
            total_assets: 10_000.0,
            securities_market_value: 6_000.0,
            available_cash: 4_000.0,
            position_ratio_pct: 60.0,
            daily_pnl: -12.50,
            source: "TEST_CODE_USER_CONFIRMED".to_string(),
        };
        let note = closing_valuation_account_note(
            &account,
            NaiveDate::from_ymd_opt(2026, 9, 11).expect("TEST_CODE price date"),
            Some(6_000.0),
        );
        assert!(
            note.contains("2026-09-14T18:50:00+08:00"),
            "historical snapshot timestamp must be explicit: {note}"
        );
        assert!(note.contains("source=TEST_CODE_USER_CONFIRMED"), "{note}");
        assert!(note.contains("2026-09-14 当日盈亏 -12.50"), "{note}");
        assert!(!note.contains("昨日盈亏"), "{note}");
        assert!(!note.contains("自算"), "{note}");
    }
}

/// v41 + v51: 周期刷新 banner (从 AccountMode + DataMode 评估结果合并)

///   - v51: DataMode 也走真值 (调 dm_evaluate, 不是写死 Full)

pub async fn refresh_banner_state() -> Result<(), String> {
    // 1. 并发调 AccountMode 评估 + prev_mode 查询 (review #14: 原串行 await 浪费 DB RT)

    let (am_metrics_res, prev_mode_res) = tokio::join!(
        tokio::task::spawn_blocking(compute_account_mode_metrics_blocking),
        tokio::task::spawn_blocking(
            stock_analysis::database::account_mode_log::latest_account_mode_change,
        ),
    );

    let batch = match am_metrics_res {
        Ok(Ok(m)) => m,
        Ok(Err(error)) => {
            log::warn!("[AccountMode][BR-103] metrics unavailable; retaining explicit incomplete banner: {error}");
            AccountModeMetricsBatch::incomplete()
        }
        Err(error) => {
            log::warn!("[AccountMode][BR-103] metrics worker unavailable; retaining explicit incomplete banner: {error}");
            AccountModeMetricsBatch::incomplete()
        }
    };

    let prev_mode = match prev_mode_res {
        Ok(Ok(Some(row))) => Some(
            parse_mode_label(&row.new_mode)
                .ok_or_else(|| format!("invalid persisted AccountMode label: {}", row.new_mode))?,
        ),
        Ok(Ok(None)) => None,
        Ok(Err(error)) => return Err(format!("AccountMode state lookup failed: {error}")),
        Err(error) => return Err(format!("AccountMode state lookup join failed: {error}")),
    };

    let thresholds = stock_analysis::config::get_risk_config()
        .account_mode
        .to_thresholds();
    let account_mode =
        stock_analysis::risk::account_mode::evaluate(&batch.metrics, prev_mode, &thresholds).mode;
    let account_at = chrono::Utc::now();
    let data_health = evaluated_data_health()?;
    let data_at = chrono::Utc::now();
    if !batch.metrics.is_complete() {
        refresh_closing_valuation_note();
    }
    store_banner(
        build_banner(&batch, account_mode, &data_health),
        health_cmd::EvaluationUpdate::AccountAndData {
            account_at,
            data_at,
        },
    )?;
    Ok(())
}

/// v60 (F10): refresh_banner_state 复用版 — 接受已算的 metrics, 避免重复 DB 查询

///   - 旧 refresh_banner_state: 每次调都重新算 metrics (2x spawn_blocking)

///   - 新 refresh_banner_state_with_metrics: 复用 caller 算好的 metrics, 1x dm_evaluate

///   - 由 evaluate_account_mode_hook 调用 (caller 已有 metrics, 复用)

async fn refresh_banner_state_with_metrics(
    batch: &AccountModeMetricsBatch,

    lib_mode: stock_analysis::risk::action_gate::AccountMode,
    account_at: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    let data_health = evaluated_data_health()?;
    let data_at = chrono::Utc::now();
    // BR-147: this is the only banner path the live monitor and `--review`
    // actually take. Without refreshing the note here the cached slot stays
    // None for the whole process, so a persisted valuation is rendered as
    // "收盘估值不可用" — reporting known data as missing.
    if !batch.metrics.is_complete() {
        refresh_closing_valuation_note();
    }
    store_banner(
        build_banner(batch, lib_mode, &data_health),
        health_cmd::EvaluationUpdate::AccountAndData {
            account_at,
            data_at,
        },
    )
}

/// v12 PR1-1.7: 在 monitor 主循环调用, 重算 AccountMode 并按需推 T-01.

///

/// 触发点:

///   - 启动后第一轮 (startup=true) — 恢复 DB 末次状态 + 推送状态变更 (若有)

///   - 每个 tick (startup=false) — 重算 metrics, 触发变更即推 T-01

///

/// v41: 同时调 refresh_banner_state 更新共享 banner

///

/// 不触碰 veto_chain (v12.2 §2.4 + PR1 硬约束).

/// 失败不阻塞主循环 (fire-and-forget log).

async fn evaluate_account_mode_hook(startup: bool) -> bool {
    use stock_analysis::database::account_mode_log::latest_account_mode_change;

    // 1. 装 metrics

    let batch = match tokio::task::spawn_blocking(compute_account_mode_metrics_blocking).await {
        Ok(Ok(m)) => m,

        Ok(Err(e)) => {
            log::warn!(
                "[AccountMode-hook][BR-108] metrics unavailable; evaluate conservatively: {}",
                e
            );
            AccountModeMetricsBatch::incomplete()
        }

        Err(e) => {
            log::warn!(
                "[AccountMode-hook][BR-108] metrics task failed; evaluate conservatively: {:?}",
                e
            );
            AccountModeMetricsBatch::incomplete()
        }
    };
    let metrics = &batch.metrics;

    // 2. 恢复 prev (从 DB 末次变更记录)

    let latest = match tokio::task::spawn_blocking(latest_account_mode_change).await {
        Ok(Ok(row)) => row,

        Ok(Err(e)) => {
            log::error!("[AccountMode-hook] latest_account_mode_change 失败: {}", e);
            return false;
        }

        Err(e) => {
            log::error!("[AccountMode-hook] spawn_blocking join 失败: {:?}", e);
            return false;
        }
    };
    let prev = match latest.as_ref() {
        Some(row) => match parse_mode_label(&row.new_mode) {
            Some(mode) => Some(mode),
            None => {
                log::error!(
                    "[AccountMode-hook] persisted mode label invalid: {:?}",
                    row.new_mode
                );
                return false;
            }
        },
        None => None,
    };

    // 3. Evaluate the real account state before constructing the banner. A
    // missing previous row means "first evaluation", not Normal.
    let thresholds = stock_analysis::config::get_risk_config()
        .account_mode
        .to_thresholds();
    let now_local = chrono::Local::now().time();
    let evaluation = stock_analysis::risk::account_mode::evaluate_with_reset(
        metrics,
        prev,
        &thresholds,
        now_local,
    );
    let evaluated_mode = evaluation.mode;
    let account_at = chrono::Utc::now();

    if let Err(error) = refresh_banner_state_with_metrics(&batch, evaluated_mode, account_at).await
    {
        log::error!("[AccountMode-hook] banner evaluation failed: {error}");
        return false;
    }
    let banner = match current_banner() {
        Ok(banner) => banner,
        Err(error) => {
            log::error!("[AccountMode-hook] evaluated banner unavailable: {error}");
            return false;
        }
    };

    // 4. 评估 + 推

    if startup {
        log::info!(
            "[AccountMode-hook] 启动评估 prev={:?} → 调 push_account_mode_change",
            prev
        );
    }

    let notification = match push_templates::push_account_mode_change(
        metrics,
        prev,
        latest.as_ref(),
        Some(&banner),
        &evaluation,
    )
    .await
    {
        Ok(result) => result,
        Err(error) => {
            log::warn!(
                "[AccountMode-hook] push_account_mode_change 失败: {}",
                error
            );
            return false;
        }
    };
    if !notification.is_confirmed() {
        log::warn!(
            "[AccountMode-hook][BR-116] notification unconfirmed: {:?}",
            notification
        );
        return false;
    }

    // Refresh once more after the orchestration so the shared state remains
    // aligned even when a reset transition was persisted during this call.
    if let Err(error) = refresh_banner_state_with_metrics(&batch, evaluated_mode, account_at).await
    {
        log::error!("[AccountMode-hook] final banner refresh failed: {error}");
        return false;
    }
    true
}

fn parse_mode_label(label: &str) -> Option<stock_analysis::risk::action_gate::AccountMode> {
    use stock_analysis::risk::action_gate::AccountMode;

    match label {
        "Normal" => Some(AccountMode::Normal),

        "ReduceOnly" => Some(AccountMode::ReduceOnly),

        "Frozen" => Some(AccountMode::Frozen),

        _ => None,
    }
}

/// 同步版 metrics 装配 (供 spawn_blocking 调用).

/// 数据源 (2026-09-21 评估 #12 重定义): user_account_summary (用户截图确认

/// 导入, 实际工作流) + paper_trades 模拟账本水位.

/// 完备性锚从「券商 trade-sync watermark」(按零券商决策永不会到来) 改为

/// 纸面账本: economic engine 重建成功即账本一致; summary 缺 / 未来 / >4 天

/// → 保守 Err (旧事实不得用于账户指标和常规 paper 风控上下文).

fn current_day_pnl_pct(
    snapshot_at: chrono::DateTime<chrono::FixedOffset>,
    evaluated_at: chrono::DateTime<chrono::FixedOffset>,
    pnl_pct: f64,
) -> Option<f64> {
    let china_offset = chrono::FixedOffset::east_opt(8 * 60 * 60).expect("China offset");
    (snapshot_at.with_timezone(&china_offset).date_naive()
        == evaluated_at.with_timezone(&china_offset).date_naive())
    .then_some(pnl_pct)
}

fn account_mode_net_pnl(
    net: &stock_analysis::performance::economic_position::NetMetrics,
    cycle_open_fill_id: i64,
) -> Result<f64, String> {
    use stock_analysis::performance::economic_position::NetMetrics;

    match net {
        NetMetrics::Available { net_pnl, .. } => Ok(*net_pnl),
        NetMetrics::Unavailable { reason } => {
            let mut safe_reason = String::new();
            for ch in reason.chars() {
                let ch = if ch.is_control() { ' ' } else { ch };
                if safe_reason.len() + ch.len_utf8() > 160 {
                    break;
                }
                safe_reason.push(ch);
            }
            Err(format!(
                "BR-103 economic cycle {cycle_open_fill_id} net PnL unavailable: {safe_reason}"
            ))
        }
    }
}

fn require_account_mode_net_summary(
    summary: &stock_analysis::performance::economic_position::NetSummary,
) -> Result<(), String> {
    match summary {
        stock_analysis::performance::economic_position::NetSummary::Unavailable { reason } => {
            Err(format!("BR-103 paper ledger anchor unavailable: {reason}"))
        }
        stock_analysis::performance::economic_position::NetSummary::Available { .. } => Ok(()),
    }
}

fn compute_account_mode_metrics_blocking() -> Result<AccountModeMetricsBatch, String> {
    // A configured independent paper epoch owns its account facts. Invalid
    // bindings, incomplete quotes or absent paper closes cannot fall back to a
    // real-account screenshot or an unrelated legacy strategy lifecycle.
    if std::env::var_os(stock_analysis::trading::paper_ledger_runtime::BINDING_ENV).is_some() {
        let paper = stock_analysis::trading::paper_ledger_runtime::account_metrics()?;
        log::debug!(
            "[PaperLedger-account] epoch={} head={} cash={} market_value={} equity={} price_at={} pnl_period={:?}",
            paper.binding.epoch_id, paper.version, paper.cash, paper.market_value,
            paper.total_assets, paper.effective_at, paper.pnl_period
        );
        return Ok(AccountModeMetricsBatch {
            metrics: paper.metrics,
            account_fact: Some(push_templates::AccountSnapshotFact {
                effective_at: paper
                    .effective_at
                    .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).expect("China offset")),
                source: format!(
                    "独立模拟账本 epoch={}，{}",
                    paper.binding.epoch_id, paper.valuation_source
                ),
                paper_account: Some(push_templates::PaperAccountFact {
                    pnl_period: paper.pnl_period,
                }),
            }),
        });
    }
    let observed_at = chrono::Local::now().fixed_offset();
    let summary = stock_analysis::database::user_account_summary::latest()
        .map_err(|error| format!("BR-103 latest user account summary: {error}"))?
        .ok_or_else(|| "BR-103 user account summary is missing".to_string())?;
    // 新鲜度: 拒绝未来; > 96h 视为 stale — 覆盖周五导入 → 周一 08:30 盘前
    // 重置窗口 (BR-021). 更旧的事实不应用于账户模式判定 (fail-closed).
    let effective_at = chrono::DateTime::parse_from_rfc3339(&summary.effective_at)
        .map_err(|error| format!("BR-103 summary effective_at unparseable: {error}"))?;
    let china_offset = chrono::FixedOffset::east_opt(8 * 60 * 60).expect("China offset");
    let effective_at = effective_at.with_timezone(&china_offset);
    let observed_at = observed_at.with_timezone(&china_offset);
    if summary.source.trim().is_empty() {
        return Err("BR-103 account summary source is empty".to_string());
    }
    let age = observed_at.signed_duration_since(effective_at);
    if age < chrono::Duration::zero() {
        return Err(format!(
            "BR-103 account summary is from the future: age={age}"
        ));
    }
    if age > chrono::Duration::hours(96) {
        return Err(format!("BR-103 account summary is stale: age={age}"));
    }
    if summary.total_assets <= 0.0 {
        return Err("BR-103 total assets must be positive for account mode".to_string());
    }
    let snapshot_pnl_pct = summary.daily_pnl / summary.total_assets * 100.0;
    if !snapshot_pnl_pct.is_finite() {
        return Err("BR-103 daily PnL ratio is non-finite".to_string());
    }
    let today_pnl_pct = current_day_pnl_pct(effective_at, observed_at, snapshot_pnl_pct);
    let total_pos_cheng = (summary.position_ratio_pct / 10.0).round().clamp(0.0, 10.0) as u8;

    // 完备性锚: paper_trades 账本 (评估 #12). 连续止损计数从账本闭环仓位
    // 的净盈亏推导 (评估 #1: 逐笔成本喂费率口径 ledger, 引擎 NetMetrics);
    // 账本重建或闭环仓位净值不可用 → Err (账户指标与常规 paper 风控上下文不完整).
    let as_of = observed_at.date_naive();
    let report = if std::env::var_os(stock_analysis::trading::paper_ledger_runtime::BINDING_ENV)
        .is_some()
    {
        // 2026-10-26：绑定账本时 raw replay 会被 BR-251 拒绝（PaperScopeRequired），
        // 必须走显式 epoch scope 的 verified effective fills 路径。
        let db = stock_analysis::database::DatabaseManager::try_get()
            .ok_or_else(|| "BR-103 paper database unavailable".to_string())?;
        let effective = stock_analysis::performance::economic_position::query_effective_fills_through_from_database_typed(
            db, as_of,
        )
        .map_err(|error| format!("BR-103 paper scope replay unavailable: {error}"))?;
        stock_analysis::performance::economic_position::report_from_effective(&effective)
            .map_err(|error| format!("BR-103 paper ledger anchor unavailable: {error}"))?
    } else {
        stock_analysis::performance::economic_position::compute_economic_position_report(as_of)
            .map_err(|error| format!("BR-103 paper ledger anchor unavailable: {error}"))?
    };
    // An unresolved original price in an open lifecycle also invalidates the
    // anchor, even when every previously closed lifecycle has usable net PnL.
    require_account_mode_net_summary(&report.net_summary)?;
    let realized: Vec<(chrono::NaiveDateTime, String, f64)> = report
        .closed_positions
        .iter()
        .map(|position| {
            let pnl = account_mode_net_pnl(&position.net, position.cycle_open_fill_id)?;
            Ok((
                position.closed_at,
                format!("economic-cycle-{}", position.cycle_open_fill_id),
                pnl,
            ))
        })
        .collect::<Result<_, String>>()?;
    let consecutive_stop_loss_n = count_consecutive_realized_losses(&realized)?;

    Ok(AccountModeMetricsBatch {
        metrics: stock_analysis::risk::account_mode::PortfolioMetrics {
            today_pnl_pct,
            consecutive_stop_loss_n: Some(consecutive_stop_loss_n),
            total_pos_cheng: Some(total_pos_cheng),
        },
        account_fact: Some(push_templates::AccountSnapshotFact {
            effective_at,
            source: summary.source,
            paper_account: None,
        }),
    })
}

/// 同步版连续止损计数: 取最近 5 笔 sell 交易, 倒序遇第一笔非止损即停.

/// (2026-09-21 评估 #12: 从 cfg(test) 提升为生产函数, 供纸面账本锚使用.)

fn count_consecutive_realized_losses(
    realized: &[(chrono::NaiveDateTime, String, f64)],
) -> Result<u32, String> {
    let mut by_sell: std::collections::HashMap<&str, (chrono::NaiveDateTime, f64)> =
        std::collections::HashMap::new();
    for (sold_at, sell_id, pnl) in realized {
        if sell_id.trim().is_empty() || !pnl.is_finite() {
            return Err(format!("已实现盈亏行非法: sell_id={sell_id:?} pnl={pnl}"));
        }
        let entry = by_sell.entry(sell_id.as_str()).or_insert((*sold_at, 0.0));
        if entry.0 != *sold_at {
            return Err(format!("卖出交易 {sell_id} 存在冲突时间"));
        }
        entry.1 += pnl;
        if !entry.1.is_finite() {
            return Err(format!("卖出交易 {sell_id} 聚合盈亏非有限值"));
        }
    }
    let mut sales: Vec<_> = by_sell
        .into_iter()
        .map(|(sell_id, (sold_at, pnl))| (sold_at, sell_id, pnl))
        .collect();
    sales.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(left.1)));
    let count = sales
        .iter()
        .take(5)
        .take_while(|(_, _, pnl)| *pnl < 0.0)
        .count();
    u32::try_from(count).map_err(|error| format!("连续止损计数溢出: {error}"))
}

#[cfg(test)]
mod account_mode_metric_tests {
    use super::*;
    use stock_analysis::monitor::data_mode::{DataHealth, DataMode};
    use stock_analysis::performance::economic_position::{
        CostBasisKind, NetMetrics, NetOutcomeClass,
    };
    use stock_analysis::risk::action_gate::AccountMode;

    #[test]
    fn br103_open_price_dispute_refuses_the_account_anchor() {
        let summary = stock_analysis::performance::economic_position::NetSummary::Unavailable {
            reason: "original legacy price dispute is unresolved".into(),
        };
        assert!(require_account_mode_net_summary(&summary)
            .unwrap_err()
            .contains("price dispute"));
    }

    #[test]
    fn br103_consecutive_losses_use_net_pnl_even_when_gross_is_positive() {
        let gross_pnl = 4.0;
        let net = NetMetrics::Available {
            basis_id: "TEST_CODE_cost_basis".to_string(),
            kind: CostBasisKind::Observed,
            total_adverse_cost: 6.0,
            net_pnl: -2.0,
            return_on_buy_notional: -0.02,
            outcome: NetOutcomeClass::Loss,
        };
        let pnl = account_mode_net_pnl(&net, 42).unwrap();
        assert!(gross_pnl > 0.0);
        assert_eq!(pnl, -2.0);

        let closed_at = chrono::NaiveDate::from_ymd_opt(2026, 9, 29)
            .unwrap()
            .and_hms_opt(15, 0, 0)
            .unwrap();
        assert_eq!(
            count_consecutive_realized_losses(&[(closed_at, "economic-cycle-42".into(), pnl)])
                .unwrap(),
            1
        );
        assert_eq!(count_consecutive_realized_losses(&[]).unwrap(), 0);
    }

    #[test]
    fn br103_unavailable_net_pnl_makes_banner_incomplete() {
        let gross_pnl = 4.0;
        let net = NetMetrics::Unavailable {
            reason: format!("missing cost evidence\n{}", "证".repeat(100)),
        };
        let error = account_mode_net_pnl(&net, 42).unwrap_err();
        assert!(gross_pnl > 0.0);
        assert!(error.contains("cycle 42"), "{error}");
        assert!(error.contains("missing cost evidence"), "{error}");
        assert!(!error.contains('\n'), "{error}");
        let prefix = "BR-103 economic cycle 42 net PnL unavailable: ";
        assert!(error.len() <= prefix.len() + 160, "{error}");

        let batch = AccountModeMetricsBatch::incomplete();
        let banner = build_banner(
            &batch,
            AccountMode::ReduceOnly,
            &DataHealth {
                mode: DataMode::Full,
                missing: Vec::new(),
                prev_mode: None,
                eta: None,
            },
        );
        assert!(!banner.account_metrics_complete);
        assert!(banner.account_fact.is_none());
    }

    #[test]
    fn br108_consecutive_losses_use_latest_distinct_realized_sales() {
        let base = chrono::NaiveDate::from_ymd_opt(2026, 7, 1)
            .unwrap()
            .and_hms_opt(15, 0, 0)
            .unwrap();
        let realized = vec![
            (base, "sell-1".to_string(), -100.0),
            (base + chrono::Duration::days(1), "sell-2".to_string(), 50.0),
            (
                base + chrono::Duration::days(2),
                "sell-3".to_string(),
                -20.0,
            ),
            (
                base + chrono::Duration::days(3),
                "sell-4".to_string(),
                -30.0,
            ),
        ];

        assert_eq!(count_consecutive_realized_losses(&realized).unwrap(), 2);
    }

    #[test]
    fn br108_duplicate_sell_ids_are_aggregated_before_counting() {
        let base = chrono::NaiveDate::from_ymd_opt(2026, 7, 1)
            .unwrap()
            .and_hms_opt(15, 0, 0)
            .unwrap();
        let realized = vec![
            (base, "sell-1".to_string(), 20.0),
            (base, "sell-1".to_string(), -50.0),
        ];

        assert_eq!(count_consecutive_realized_losses(&realized).unwrap(), 1);
    }
}

// ===== MVP0-B (v12): DataMode 评估钩子 =====

/// v12 MVP0-B: 装配 DataMode 评估所需指标, 调 push_data_mode_change.

pub static LATEST_DATA_MODE: Lazy<
    std::sync::Mutex<Option<stock_analysis::monitor::data_mode::DataMode>>,
> = Lazy::new(|| std::sync::Mutex::new(None));

/// BR-225c: 抖动抑制 — 记录"待确认切换"的观测时刻。模式在稳定窗口
/// (300s) 内反复横跳时不推, 稳定后才通知 (→Unsafe 恶化除外, 立即推)。
#[derive(Clone, Copy)]
pub(crate) struct DataModePendingStable {
    mode: stock_analysis::monitor::data_mode::DataMode,
    since: std::time::Instant,
}

static DATA_MODE_PENDING_STABLE: Lazy<std::sync::Mutex<Option<DataModePendingStable>>> =
    Lazy::new(|| std::sync::Mutex::new(None));

static DATA_MODE_UNSAFE_REMINDER: Lazy<
    std::sync::Mutex<stock_analysis::monitor::data_mode::PersistentUnsafeReminder>,
> = Lazy::new(|| std::sync::Mutex::new(Default::default()));

fn commit_data_mode_status_result(
    state: &mut stock_analysis::monitor::data_mode::PersistentUnsafeReminder,
    mode: stock_analysis::monitor::data_mode::DataMode,
    missing: &[stock_analysis::monitor::data_mode::Capability],
    result: &push_templates::ModeDispatchResult,
    confirmed_now: impl FnOnce() -> std::time::Instant,
) -> bool {
    if !matches!(
        result,
        push_templates::ModeDispatchResult::Delivery(notify::PushOutcome::Pushed)
    ) {
        return false;
    }
    state.record_external_confirmed(mode, missing, confirmed_now());
    true
}

fn commit_due_unsafe_heartbeat<Now, Publish>(
    state: &mut stock_analysis::monitor::data_mode::PersistentUnsafeReminder,
    action: &stock_analysis::monitor::data_mode::PersistentUnsafeAction,
    confirmed_now: Now,
    publish: Publish,
) -> Result<bool, String>
where
    Now: FnOnce() -> std::time::Instant,
    Publish: FnOnce(&str) -> Result<(), String>,
{
    let stock_analysis::monitor::data_mode::PersistentUnsafeAction::InternalHeartbeat {
        fingerprint,
    } = action
    else {
        return Ok(false);
    };

    let mut confirmed_state = state.clone();
    confirmed_state.record_heartbeat_confirmed(fingerprint, confirmed_now())?;
    publish(fingerprint)?;
    *state = confirmed_state;
    Ok(true)
}

async fn evaluate_data_mode_hook() {
    use crate::push_templates as pt;

    use stock_analysis::monitor::data_mode::{
        current_data_health_input, evaluate as dm_evaluate, DataMode as LibDM,
        PersistentUnsafeAction,
    };

    let input = match current_data_health_input(120, 600) {
        Ok(input) => input,
        Err(error) => {
            log::error!("[DataMode-hook] health tracker unavailable: {error}");
            return;
        }
    };
    let prev = match LATEST_DATA_MODE.lock() {
        Ok(state) => *state,
        Err(_) => {
            log::error!("[DataMode-hook] latest data mode lock poisoned");
            return;
        }
    };

    let health = dm_evaluate(&input, prev);
    let data_at = chrono::Utc::now();
    let unsafe_action = match DATA_MODE_UNSAFE_REMINDER.lock() {
        Ok(state) => match state.action(health.mode, &health.missing, std::time::Instant::now()) {
            Ok(action) => action,
            Err(error) => {
                log::error!("[DataMode-hook][BR-135] heartbeat state unavailable: {error}");
                return;
            }
        },
        Err(_) => {
            log::error!("[DataMode-hook][BR-135] heartbeat state lock poisoned");
            return;
        }
    };
    let unsafe_fact_changed = matches!(
        &unsafe_action,
        PersistentUnsafeAction::ExternalStatus { .. }
    );

    log::info!(
        "[DataMode-hook] 模式 {:?} → {:?}, missing={:?}",
        prev,
        health.mode,
        health.missing
    );

    let mut banner = match current_banner() {
        Ok(banner) => Some(banner),
        Err(error) => {
            log::error!("[DataMode-hook] banner unavailable, mode push skipped: {error}");
            None
        }
    };
    if let Some(banner) = banner.as_mut() {
        banner.data_mode = match health.mode {
            LibDM::Full => pt::DataMode::Full,
            LibDM::Degraded => pt::DataMode::Degraded,
            LibDM::Unsafe => pt::DataMode::Unsafe,
        };
        banner.data_missing_note = (!health.missing.is_empty()).then(|| {
            health
                .missing
                .iter()
                .map(|capability| capability.label())
                .collect::<Vec<_>>()
                .join("/")
        });
    }

    let Some(banner) = banner else {
        return;
    };
    if let Err(error) = store_banner(banner.clone(), health_cmd::EvaluationUpdate::Data(data_at)) {
        log::error!("[DataMode-hook] banner store failed: {error}");
        return;
    }

    if matches!(
        &unsafe_action,
        PersistentUnsafeAction::InternalHeartbeat { .. }
    ) {
        let mut state = match DATA_MODE_UNSAFE_REMINDER.lock() {
            Ok(state) => state,
            Err(_) => {
                log::error!("[DataMode-hook][BR-135] heartbeat state lock poisoned");
                return;
            }
        };
        match commit_due_unsafe_heartbeat(
            &mut state,
            &unsafe_action,
            std::time::Instant::now,
            |fingerprint| {
                stock_analysis::event::publish_delivery(
                    stock_analysis::monitor::data_mode::UNSAFE_HEARTBEAT_AUDIT_KIND,
                    Some(fingerprint),
                    stock_analysis::monitor::data_mode::UNSAFE_HEARTBEAT_AUDIT_OUTCOME,
                    stock_analysis::monitor::data_mode::UNSAFE_HEARTBEAT_AUDIT_CHANNEL,
                    0,
                    0,
                )
            },
        ) {
            Ok(true) => log::warn!(
                "[DataMode-hook][BR-135] mode=Unsafe missing={} external_delivery=suppressed_unchanged internal_heartbeat=confirmed",
                health
                    .missing
                    .iter()
                    .map(|capability| capability.label())
                    .collect::<Vec<_>>()
                    .join("/")
            ),
            Ok(false) => {}
            Err(error) => {
                log::error!(
                    "[DataMode-hook][BR-135] internal heartbeat unconfirmed; remains due: {error}"
                );
            }
        }
        return;
    }

    // BR-225c: 抖动抑制 — 非恶化切换需稳定 300s 才推。pending 记录首个
    // 不同模式的观测时刻; 窗口内静默 (warn 一次, v15 出声规则); 投递后清空。
    let pending_since = {
        let mut pending = match DATA_MODE_PENDING_STABLE.lock() {
            Ok(guard) => guard,
            Err(_) => {
                log::error!("[DataMode-hook] pending stable lock poisoned");
                return;
            }
        };
        match pending.as_mut() {
            Some(state) => {
                if state.mode != health.mode {
                    *state = DataModePendingStable {
                        mode: health.mode,
                        since: std::time::Instant::now(),
                    };
                }
                Some(state.since)
            }
            None => None,
        }
    };
    let result = match pt::push_data_mode_change(
        &input,
        prev,
        unsafe_fact_changed,
        Some(&banner),
        pending_since,
    )
    .await
    {
        Ok(result) => {
            let mut pending = match DATA_MODE_PENDING_STABLE.lock() {
                Ok(guard) => guard,
                Err(_) => {
                    log::error!("[DataMode-hook] pending stable lock poisoned");
                    return;
                }
            };
            match &result {
                pt::ModeDispatchResult::AwaitingStableWindow => {
                    // 抖动窗口内跳过 → 出声 (BR-225c, v15 静默路径可见)
                    if pending_since.is_none() && prev.is_some() && prev != Some(health.mode) {
                        log::warn!(
                                "[DataMode-hook][BR-225c] 状态切换 {:?} → {:?} 在 300s 稳定窗口内, 跳过通知 (模式仍生效, 仅推送节流)",
                                prev,
                                health.mode
                            );
                    }
                    if pending.is_none() {
                        *pending = Some(DataModePendingStable {
                            mode: health.mode,
                            since: std::time::Instant::now(),
                        });
                    }
                }
                pt::ModeDispatchResult::EstablishedSilently => {
                    *pending = None;
                }
                pt::ModeDispatchResult::Delivery(notify::PushOutcome::Pushed) => {
                    *pending = None;
                }
                pt::ModeDispatchResult::Delivery(_) => {}
            }
            result
        }
        Err(error) => {
            log::error!("[DataMode-hook] change push failed: {error}");
            return;
        }
    };
    if result.is_confirmed() {
        match LATEST_DATA_MODE.lock() {
            Ok(mut state) => *state = Some(health.mode),
            Err(_) => log::error!("[DataMode-hook] latest data mode lock poisoned"),
        }
    } else {
        log::warn!(
            "[DataMode-hook][BR-116] notification unconfirmed; retaining previous mode {:?}",
            prev
        );
    }
    match DATA_MODE_UNSAFE_REMINDER.lock() {
        Ok(mut state) => {
            if commit_data_mode_status_result(
                &mut state,
                health.mode,
                &health.missing,
                &result,
                std::time::Instant::now,
            ) {
                log::info!(
                    "[DataMode-hook][BR-135] confirmed DataMode delivery committed for event state"
                );
            }
        }
        Err(_) => log::error!(
            "[DataMode-hook][BR-135] confirmed delivery not committed: heartbeat state lock poisoned"
        ),
    }
}

const DATA_MODE_EVALUATION_PERIOD: std::time::Duration = std::time::Duration::from_secs(60);

fn data_mode_evaluation_interval(period: std::time::Duration) -> tokio::time::Interval {
    let first_tick = tokio::time::Instant::now() + period;
    let mut interval = tokio::time::interval_at(first_tick, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval
}

async fn run_data_mode_scheduler<F, Fut>(mut interval: tokio::time::Interval, mut hook: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    loop {
        interval.tick().await;
        hook().await;
    }
}

async fn data_mode_monitor_loop() {
    log::info!(
        "[DataMode-hook][BR-135] independent scheduler started period={}s",
        DATA_MODE_EVALUATION_PERIOD.as_secs()
    );
    run_data_mode_scheduler(
        data_mode_evaluation_interval(DATA_MODE_EVALUATION_PERIOD),
        evaluate_data_mode_hook,
    )
    .await;
}

#[cfg(test)]
mod br135_data_mode_reminder_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use stock_analysis::monitor::data_mode::{
        Capability, DataMode as LibDM, PersistentUnsafeAction, PersistentUnsafeReminder,
    };

    #[test]
    fn br135_external_event_confirmation_requires_pushed() {
        let now = std::time::Instant::now();
        let missing = [Capability::Quote];
        for outcome in [
            notify::PushOutcome::Denied("TEST_CODE denied".to_string()),
            notify::PushOutcome::Deduped,
            notify::PushOutcome::SinkError("TEST_CODE sink".to_string()),
        ] {
            let mut state = PersistentUnsafeReminder::default();
            assert!(!commit_data_mode_status_result(
                &mut state,
                LibDM::Unsafe,
                &missing,
                &push_templates::ModeDispatchResult::Delivery(outcome),
                || panic!("unconfirmed delivery must not sample confirmation time"),
            ));
            assert!(matches!(
                state.action(LibDM::Unsafe, &missing, now).unwrap(),
                PersistentUnsafeAction::ExternalStatus { .. }
            ));
        }

        let mut state = PersistentUnsafeReminder::default();
        let confirmed_at = now + std::time::Duration::from_secs(7);
        assert!(commit_data_mode_status_result(
            &mut state,
            LibDM::Unsafe,
            &missing,
            &push_templates::ModeDispatchResult::Delivery(notify::PushOutcome::Pushed),
            || confirmed_at,
        ));
        assert_eq!(
            state
                .action(
                    LibDM::Unsafe,
                    &missing,
                    confirmed_at + std::time::Duration::from_secs(1_799),
                )
                .unwrap(),
            PersistentUnsafeAction::Silent
        );
        assert!(matches!(
            state
                .action(
                    LibDM::Unsafe,
                    &missing,
                    confirmed_at + std::time::Duration::from_secs(1_800),
                )
                .unwrap(),
            PersistentUnsafeAction::InternalHeartbeat { .. }
        ));
    }

    #[test]
    fn br135_internal_heartbeat_commits_only_after_authoritative_audit() {
        let start = std::time::Instant::now();
        let due_at = start + std::time::Duration::from_secs(1_800);
        let missing = [Capability::Quote, Capability::News];
        let mut state = PersistentUnsafeReminder::default();
        state.record_external_confirmed(LibDM::Unsafe, &missing, start);
        let action = state.action(LibDM::Unsafe, &missing, due_at).unwrap();

        let error = commit_due_unsafe_heartbeat(
            &mut state,
            &action,
            || due_at,
            |_fingerprint| Err("TEST_CODE_AUDIT_APPEND_FAILURE".to_string()),
        )
        .unwrap_err();
        assert_eq!(error, "TEST_CODE_AUDIT_APPEND_FAILURE");
        assert_eq!(
            state.action(LibDM::Unsafe, &missing, due_at).unwrap(),
            action,
            "failed audit must leave the heartbeat due"
        );

        let published = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&published);
        assert!(commit_due_unsafe_heartbeat(
            &mut state,
            &action,
            || due_at,
            move |fingerprint| {
                assert!(fingerprint.contains("Quote,News"));
                observed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .unwrap());
        assert_eq!(published.load(Ordering::SeqCst), 1);
        assert_eq!(
            state
                .action(
                    LibDM::Unsafe,
                    &missing,
                    due_at + std::time::Duration::from_secs(1),
                )
                .unwrap(),
            PersistentUnsafeAction::Silent
        );
    }

    #[tokio::test]
    async fn br135_scheduler_waits_before_first_tick_and_runs_independently() {
        let calls = Arc::new(AtomicUsize::new(0));
        let tick_observed = Arc::new(tokio::sync::Notify::new());
        let hook_calls = Arc::clone(&calls);
        let hook_tick_observed = Arc::clone(&tick_observed);
        let interval = data_mode_evaluation_interval(std::time::Duration::from_millis(200));

        let task = tokio::spawn(run_data_mode_scheduler(interval, move || {
            let calls = Arc::clone(&hook_calls);
            let tick_observed = Arc::clone(&hook_tick_observed);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                tick_observed.notify_one();
            }
        }));

        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "first tick must be delayed"
        );

        tokio::time::timeout(std::time::Duration::from_secs(1), tick_observed.notified())
            .await
            .expect("first scheduled evaluation");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        tokio::time::timeout(std::time::Duration::from_secs(1), tick_observed.notified())
            .await
            .expect("second scheduled evaluation");
        assert!(calls.load(Ordering::SeqCst) >= 2);

        task.abort();
        assert!(task
            .await
            .expect_err("scheduler is intentionally aborted")
            .is_cancelled());
    }
}

// 修复 v9.4.15 (2026-06-29 production panic):

// 之前默认 current_thread runtime, block_on_async Ok 分支 handle.block_on(fut) panic

// "Cannot start a runtime from within a runtime".

// 改 multi_thread 让 block_in_place 安全让出 worker.

/// v16.3 Commit 4c: 读 paper_trades 今日成交数 (T-10 推送用)

#[async_trait::async_trait]
trait ReplayNotificationSink: Send + Sync {
    async fn send(&self, text: &str) -> bool;
}

struct RealReplayNotificationSink;

#[async_trait::async_trait]
impl ReplayNotificationSink for RealReplayNotificationSink {
    async fn send(&self, text: &str) -> bool {
        notify::push_wechat(text).await
    }
}

#[async_trait::async_trait]
trait ReplayAuditSink: Send + Sync {
    async fn record(
        &self,
        envelope: &stock_analysis::event::EventEnvelope,
        phase: &str,
        outcome: &str,
    ) -> Result<(), String>;
}

struct FileReplayAuditSink {
    base_dir: std::path::PathBuf,
    previous_hash: tokio::sync::Mutex<Option<String>>,
}

impl FileReplayAuditSink {
    fn new(base_dir: std::path::PathBuf) -> Self {
        Self {
            base_dir,
            previous_hash: tokio::sync::Mutex::new(None),
        }
    }

    fn validate_chain(existing: &str) -> Result<Option<String>, String> {
        use sha2::{Digest, Sha256};

        let mut expected_parent = "GENESIS".to_string();
        let mut last_hash = None;
        for (index, line) in existing.lines().enumerate() {
            if line.trim().is_empty() {
                return Err(format!("replay audit line {} is blank", index + 1));
            }
            let mut record: serde_json::Value = serde_json::from_str(line)
                .map_err(|error| format!("parse replay audit line {}: {error}", index + 1))?;
            let record_hash = record
                .get("record_hash")
                .and_then(serde_json::Value::as_str)
                .filter(|hash| !hash.is_empty())
                .ok_or_else(|| format!("replay audit line {} has no valid record_hash", index + 1))?
                .to_string();
            let parent = record
                .get("previous_hash")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| format!("replay audit line {} has no previous_hash", index + 1))?;
            if parent != expected_parent {
                return Err(format!(
                    "replay audit chain mismatch at line {}: expected parent {}",
                    index + 1,
                    expected_parent
                ));
            }
            record
                .as_object_mut()
                .ok_or_else(|| format!("replay audit line {} is not an object", index + 1))?
                .remove("record_hash");
            let canonical = serde_json::to_vec(&record)
                .map_err(|error| format!("serialize replay audit line {}: {error}", index + 1))?;
            let calculated = format!("{:x}", Sha256::digest(&canonical));
            if calculated != record_hash {
                return Err(format!("replay audit hash mismatch at line {}", index + 1));
            }
            expected_parent = record_hash.clone();
            last_hash = Some(record_hash);
        }
        Ok(last_hash)
    }
}

#[async_trait::async_trait]
impl ReplayAuditSink for FileReplayAuditSink {
    async fn record(
        &self,
        envelope: &stock_analysis::event::EventEnvelope,
        phase: &str,
        outcome: &str,
    ) -> Result<(), String> {
        use sha2::{Digest, Sha256};
        use tokio::io::AsyncWriteExt;

        tokio::fs::create_dir_all(&self.base_dir)
            .await
            .map_err(|error| format!("create replay audit directory: {error}"))?;
        let now = chrono::Local::now();
        let path = self.base_dir.join(format!("{}.jsonl", now.format("%Y")));
        let mut previous_hash = self.previous_hash.lock().await;
        if previous_hash.is_none() {
            let existing = match tokio::fs::read_to_string(&path).await {
                Ok(existing) => existing,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(error) => return Err(format!("read replay audit {}: {error}", path.display())),
            };
            *previous_hash = Self::validate_chain(&existing)?;
        }
        let chain_parent = previous_hash.as_deref().unwrap_or("GENESIS");
        let mut record = serde_json::json!({
            "audit_ts": now.to_rfc3339(),
            "envelope_id": envelope.id,
            "replay_of": envelope.replay_of,
            "event_ts": envelope.ts.to_rfc3339(),
            "source": envelope.source,
            "event_type": envelope.event_type,
            "phase": phase,
            "outcome": outcome,
            "decision_basis": "explicit --replay-force; validated push.source body and replay marker",
            "previous_hash": chain_parent,
        });
        let canonical = serde_json::to_vec(&record)
            .map_err(|error| format!("serialize replay audit: {error}"))?;
        let record_hash = format!("{:x}", Sha256::digest(&canonical));
        record["record_hash"] = serde_json::Value::String(record_hash.clone());
        let mut line = serde_json::to_vec(&record)
            .map_err(|error| format!("serialize replay audit hash: {error}"))?;
        line.push(b'\n');

        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await
            .map_err(|error| format!("open replay audit {}: {error}", path.display()))?;
        file.write_all(&line)
            .await
            .map_err(|error| format!("append replay audit {}: {error}", path.display()))?;
        file.sync_data()
            .await
            .map_err(|error| format!("sync replay audit {}: {error}", path.display()))?;
        *previous_hash = Some(record_hash);
        Ok(())
    }
}

struct MonitorReplayPublisher<N, A> {
    notification: N,
    audit: A,
    dry_run_active: bool,
}

#[async_trait::async_trait]
impl<N, A> stock_analysis::event::ReplayPublisher for MonitorReplayPublisher<N, A>
where
    N: ReplayNotificationSink,
    A: ReplayAuditSink,
{
    async fn publish(
        &self,
        envelope: stock_analysis::event::EventEnvelope,
    ) -> Result<(), stock_analysis::event::ReplayPublishError> {
        use stock_analysis::event::ReplayPublishError;

        if self.dry_run_active {
            return Err(ReplayPublishError::Environment(
                "V10_DRY_RUN_PUSH=1 is active".into(),
            ));
        }
        if envelope.event_type != "push.source" || envelope.replay_of.is_none() {
            return Err(ReplayPublishError::InvalidEnvelope(
                "publisher requires a marked push.source envelope".into(),
            ));
        }
        let text = envelope
            .payload
            .get("text")
            .and_then(serde_json::Value::as_str)
            .filter(|text| text.starts_with("[REPLAY "))
            .ok_or_else(|| {
                ReplayPublishError::InvalidEnvelope(
                    "publisher requires an explicit replay marker".into(),
                )
            })?;

        self.audit
            .record(&envelope, "attempt", "authorized")
            .await
            .map_err(ReplayPublishError::Audit)?;
        let delivered = self.notification.send(text).await;
        self.audit
            .record(
                &envelope,
                "result",
                if delivered {
                    "published"
                } else {
                    "sink_failed"
                },
            )
            .await
            .map_err(ReplayPublishError::Audit)?;
        if delivered {
            Ok(())
        } else {
            Err(ReplayPublishError::Sink(
                "notification sink rejected replay".into(),
            ))
        }
    }
}

#[cfg(test)]
mod monitor_replay_publisher_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use stock_analysis::event::{EventEnvelope, ReplayPublishError, ReplayPublisher};

    #[derive(Clone)]
    struct FakeNotificationSink {
        delivered: bool,
        calls: Arc<AtomicU64>,
    }

    #[async_trait::async_trait]
    impl ReplayNotificationSink for FakeNotificationSink {
        async fn send(&self, _text: &str) -> bool {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.delivered
        }
    }

    #[derive(Clone, Default)]
    struct FakeAuditSink {
        records: Arc<Mutex<Vec<(String, String)>>>,
        fail_phase: Option<&'static str>,
    }

    #[async_trait::async_trait]
    impl ReplayAuditSink for FakeAuditSink {
        async fn record(
            &self,
            _envelope: &EventEnvelope,
            phase: &str,
            outcome: &str,
        ) -> Result<(), String> {
            if self.fail_phase == Some(phase) {
                return Err(format!("{phase} audit failed"));
            }
            self.records
                .lock()
                .unwrap()
                .push((phase.to_string(), outcome.to_string()));
            Ok(())
        }
    }

    fn replay_envelope(text: serde_json::Value) -> EventEnvelope {
        EventEnvelope {
            id: "replay-source-1".into(),
            ts: chrono::Local::now(),
            trace_id: "trace-1".into(),
            source: "monitor".into(),
            event_type: "push.source".into(),
            entity_key: Some("TEST_CODE_600519".into()),
            payload: serde_json::json!({"text": text, "kind": "Announcement"}),
            version: 1,
            replay_of: Some("source-1".into()),
        }
    }

    #[tokio::test]
    async fn monitor_replay_publisher_records_attempt_and_result() {
        let calls = Arc::new(AtomicU64::new(0));
        let audit = FakeAuditSink::default();
        let publisher = MonitorReplayPublisher {
            notification: FakeNotificationSink {
                delivered: true,
                calls: calls.clone(),
            },
            audit: audit.clone(),
            dry_run_active: false,
        };
        publisher
            .publish(replay_envelope(serde_json::json!(
                "[REPLAY 2026-07-16] body"
            )))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *audit.records.lock().unwrap(),
            vec![
                ("attempt".into(), "authorized".into()),
                ("result".into(), "published".into())
            ]
        );
    }

    #[tokio::test]
    async fn monitor_replay_publisher_rejects_dry_run_invalid_and_sink_failure() {
        let calls = Arc::new(AtomicU64::new(0));
        let publisher = MonitorReplayPublisher {
            notification: FakeNotificationSink {
                delivered: true,
                calls: calls.clone(),
            },
            audit: FakeAuditSink::default(),
            dry_run_active: true,
        };
        assert!(matches!(
            publisher
                .publish(replay_envelope(serde_json::json!(
                    "[REPLAY 2026-07-16] body"
                )))
                .await,
            Err(ReplayPublishError::Environment(_))
        ));
        let publisher = MonitorReplayPublisher {
            notification: FakeNotificationSink {
                delivered: true,
                calls: calls.clone(),
            },
            audit: FakeAuditSink::default(),
            dry_run_active: false,
        };
        assert!(matches!(
            publisher
                .publish(replay_envelope(serde_json::json!("body")))
                .await,
            Err(ReplayPublishError::InvalidEnvelope(_))
        ));
        let publisher = MonitorReplayPublisher {
            notification: FakeNotificationSink {
                delivered: false,
                calls: calls.clone(),
            },
            audit: FakeAuditSink::default(),
            dry_run_active: false,
        };
        assert!(matches!(
            publisher
                .publish(replay_envelope(serde_json::json!(
                    "[REPLAY 2026-07-16] body"
                )))
                .await,
            Err(ReplayPublishError::Sink(_))
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn monitor_replay_publisher_blocks_delivery_when_attempt_audit_fails() {
        let calls = Arc::new(AtomicU64::new(0));
        let publisher = MonitorReplayPublisher {
            notification: FakeNotificationSink {
                delivered: true,
                calls: calls.clone(),
            },
            audit: FakeAuditSink {
                fail_phase: Some("attempt"),
                ..Default::default()
            },
            dry_run_active: false,
        };
        assert!(matches!(
            publisher
                .publish(replay_envelope(serde_json::json!(
                    "[REPLAY 2026-07-16] body"
                )))
                .await,
            Err(ReplayPublishError::Audit(_))
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    fn audit_test_dir(name: &str) -> std::path::PathBuf {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "monitor-replay-audit-{name}-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[tokio::test]
    async fn file_replay_audit_persists_traceable_hash_chain() {
        let dir = audit_test_dir("valid");
        let audit = FileReplayAuditSink::new(dir.clone());
        let envelope = replay_envelope(serde_json::json!("[REPLAY 2026-07-16] body"));
        audit
            .record(&envelope, "attempt", "authorized")
            .await
            .unwrap();
        audit
            .record(&envelope, "result", "published")
            .await
            .unwrap();
        let reopened = FileReplayAuditSink::new(dir.clone());
        reopened
            .record(&envelope, "attempt", "authorized")
            .await
            .unwrap();
        let path = dir.join(format!("{}.jsonl", chrono::Local::now().format("%Y")));
        let content = tokio::fs::read_to_string(&path).await.unwrap();
        let records: Vec<serde_json::Value> = content
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 3);
        assert_eq!(records[0]["envelope_id"], "replay-source-1");
        assert_eq!(records[0]["replay_of"], "source-1");
        assert_eq!(records[1]["previous_hash"], records[0]["record_hash"]);
        assert_eq!(records[2]["previous_hash"], records[1]["record_hash"]);
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn file_replay_audit_rejects_corrupt_existing_tail() {
        let dir = audit_test_dir("corrupt");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join(format!("{}.jsonl", chrono::Local::now().format("%Y")));
        tokio::fs::write(&path, "{not-json}\n").await.unwrap();
        let audit = FileReplayAuditSink::new(dir.clone());
        let result = audit
            .record(
                &replay_envelope(serde_json::json!("[REPLAY 2026-07-16] body")),
                "attempt",
                "authorized",
            )
            .await;
        assert!(result.unwrap_err().contains("parse replay audit line 1"));
        assert_eq!(
            tokio::fs::read_to_string(path).await.unwrap(),
            "{not-json}\n"
        );
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }
}

fn print_event_help() {
    eprintln!("Usage: monitor");
    eprintln!("       monitor --test [--e2e]");
    eprintln!("       monitor --test --push-dry-run");
    eprintln!("       monitor --review");
    eprintln!("       monitor --test --review");
    eprintln!("       monitor --compensate=P-01 --business-date=YYYY-MM-DD");
    eprintln!("       monitor --replay=YYYY-MM-DD [--replay-force] [--replay-rate-ms=N]");
    eprintln!("       monitor --history [--date=YYYY-MM-DD] [--code=CODE] [--kind=KIND]");
    eprintln!("                         [--limit=N] [--success-rate] [--sink=SINK]");
    eprintln!("       monitor --help");
    eprintln!();
    eprintln!(
        "--test renders the complete TEST_CODE template catalog and requires BR196_LIVE_FEISHU_ACCEPTANCE=1,"
    );
    eprintln!(
        "       an allowlisted non-production BR196_FEISHU_* target, and validated Feishu receipts."
    );
    eprintln!(
        "--test --push-dry-run validates the same catalog and audit logs without external delivery."
    );
    eprintln!("--review is production-strict and requires fresh, complete real account evidence.");
    eprintln!("--compensate=P-01 is an exclusive production-only late recovery after 09:15.");
    eprintln!(
        "--test --review verifies that the strict review fails closed without live evidence."
    );
    eprintln!("Terminal commands exit after completion; bare monitor enters long-running loops.");
}

#[cfg(test)]
fn isolated_e2e_requested(arguments: &[String]) -> bool {
    arguments.iter().any(|argument| argument == "--e2e")
        || matches!(arguments, [_, only] if only == "--test")
}

#[cfg(test)]
fn service_enablement_required(arguments: &[String]) -> bool {
    arguments.len() == 1
}

fn runtime_data_path(test_mode: bool, leaf: &str) -> std::path::PathBuf {
    let root = if test_mode { "data/test" } else { "data" };
    std::path::PathBuf::from(root).join(leaf)
}

#[derive(Debug)]
enum MonitorInstanceLeaseError {
    AlreadyRunning {
        path: std::path::PathBuf,
    },
    Io {
        action: &'static str,
        path: std::path::PathBuf,
        source: std::io::Error,
    },
}

impl MonitorInstanceLeaseError {
    fn code(&self) -> &'static str {
        match self {
            Self::AlreadyRunning { .. } => "monitor_instance_already_running",
            Self::Io { .. } => "monitor_instance_lease_io_error",
        }
    }
}

impl std::fmt::Display for MonitorInstanceLeaseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyRunning { path } => {
                write!(
                    formatter,
                    "monitor lease is already held: {}",
                    path.display()
                )
            }
            Self::Io {
                action,
                path,
                source,
            } => write!(
                formatter,
                "{action} monitor lease {}: {source}",
                path.display()
            ),
        }
    }
}

struct MonitorInstanceLease {
    _file: std::fs::File,
    production: bool,
    boot_id: String,
}

fn monitor_instance_lease_path(test_mode: bool) -> std::path::PathBuf {
    stock_analysis::production_root::root_for_mode(test_mode)
        .join("data")
        .join("locks")
        .join(if test_mode { "test" } else { "production" })
        .join("monitor-delivery.lock")
}

fn acquire_monitor_instance_lease(
    test_mode: bool,
) -> Result<MonitorInstanceLease, MonitorInstanceLeaseError> {
    let mut lease = acquire_monitor_instance_lease_at(&monitor_instance_lease_path(test_mode))?;
    lease.production = !test_mode;
    Ok(lease)
}

fn acquire_monitor_instance_lease_at(
    path: &std::path::Path,
) -> Result<MonitorInstanceLease, MonitorInstanceLeaseError> {
    let parent = path.parent().ok_or_else(|| MonitorInstanceLeaseError::Io {
        action: "resolve parent for",
        path: path.to_path_buf(),
        source: std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "monitor lease path has no parent",
        ),
    })?;
    std::fs::create_dir_all(parent).map_err(|source| MonitorInstanceLeaseError::Io {
        action: "create parent for",
        path: path.to_path_buf(),
        source,
    })?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|source| MonitorInstanceLeaseError::Io {
            action: "open",
            path: path.to_path_buf(),
            source,
        })?;
    fs2::FileExt::try_lock_exclusive(&file).map_err(|source| {
        if source.kind() == std::io::ErrorKind::WouldBlock {
            MonitorInstanceLeaseError::AlreadyRunning {
                path: path.to_path_buf(),
            }
        } else {
            MonitorInstanceLeaseError::Io {
                action: "acquire",
                path: path.to_path_buf(),
                source,
            }
        }
    })?;
    let boot_id = health_cmd::new_boot_id();
    file.set_len(0)
        .map_err(|source| MonitorInstanceLeaseError::Io {
            action: "clear identity in",
            path: path.to_path_buf(),
            source,
        })?;
    file.write_all(boot_id.as_bytes())
        .and_then(|_| file.sync_data())
        .map_err(|source| MonitorInstanceLeaseError::Io {
            action: "publish identity in",
            path: path.to_path_buf(),
            source,
        })?;
    Ok(MonitorInstanceLease {
        _file: file,
        production: false,
        boot_id,
    })
}

#[cfg(test)]
mod tests_br238_monitor_instance_lease {
    #[test]
    fn br238_monitor_instance_lease_is_exclusive_and_released_with_owner() {
        let lease_root = std::env::temp_dir().join(format!(
            "TEST_CODE_BR238_MONITOR_LEASE_{}_{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("unnamed")
        ));
        let lease_path = lease_root.join("monitor-delivery.lock");

        let production_path = super::monitor_instance_lease_path(false);
        let test_path = super::monitor_instance_lease_path(true);
        assert_ne!(production_path, test_path);
        assert!(production_path.ends_with("data/locks/production/monitor-delivery.lock"));
        assert!(test_path.ends_with("data/locks/test/monitor-delivery.lock"));

        let first = super::acquire_monitor_instance_lease_at(&lease_path)
            .expect("first monitor owns the exclusive lease");
        let second = super::acquire_monitor_instance_lease_at(&lease_path);
        let error = match second {
            Ok(_) => panic!("second monitor unexpectedly acquired the same lease"),
            Err(error) => error,
        };
        assert_eq!(error.code(), "monitor_instance_already_running");

        drop(first);
        let replacement = super::acquire_monitor_instance_lease_at(&lease_path)
            .expect("OS releases the monitor lease with its owner handle");
        drop(replacement);

        std::fs::remove_file(&lease_path).expect("remove isolated lease file");
        std::fs::remove_dir(&lease_root).expect("remove isolated lease directory");
    }
}

fn allocate_durable_test_code() -> Result<String, String> {
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| format!("allocate durable TEST_CODE invocation nonce: {error}"))?
        .as_nanos();
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok(format!(
        "TEST_CODE_MONITOR_{}_{}_{}",
        std::process::id(),
        nonce,
        sequence
    ))
}

#[cfg(test)]
mod tests_br192_durable_test_code {
    #[test]
    fn generated_test_codes_are_unique_path_safe_invocation_identities() {
        let first = super::allocate_durable_test_code().expect("allocate first TEST_CODE");
        let second = super::allocate_durable_test_code().expect("allocate second TEST_CODE");

        assert_ne!(first, second);
        for test_code in [first, second] {
            assert!(test_code.starts_with("TEST_CODE_MONITOR_"));
            assert!(test_code
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')));
        }
    }
}

/// BR-051/BR-183 core-business database binding.
///
/// The unreleased selection-v2 capability is disabled independently, but the
/// account/review/backfill business still requires the existing core
/// `DatabaseManager`. Callers cannot choose this identity through
/// `DATABASE_PATH`, `.env`, `MAGICLAW_DB_PATH`, CWD, or a CLI path.
fn install_mode_owned_core_database(test_mode: bool) -> Result<std::path::PathBuf, String> {
    let database_path = if test_mode {
        allocate_test_core_database_path()?
    } else {
        stock_analysis::production_root::production_root()
            .join("data")
            .join("stock_analysis.db")
    };
    let parent = database_path
        .parent()
        .ok_or_else(|| "mode-owned core database has no parent directory".to_owned())?;
    std::fs::create_dir_all(parent).map_err(|error| {
        format!(
            "create mode-owned core database directory {}: {error}",
            parent.display()
        )
    })?;

    std::env::set_var("DATABASE_PATH", &database_path);
    if test_mode
        || std::env::var("MAGICLAW_DB_PATH")
            .ok()
            .is_none_or(|path| path.trim().is_empty())
    {
        std::env::set_var("MAGICLAW_DB_PATH", &database_path);
    }
    let initialized = if test_mode {
        stock_analysis::database::DatabaseManager::init(Some(database_path.clone()))
    } else {
        stock_analysis::database::DatabaseManager::init_retained_monitor(Some(
            database_path.clone(),
        ))
    };
    initialized.map_err(|error| format!("initialize mode-owned core database: {error}"))?;
    // 情绪周期表由 15:35 捕获任务首次创建；启动时也补建一次，避免 09:25
    // 的高位门因为“表不存在”而只能看到查询失败。表为空时 streak/phase
    // 仍然是未知，调用方必须保留这个语义。
    if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
        let mut conn = db
            .get_conn()
            .map_err(|error| format!("open market_regime schema connection: {error}"))?;
        stock_analysis::monitor::market_regime::ensure_schema(&mut conn)
            .map_err(|error| format!("ensure market_regime schema: {error}"))?;
    }
    Ok(database_path)
}

fn allocate_test_core_database_path() -> Result<std::path::PathBuf, String> {
    use std::time::{SystemTime, UNIX_EPOCH};

    let parent = std::env::temp_dir();
    for attempt in 0_u32..32 {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| format!("allocate TEST_CODE database nonce: {error}"))?
            .as_nanos();
        let root = parent.join(format!(
            "TEST_CODE_monitor_{}_{}_{}",
            std::process::id(),
            nonce,
            attempt
        ));
        match std::fs::create_dir(&root) {
            Ok(()) => return Ok(root.join("stock_analysis.db")),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "create invocation-isolated TEST_CODE database root {}: {error}",
                    root.display()
                ));
            }
        }
    }
    Err("could not allocate an invocation-isolated TEST_CODE database root".to_owned())
}

type JsonlWriterTask = tokio::task::JoinHandle<Result<(), stock_analysis::event::JsonlError>>;
const JSONL_WRITER_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const BACKGROUND_TASK_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const OPENING_READINESS_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
const OPENING_STATIC_READINESS_PERIOD: std::time::Duration = std::time::Duration::from_secs(30);
const POSITION_CHAIN_REFRESH_PERIOD: std::time::Duration = std::time::Duration::from_secs(300);

static OPENING_STATIC_LAST_BANNER: Lazy<std::sync::Mutex<Option<String>>> =
    Lazy::new(|| std::sync::Mutex::new(None));

fn noon_paper_review_is_complete(outcome: &review_batch::ReviewTaskOutcome) -> bool {
    matches!(
        outcome,
        review_batch::ReviewTaskOutcome::Delivered { .. }
            | review_batch::ReviewTaskOutcome::NoData { .. }
    )
}

#[cfg(test)]
mod tests_noon_paper_review_completion {
    use super::*;

    #[test]
    fn only_delivered_or_authoritative_no_data_seals_the_noon_window() {
        assert!(noon_paper_review_is_complete(
            &review_batch::ReviewTaskOutcome::delivered(1)
        ));
        assert!(noon_paper_review_is_complete(
            &review_batch::ReviewTaskOutcome::no_data("no exact review record")
        ));
        assert!(!noon_paper_review_is_complete(
            &review_batch::ReviewTaskOutcome::failed(true, "temporary sink failure")
        ));
        assert!(!noon_paper_review_is_complete(
            &review_batch::ReviewTaskOutcome::disabled("paper_review", "activation denied")
        ));
    }
}

fn opening_failure_banner(
    readiness_key: &'static str,
    reason_code: &str,
    retryable: bool,
    capability: &str,
) -> String {
    format!(
        "{readiness_key}=false reason_code={reason_code} retryable={retryable} capability={capability}"
    )
}

fn opening_success_banner(
    readiness_key: &'static str,
    report: &stock_analysis::data_gateway::grpc_source::OpeningReadinessReport,
) -> String {
    format!(
        "{readiness_key}=true routes={} route_names={}",
        report.routes.len(),
        report.route_names()
    )
}

fn opening_static_failure_banner(reason_code: &str, retryable: bool, capability: &str) -> String {
    opening_failure_banner("opening_static_ready", reason_code, retryable, capability)
}

#[cfg(test)]
fn opening_static_success_banner(
    report: &stock_analysis::data_gateway::grpc_source::OpeningReadinessReport,
) -> String {
    format!(
        "opening_static_ready=true routes={}/9 global_news={}/4 route_names={} degraded_routes={}",
        report.routes.len(),
        report.global_news_routes(),
        report.route_names(),
        report.degraded_route_names()
    )
}

fn opening_static_diagnostic_banner(
    report: &stock_analysis::data_gateway::grpc_source::OpeningDiagnosticReport,
) -> String {
    let ready_routes = report.ready_routes().len();
    let global_news = report
        .ready_routes()
        .iter()
        .filter(|route| route.route.starts_with("GlobalNews-"))
        .count();
    if report.production_ready() {
        format!(
            "opening_static_ready=true routes={ready_routes}/9 global_news={global_news}/4 failed_routes={}",
            report.failed_route_names()
        )
    } else {
        format!(
            "opening_static_ready=false reason_code=diagnostic_routes_unavailable retryable={} capability=OpeningReadiness routes={ready_routes}/9 global_news={global_news}/4 failed_routes={}",
            report.failures().iter().any(|failure| failure.retryable),
            report.failed_route_names()
        )
    }
}

fn log_opening_static_state_if_changed(banner: String, error: Option<&str>) {
    let changed = match OPENING_STATIC_LAST_BANNER.lock() {
        Ok(mut last_banner) => {
            if last_banner.as_deref() == Some(banner.as_str()) {
                false
            } else {
                *last_banner = Some(banner.clone());
                true
            }
        }
        Err(_) => {
            log::error!(
                "opening_static_ready=false reason_code=readiness_state_lock_poisoned retryable=true capability=OpeningReadiness"
            );
            return;
        }
    };
    if !changed {
        return;
    }
    match error {
        Some(error) => log::warn!("{banner} detail={error}"),
        None if banner.starts_with("opening_static_ready=true") => log::info!("{banner}"),
        None => log::warn!("{banner}"),
    }
}

fn opening_static_readiness_interval(period: std::time::Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval
}

async fn run_opening_static_readiness_scheduler<F, Fut>(
    mut interval: tokio::time::Interval,
    mut evaluate: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    loop {
        interval.tick().await;
        evaluate().await;
    }
}

async fn evaluate_opening_static_readiness_once() {
    match stock_analysis::data_gateway::grpc_source::external_static_opening_diagnostics().await {
        Ok(report) => {
            match stock_analysis::data_gateway::grpc_source::audit_opening_diagnostic_report(
                "OpeningStaticResident",
                &report,
            ) {
                Ok(()) => log_opening_static_state_if_changed(
                    opening_static_diagnostic_banner(&report),
                    None,
                ),
                Err(error) => {
                    let banner = opening_static_failure_banner(
                        error.reason_code(),
                        error.retryable(),
                        error.capability(),
                    );
                    log_opening_static_state_if_changed(banner, Some(&error.to_string()));
                }
            }
        }
        Err(error) => {
            let error =
                match stock_analysis::data_gateway::grpc_source::audit_opening_readiness_failure(
                    "OpeningStaticResident",
                    &error,
                ) {
                    Ok(()) => error,
                    Err(audit_error) => audit_error,
                };
            let banner = opening_static_failure_banner(
                error.reason_code(),
                error.retryable(),
                error.capability(),
            );
            log_opening_static_state_if_changed(banner, Some(&error.to_string()));
        }
    }
}

async fn opening_static_readiness_loop() {
    run_opening_static_readiness_scheduler(
        opening_static_readiness_interval(OPENING_STATIC_READINESS_PERIOD),
        evaluate_opening_static_readiness_once,
    )
    .await;
}

fn opening_live_failure_banner(reason_code: &str, retryable: bool, capability: &str) -> String {
    opening_failure_banner("opening_data_ready", reason_code, retryable, capability)
}

fn opening_live_success_banner(
    report: &stock_analysis::data_gateway::grpc_source::OpeningReadinessReport,
) -> String {
    opening_success_banner("opening_data_ready", report)
}

fn live_opening_window(session: MarketSession) -> bool {
    matches!(
        session,
        MarketSession::Auction | MarketSession::Morning | MarketSession::Afternoon
    )
}

/// BR-238 live readiness is operational observation only. It runs beside the
/// BR-246 static supervisor and never delays P-01; every consumer still repeats
/// its own exact five-second gate at the actual consumption clock.
async fn opening_live_readiness_loop() {
    let mut last_banner: Option<String> = None;
    loop {
        let session = current_session();
        let (banner, report, failure) = if live_opening_window(session) {
            match stock_analysis::data_gateway::grpc_source::external_live_opening_readiness().await
            {
                Ok(report) => {
                    match stock_analysis::data_gateway::grpc_source::audit_opening_readiness_report(
                        "OpeningLive",
                        &report,
                    ) {
                        Ok(()) => (opening_live_success_banner(&report), Some(report), None),
                        Err(error) => (
                            opening_live_failure_banner(
                                error.reason_code(),
                                error.retryable(),
                                error.capability(),
                            ),
                            None,
                            Some(error),
                        ),
                    }
                }
                Err(error) => {
                    let error = match stock_analysis::data_gateway::grpc_source::audit_opening_readiness_failure(
                        "OpeningLive",
                        &error,
                    ) {
                        Ok(()) => error,
                        Err(audit_error) => audit_error,
                    };
                    (
                        opening_live_failure_banner(
                            error.reason_code(),
                            error.retryable(),
                            error.capability(),
                        ),
                        None,
                        Some(error),
                    )
                }
            }
        } else {
            (
                opening_live_failure_banner(
                    "pending_live_window",
                    true,
                    "RealtimeQuotes|OrderBooks|T0Evidence",
                ),
                None,
                None,
            )
        };

        if last_banner.as_deref() != Some(&banner) {
            if let Some(report) = report {
                for route in &report.routes {
                    log::info!(
                        "[opening-live][BR-238] route={} profile={} provider={:?} source={} \
                         source_at={} observed_at={} batch_id={} records={}",
                        route.route,
                        route.profile,
                        route.provider,
                        route.source,
                        route.source_at.as_deref().unwrap_or("absent"),
                        route.observed_at,
                        route.batch_id,
                        route.records
                    );
                }
                log::info!("{banner}");
            } else if let Some(error) = failure {
                if error.retryable() {
                    log::warn!("{banner} detail={error}");
                } else {
                    log::error!("{banner} detail={error}");
                }
            } else {
                log::info!("{banner} session={session:?}");
            }
            last_banner = Some(banner);
        }

        tokio::time::sleep(OPENING_READINESS_RETRY_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests_br238_opening_readiness {
    use super::{
        live_opening_window, opening_live_failure_banner, opening_live_success_banner,
        opening_static_failure_banner, opening_static_readiness_interval,
        opening_static_success_banner, run_opening_static_readiness_scheduler,
    };
    use stock_analysis::calendar::MarketSession;
    use stock_analysis::data_gateway::grpc_source::{
        OpeningReadinessReport, OpeningRouteReadiness,
    };
    use stock_analysis::market_domain::ProviderId;

    #[test]
    fn br238_readiness_banners_are_stable_and_secret_free() {
        let static_failure = opening_static_failure_banner(
            "TEST_CODE_transport_unavailable",
            true,
            "TEST_CODE_SecurityMetadata",
        );
        assert_eq!(
            static_failure,
            "opening_static_ready=false reason_code=TEST_CODE_transport_unavailable retryable=true capability=TEST_CODE_SecurityMetadata"
        );

        let report = OpeningReadinessReport {
            routes: vec![OpeningRouteReadiness {
                route: "TEST_CODE_SecurityMetadata",
                profile: "TEST_CODE_ExternalV1",
                provider: ProviderId::Sina,
                source: "TEST_CODE_source".to_string(),
                source_at: Some("2026-08-17T09:20:00+08:00".to_string()),
                observed_at: "2026-08-17T09:20:01+08:00".to_string(),
                batch_id: "TEST_CODE_batch".to_string(),
                records: 1,
            }],
            degraded_routes: Vec::new(),
        };
        assert_eq!(
            opening_static_success_banner(&report),
            "opening_static_ready=true routes=1/9 global_news=0/4 route_names=TEST_CODE_SecurityMetadata degraded_routes=none"
        );

        let live_failure = opening_live_failure_banner("quote_stale", true, "RealtimeQuotes");
        assert_eq!(
            live_failure,
            "opening_data_ready=false reason_code=quote_stale retryable=true capability=RealtimeQuotes"
        );
        assert_eq!(
            opening_live_success_banner(&report),
            "opening_data_ready=true routes=1 route_names=TEST_CODE_SecurityMetadata"
        );
    }

    #[test]
    fn br238_live_opening_window_excludes_static_and_off_session_prices() {
        assert!(live_opening_window(MarketSession::Auction));
        assert!(live_opening_window(MarketSession::Morning));
        assert!(live_opening_window(MarketSession::Afternoon));
        assert!(!live_opening_window(MarketSession::Closed));
        assert!(!live_opening_window(MarketSession::LunchBreak));
        assert!(!live_opening_window(MarketSession::AfterHours));
    }

    #[test]
    fn br246_resident_producers_do_not_wait_for_static_data_readiness() {
        let source = include_str!("main.rs");
        let production_test_boundary = ["mod tests_post_", "session_review_scheduler"].concat();
        let production = source
            .split(&production_test_boundary)
            .next()
            .expect("production source precedes post-session tests");
        let blocking_call = ["external_static_opening_", "readiness().await"].concat();
        let resident_spawn = ["tokio::spawn(opening_static_", "readiness_loop())"].concat();
        let p01_resident = ["p01::p01_", "scheduler_loop()"].concat();
        let news_resident = ["news_monitor_loop(selection_", "v2_enabled)"].concat();
        assert!(!production.contains(&blocking_call));
        assert_eq!(production.matches(&resident_spawn).count(), 1);
        assert!(production.contains(&p01_resident));
        assert!(production.contains("monitor_loop(&paper_scans)"));
        assert!(production.contains(&news_resident));
        assert!(production.contains("data_mode_monitor_loop()"));
        assert!(production.contains("opening_readiness=not_applicable mode=test"));
        let forbidden_keepalive = ["off_session_quote_", "keepalive_loop"].concat();
        assert!(!production.contains(&forbidden_keepalive));
    }

    #[tokio::test]
    async fn br246_static_failures_do_not_complete_the_resident_scheduler() {
        let (observed_tx, mut observed_rx) = tokio::sync::mpsc::unbounded_channel();
        let interval = opening_static_readiness_interval(std::time::Duration::from_millis(25));
        let scheduler = tokio::spawn(run_opening_static_readiness_scheduler(
            interval,
            move || {
                let observed_tx = observed_tx.clone();
                async move {
                    observed_tx
                        .send(())
                        .expect("TEST_CODE scheduler observer remains open");
                }
            },
        ));

        for expected_call in 1..=2 {
            tokio::time::timeout(std::time::Duration::from_millis(250), observed_rx.recv())
                .await
                .unwrap_or_else(|_| panic!("TEST_CODE scheduler call {expected_call} timed out"))
                .expect("TEST_CODE scheduler observer receives call");
        }
        assert!(
            !scheduler.is_finished(),
            "a modeled unavailable result must not complete the resident scheduler"
        );
        scheduler.abort();
        let error = scheduler
            .await
            .expect_err("intentionally infinite scheduler is aborted by the test");
        assert!(error.is_cancelled());
    }

    #[test]
    fn br246_readiness_supervisor_has_no_delivery_sink_bypass() {
        let source = include_str!("main.rs");
        let evaluator = source
            .split("async fn evaluate_opening_static_readiness_once()")
            .nth(1)
            .and_then(|tail| {
                tail.split("async fn opening_static_readiness_loop()")
                    .next()
            })
            .expect("BR-246 static evaluator source");

        assert!(evaluator.contains("external_static_opening_diagnostics().await"));
        assert!(evaluator.contains("audit_opening_diagnostic_report("));
        for forbidden in [
            "notify::",
            "push_templates::",
            "push_counted_with_binding",
            "push_wechat",
        ] {
            assert!(
                !evaluator.contains(forbidden),
                "readiness observation must not bypass governed delivery via {forbidden}"
            );
        }
    }
}

async fn quiesce_background_tasks(
    tasks: Vec<(&'static str, tokio::task::JoinHandle<()>)>,
) -> Result<(), String> {
    for (_, task) in &tasks {
        task.abort();
    }
    let joins = async move {
        let mut failures = Vec::new();
        for (name, task) in tasks {
            match task.await {
                Ok(()) => {}
                Err(error) if error.is_cancelled() => {}
                Err(error) => failures.push(format!("{name}: {error}")),
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "background task shutdown failures: {}",
                failures.join("; ")
            ))
        }
    };
    tokio::time::timeout(BACKGROUND_TASK_SHUTDOWN_TIMEOUT, joins)
        .await
        .map_err(|_| {
            format!(
                "background task shutdown timed out after {}ms",
                BACKGROUND_TASK_SHUTDOWN_TIMEOUT.as_millis()
            )
        })?
}

// Own the timer until service supervision takes it. An ordinary startup return
// aborts it before the monitor lease can be dropped.
struct OperationalHeartbeatTask(Option<tokio::task::JoinHandle<()>>);

impl OperationalHeartbeatTask {
    fn take(&mut self) -> tokio::task::JoinHandle<()> {
        self.0.take().expect("resident heartbeat task was started")
    }
}

impl Drop for OperationalHeartbeatTask {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

fn record_operational_heartbeat_result(result: Result<(), String>, consecutive_failures: &mut u64) {
    match result {
        Ok(()) => *consecutive_failures = 0,
        Err(error) => {
            *consecutive_failures = consecutive_failures.saturating_add(1);
            if *consecutive_failures == 1 || *consecutive_failures % 10 == 0 {
                log::error!(
                    "[health][operational_heartbeat] write_failed consecutive_failures={} error={}",
                    consecutive_failures,
                    error
                );
            }
        }
    }
}

fn operational_heartbeat_interval(period: std::time::Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval
}

async fn run_operational_heartbeat_scheduler<Now, Write>(
    mut interval: tokio::time::Interval,
    mut now: Now,
    mut write: Write,
    mut consecutive_failures: u64,
) where
    Now: FnMut() -> chrono::DateTime<chrono::Utc>,
    Write: FnMut(chrono::DateTime<chrono::Utc>) -> Result<(), String>,
{
    loop {
        interval.tick().await;
        record_operational_heartbeat_result(write(now()), &mut consecutive_failures);
    }
}

#[cfg(test)]
mod operational_heartbeat_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[tokio::test(start_paused = true)]
    async fn operational_heartbeat_advances_while_evaluation_waits_or_fails_and_write_fails() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("data/test/health/heartbeat.json");
        let boot_id = "123:456:1";
        let calls = Arc::new(AtomicUsize::new(0));
        let write_calls = Arc::clone(&calls);
        let write_path = path.clone();
        let anchor = chrono::Utc::now();
        let clock_calls = Arc::new(AtomicUsize::new(0));
        let tick_clock = Arc::clone(&clock_calls);
        let interval = operational_heartbeat_interval(std::time::Duration::from_secs(60));
        let task = tokio::spawn(run_operational_heartbeat_scheduler(
            interval,
            move || {
                anchor
                    + chrono::Duration::seconds(
                        60 * (tick_clock.fetch_add(1, Ordering::SeqCst) as i64 + 1),
                    )
            },
            move |now| {
                let call = write_calls.fetch_add(1, Ordering::SeqCst) + 1;
                if call == 2 {
                    return Err("injected_write_failure".to_owned());
                }
                health_cmd::write_heartbeat_at(&write_path, boot_id, now)
            },
            0,
        ));
        let pending_evaluation = tokio::spawn(std::future::pending::<()>());
        let failed_evaluation = tokio::spawn(async { Err::<(), _>("injected_evaluation_failure") });
        assert_eq!(
            failed_evaluation.await.unwrap(),
            Err("injected_evaluation_failure")
        );

        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let first: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(first["boot_id"], boot_id);

        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path).unwrap()).unwrap(),
            first,
            "failed replacement preserves the previous heartbeat"
        );

        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let latest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(latest["boot_id"], boot_id);
        assert!(latest["observed_at"].as_str().unwrap() > first["observed_at"].as_str().unwrap());
        assert!(!pending_evaluation.is_finished());

        pending_evaluation.abort();
        task.abort();
        task.await.unwrap_err();
    }

    #[tokio::test(start_paused = true)]
    async fn operational_heartbeat_startup_guard_aborts_before_supervision() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let interval = operational_heartbeat_interval(std::time::Duration::from_secs(60));
        let guard =
            OperationalHeartbeatTask(Some(tokio::spawn(run_operational_heartbeat_scheduler(
                interval,
                chrono::Utc::now,
                move |_| {
                    observed.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
                0,
            ))));
        drop(guard);
        tokio::time::advance(std::time::Duration::from_secs(120)).await;
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}

async fn shutdown_jsonl_writer(
    bus: &stock_analysis::event::EventBus,
    handle: &mut Option<JsonlWriterTask>,
) -> Result<(), String> {
    shutdown_jsonl_writer_with_timeout(bus, handle, JSONL_WRITER_SHUTDOWN_TIMEOUT).await
}

async fn shutdown_jsonl_writer_with_timeout(
    bus: &stock_analysis::event::EventBus,
    handle: &mut Option<JsonlWriterTask>,
    timeout: std::time::Duration,
) -> Result<(), String> {
    bus.shutdown();
    let mut handle = handle
        .take()
        .ok_or_else(|| "event JSONL writer handle is missing".to_string())?;
    match tokio::time::timeout(timeout, &mut handle).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(error))) => Err(format!("event JSONL writer failed: {error}")),
        Ok(Err(error)) => Err(format!("event JSONL writer task join failed: {error}")),
        Err(_) => {
            handle.abort();
            Err(format!(
                "event JSONL writer drain timed out after {}ms",
                timeout.as_millis()
            ))
        }
    }
}

fn unexpected_jsonl_writer_completion(
    result: Result<Result<(), stock_analysis::event::JsonlError>, tokio::task::JoinError>,
) -> String {
    match result {
        Ok(Ok(())) => "writer stopped before service shutdown".to_string(),
        Ok(Err(error)) => format!("writer failed: {error}"),
        Err(error) => format!("writer task join failed: {error}"),
    }
}

enum LongRunningTrigger {
    MainLoopsCompleted,
    ShutdownSignal(Result<(), String>),
    WriterCompleted(Result<Result<(), stock_analysis::event::JsonlError>, tokio::task::JoinError>),
}

async fn supervise_long_running_lifecycle<MainLoops, ShutdownSignal>(
    bus: &stock_analysis::event::EventBus,
    writer_handle: &mut Option<JsonlWriterTask>,
    paper_scans: &PaperScanSession,
    background_tasks: Vec<(&'static str, tokio::task::JoinHandle<()>)>,
    main_loops: MainLoops,
    shutdown_signal: ShutdownSignal,
) -> Result<(), String>
where
    MainLoops: std::future::Future<Output = ()>,
    ShutdownSignal: std::future::Future<Output = Result<(), String>>,
{
    if writer_handle.is_none() {
        paper_scans.cancel();
        drop(main_loops);
        let paper_shutdown = observe_paper_scan_drain(paper_scans.close_and_drain().await);
        let producer_shutdown = quiesce_background_tasks(background_tasks).await;
        bus.shutdown();
        let mut error = "BR-141 writer handle is missing while monitor is running".to_owned();
        for failure in [paper_shutdown.err(), producer_shutdown.err()]
            .into_iter()
            .flatten()
        {
            error.push_str(&format!("; shutdown failed: {failure}"));
        }
        return Err(error);
    }
    let trigger = {
        let writer = writer_handle
            .as_mut()
            .expect("writer presence checked above");
        tokio::pin!(main_loops);
        tokio::pin!(shutdown_signal);
        let trigger = tokio::select! {
            _ = &mut main_loops => LongRunningTrigger::MainLoopsCompleted,
            signal = &mut shutdown_signal => LongRunningTrigger::ShutdownSignal(signal),
            result = writer => LongRunningTrigger::WriterCompleted(result),
        };
        paper_scans.cancel();
        trigger
    };

    // Main futures have dropped; the session still owns any blocking scan.
    // Keep the writer/bus and the instance lease alive until this join ends.
    let paper_shutdown = observe_paper_scan_drain(paper_scans.close_and_drain().await);
    let producer_shutdown = quiesce_background_tasks(background_tasks).await;
    let trigger = match trigger {
        LongRunningTrigger::WriterCompleted(result) => {
            writer_handle.take();
            bus.shutdown();
            let writer_error = unexpected_jsonl_writer_completion(result);
            let shutdown = paper_shutdown.and(producer_shutdown);
            return match shutdown {
                Ok(()) => Err(writer_error),
                Err(producer_error) => Err(format!(
                    "{writer_error}; producer shutdown failed: {producer_error}"
                )),
            };
        }
        other => other,
    };

    let writer_shutdown = shutdown_jsonl_writer(bus, writer_handle).await;
    paper_shutdown?;
    producer_shutdown?;
    writer_shutdown?;

    match trigger {
        LongRunningTrigger::ShutdownSignal(result) => result,
        LongRunningTrigger::MainLoopsCompleted => {
            Err("long-running monitor loops completed unexpectedly".to_string())
        }
        LongRunningTrigger::WriterCompleted(_) => unreachable!("handled before writer drain"),
    }
}

/// 虚拟买入逐笔提醒（2026-11-19 用户决策）：intraday_monitor/evening_review
/// 只把成交写入进程内队列，主循环在此统一走 counted 推送。
async fn flush_paper_buy_notices() {
    let notices = stock_analysis::decision::intraday_monitor::drain_buy_notices();
    for notice in notices {
        let outcome = push_templates::dispatch_paper_buy_counted(
            chrono::Local::now().date_naive(),
            &notice.name,
            &notice.code,
            notice.quantity,
            notice.price,
            &notice.reason,
        )
        .await;
        if !outcome.is_pushed() {
            log::warn!("[paper_buy] {} 推送未投递: {:?}", notice.code, outcome);
        }
    }
}

fn log_completed_paper_sales(sold: &[PaperSellResult]) {
    for result in sold {
        log::warn!(
            "[paper_sell] retained completed sale code={} quantity={} price={} reason={}",
            result.code,
            result.quantity,
            result.price,
            result.reason
        );
    }
}

fn observe_paper_scan_drain(
    result: Result<Vec<PaperSellResult>, PaperScanFailure>,
) -> Result<(), String> {
    match result {
        Ok(sold) => {
            log_completed_paper_sales(&sold);
            Ok(())
        }
        Err(error) => {
            log_completed_paper_sales(&error.sold);
            Err(error.to_string())
        }
    }
}

async fn exit_after_jsonl_writer(
    bus: &stock_analysis::event::EventBus,
    handle: &mut Option<JsonlWriterTask>,
    requested_code: i32,
) -> ! {
    let exit_code = match shutdown_jsonl_writer(bus, handle).await {
        Ok(()) => requested_code,
        Err(error) => {
            log::error!("[event_bus.jsonl] terminal drain failed: {error}");
            2
        }
    };
    log::logger().flush();
    std::process::exit(exit_code);
}

async fn refresh_startup_position_chains(
) -> Result<stock_analysis::data_gateway::PositionChainRefreshReport, String> {
    use stock_analysis::data_gateway::{refresh_position_chains, PositionChainRefreshStatus};
    use stock_analysis::database::DatabaseManager;

    let database = DatabaseManager::get();
    let positions = database
        .get_all_open_positions()
        .map_err(|error| format!("BR-170 load open positions for resident refresh: {error}"))?;
    let codes = positions
        .into_iter()
        .map(|position| position.code)
        .collect::<Vec<_>>();
    let report = refresh_position_chains(database, &codes).await;

    for outcome in &report.outcomes {
        match &outcome.status {
            PositionChainRefreshStatus::Assigned { inserted } => log::info!(
                "[position-chain][BR-170][BR-246] code={} status=assigned inserted={inserted}",
                outcome.code
            ),
            PositionChainRefreshStatus::VerifiedEmpty { cleared_positions } => log::info!(
                "[position-chain][BR-170][BR-246] code={} status=verified_empty cleared_positions={cleared_positions}",
                outcome.code
            ),
            PositionChainRefreshStatus::Failed {
                reason_code,
                retryable,
                message,
            } => log::error!(
                "[position-chain][BR-170][BR-246] code={} status=failed reason_code={} retryable={} error={}",
                outcome.code,
                reason_code,
                retryable,
                message
            ),
        }
    }
    log::info!(
        "[position-chain][BR-170][BR-246] 持仓产业链刷新完成 | requested={} assigned={} verified_empty={} failed={}",
        codes.len(),
        report.assigned(),
        report.verified_empty(),
        report.failed()
    );

    Ok(report)
}

fn position_chain_refresh_interval(period: std::time::Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval
}

async fn run_position_chain_refresh_scheduler<F, Fut>(
    mut interval: tokio::time::Interval,
    mut refresh: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<
        Output = Result<stock_analysis::data_gateway::PositionChainRefreshReport, String>,
    >,
{
    loop {
        interval.tick().await;
        match refresh().await {
            Ok(report) if report.has_failures() => log::warn!(
                "[position-chain][BR-170][BR-246] refresh_degraded failed={} retry_after_secs={}",
                report.failed(),
                POSITION_CHAIN_REFRESH_PERIOD.as_secs()
            ),
            Ok(_) => {}
            Err(error) => log::error!(
                "[position-chain][BR-170][BR-246] refresh_unavailable retry_after_secs={} error={error}",
                POSITION_CHAIN_REFRESH_PERIOD.as_secs()
            ),
        }
    }
}

async fn position_chain_refresh_loop() {
    run_position_chain_refresh_scheduler(
        position_chain_refresh_interval(POSITION_CHAIN_REFRESH_PERIOD),
        refresh_startup_position_chains,
    )
    .await;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Br194TerminalReplayCommand {
    business_date: chrono::NaiveDate,
    task: review_batch::ReviewTask,
}

fn parse_br194_terminal_replay_command(
    args: &[String],
) -> Result<Option<Br194TerminalReplayCommand>, String> {
    const MODE: &str = "--br194-audited-terminal-replay";
    let mode_count = args
        .iter()
        .filter(|argument| argument.as_str() == MODE)
        .count();
    if mode_count == 0 {
        return Ok(None);
    }
    if mode_count != 1 {
        return Err("terminal replay mode must be specified exactly once".to_owned());
    }
    if args
        .iter()
        .any(|argument| argument == "--replay-ordinal" || argument.starts_with("--replay-ordinal="))
    {
        return Err("replay ordinal is coordinator-owned and cannot be overridden".to_owned());
    }
    if args.iter().any(|argument| argument.contains("TEST_CODE")) {
        return Err("TEST_CODE is forbidden in production terminal replay".to_owned());
    }
    let mut business_date = None;
    let mut task = None;
    let mut index = 1usize;
    while index < args.len() {
        match args[index].as_str() {
            MODE => {}
            "--business-date" => {
                if business_date.is_some() {
                    return Err("--business-date must be specified exactly once".to_owned());
                }
                index += 1;
                let raw = args
                    .get(index)
                    .ok_or_else(|| "--business-date requires YYYY-MM-DD".to_owned())?;
                business_date = Some(
                    chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d")
                        .map_err(|_| "business date must be YYYY-MM-DD".to_owned())?,
                );
            }
            "--task" => {
                if task.is_some() {
                    return Err("--task must be specified exactly once".to_owned());
                }
                index += 1;
                let raw = args
                    .get(index)
                    .ok_or_else(|| "--task requires R-04 or R-09".to_owned())?;
                task = Some(
                    review_batch::ReviewTask::from_label(raw)
                        .filter(|task| {
                            matches!(
                                task,
                                review_batch::ReviewTask::R04 | review_batch::ReviewTask::R09
                            )
                        })
                        .ok_or_else(|| "--task requires R-04 or R-09".to_owned())?,
                );
            }
            unknown => {
                return Err(format!("unexpected terminal replay argument {unknown}"));
            }
        }
        index += 1;
    }
    let business_date = business_date.ok_or_else(|| "--business-date is required".to_owned())?;
    if business_date > chrono::Local::now().date_naive() {
        return Err("future business date is forbidden".to_owned());
    }
    match stock_analysis::calendar::verified_a_share_trading_day(business_date) {
        Ok(true) => {}
        Ok(false) => {
            return Err("business date is not an A-share trading day".to_owned());
        }
        Err(error) => {
            return Err(format!(
                "A-share trading-calendar authority unavailable: {error}"
            ));
        }
    }
    let task = task.ok_or_else(|| "--task is required".to_owned())?;
    Ok(Some(Br194TerminalReplayCommand {
        business_date,
        task,
    }))
}

/// Monotonic timings for diagnosing startup cost. A stage result is an
/// observation, never a checkpoint that permits skipping integrity work.
fn log_startup_profile(
    stage: &'static str,
    stage_started: std::time::Instant,
    process_started: std::time::Instant,
    status: &'static str,
) {
    log::info!(
        "[startup-profile] pid={} stage={} status={} elapsed_ms={} since_process_start_ms={}",
        std::process::id(),
        stage,
        status,
        stage_started.elapsed().as_millis(),
        process_started.elapsed().as_millis()
    );
}

/// 龙虎榜归档同步（批 2.6，2026-10-24）：21:40 起跑，marker `data/lhb_sync/<date>`。
///
/// 数据源是 `ReviewLhb` 的投递归档（表 `lhb_daily` 停在 7-12）。探针实测正文含
/// 「营业部/席位/净买」，所以不需要新 op，只需要把归档读出来匹配活跃情绪票。
/// 21:00 推送、21:40 起跑留 40 分钟余量；当日没有 LHB 推送（decisions=0）不写 marker，
/// 5 分钟后重试。
/// 调 scripts/sync_lhb_daily.py（东方财富 LHB 明细直写 lhb_daily）。
/// 失败只记录，不阻塞后续 ReviewLhb 文本补充。
fn run_lhb_direct_sync(date_text: &str) -> Result<String, String> {
    let output = std::process::Command::new("python3")
        .arg("scripts/sync_lhb_daily.py")
        .arg("--db")
        .arg("data/stock_analysis.db")
        .arg("--date")
        .arg(date_text)
        .output()
        .map_err(|error| format!("spawn failed: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(format!(
            "exit={:?} {}",
            output.status.code(),
            stderr.trim().lines().last().unwrap_or("")
        ));
    }
    Ok(stdout
        .lines()
        .last()
        .unwrap_or("")
        .to_string())
}

async fn lhb_sync_loop() {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(300)).await;
        let now = chrono::Local::now();
        let today = now.date_naive();
        if !calendar::is_trading_day(today) {
            continue;
        }
        if now.time() < chrono::NaiveTime::from_hms_opt(21, 40, 0).unwrap() {
            continue;
        }
        let date_text = today.format("%Y-%m-%d").to_string();
        let marker = std::path::Path::new("data/lhb_sync").join(&date_text);
        if marker.exists() {
            continue;
        }
        // 2026-10-26：先走东方财富直连日更（lhb_daily 唯一可用源）。
        // 旧的 ReviewLhb 文本解析保留作补充，但它依赖当日有新投递。
        match run_lhb_direct_sync(&date_text) {
            Ok(written) => log::info!("[龙虎榜] 直连日更完成 date={date_text} rows={written}"),
            Err(error) => log::warn!("[龙虎榜] 直连日更失败 date={date_text}: {error}"),
        }
        let Some(db) = stock_analysis::database::DatabaseManager::try_get() else {
            continue;
        };
        let path = std::path::Path::new("data/durable_delivery.sqlite3");
        match stock_analysis::monitor::ticket_lhb_sync::sync_from_delivery(&db, path, &date_text, 3)
        {
            Ok(report) => {
                report.log();
                if report.decisions == 0 {
                    log::info!("[龙虎榜] 当日还没有 ReviewLhb 投递, 5 分钟后重试");
                    continue;
                }
                if let Some(parent) = marker.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if let Err(error) = std::fs::write(&marker, format!("written={}", report.written)) {
                    log::warn!("[龙虎榜] marker 写入失败（会重复扫描，事件有幂等）: {error}");
                }
            }
            Err(error) => log::warn!("[龙虎榜] 同步失败, 5 分钟后重试: {error}"),
        }
    }
}

/// 全市场日线刷新（2026-10-22，修 B.8）。独立长驻任务，**不再放在 market_loop 里**。
///
/// 2965 只串行拉取 + 写入本来就要几十分钟，放在盘后调度链里会把 16:00 明日计划、
/// 19:00 严格复盘顶住（10-22 实测：15:55 那班被同链路长任务挤到 21:16 才结束）。
///
/// 口径 = stock_concepts ∪ board_member ∪ 活跃 ticket ∪ 持仓（实测约 2965 只）；
/// marker `data/daily_bars_full/<date>` 判重，重启不重放。
/// 2026-10-24：通达信盘后文件同步（Windows VM → Mac → stock_daily）。
///
/// 盘后优先尝试文件，21:30 保留全量兜底。provider 四路（Tdx/Tencent/Sina/Baidu）从 2026-10-19 起全灭，
/// 盘后 `.day` 是唯一稳定能出数的路径。脚本退出码：
/// 0 成功 / 20 文件过期（TDX 客户端没下当日）/ 21 传输失败 / 22 导入失败 / 23 覆盖不足。
async fn tdx_lday_daily_sync(date_text: &str, early: bool) -> bool {
    let script = std::path::Path::new("scripts/sync_tdx_lday.sh");
    if !script.exists() {
        log::warn!("[日线全量] 缺少 scripts/sync_tdx_lday.sh，退回 provider 路径");
        return false;
    }
    let output = tokio::process::Command::new("bash")
        .arg(script)
        .args(early.then_some("--early"))
        .kill_on_drop(true)
        .env("SYNC_TARGET_DATE", date_text)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output();
    match tokio::time::timeout(std::time::Duration::from_secs(1200), output).await {
        Ok(Ok(result)) => {
            for line in String::from_utf8_lossy(&result.stdout)
                .lines()
                .filter(|line| !line.trim().is_empty())
            {
                log::info!("{line}");
            }
            for line in String::from_utf8_lossy(&result.stderr)
                .lines()
                .filter(|line| !line.trim().is_empty())
            {
                log::warn!("{line}");
            }
            match result.status.code() {
                Some(0) => true,
                Some(code) => {
                    log::warn!(
                        "[日线全量] 通达信同步未成功 exit={code}（20=客户端未下当日 21=传输 22=导入 23=覆盖不足）"
                    );
                    false
                }
                None => false,
            }
        }
        Ok(Err(error)) => {
            log::warn!("[日线全量] 通达信同步启动失败: {error}");
            false
        }
        Err(_) => {
            log::warn!("[日线全量] 通达信同步超时（20 分钟）");
            false
        }
    }
}

/// P6 二层归因：必须等全市场日线落库后再算，否则 market_pct 只有几十只票。
/// 用独立 marker，日线已成功但归因失败时下一轮仍会重试，不把 P6 的失败
/// 伪装成“日线任务已完成”。
fn refresh_attribution_benchmark_if_needed(date_text: &str) {
    let marker = std::path::Path::new("data/attribution_benchmark").join(date_text);
    if marker.exists() {
        return;
    }
    let Some(db) = stock_analysis::database::DatabaseManager::try_get() else {
        log::warn!("[归因基准] 数据库不可用, 本轮跳过 date={date_text}");
        return;
    };
    match stock_analysis::monitor::attribution_benchmark::build(&db, date_text) {
        Ok(result) => {
            log::info!(
                "[归因基准] date={} rows={} with_benchmark={} with_board={} sample_size={} accepted={}",
                result.trade_date,
                result.rows,
                result.with_benchmark,
                result.with_board,
                result.sample_size,
                result.benchmark_accepted
            );
            if result.with_board == 0 {
                log::warn!(
                    "[归因基准] date={} 无 board_pct 覆盖（成分快照未就绪），不写完成 marker，稍后重试",
                    result.trade_date
                );
                return;
            }
            if let Some(parent) = marker.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(error) = std::fs::write(
                &marker,
                format!(
                    "rows={} with_benchmark={} with_board={} sample_size={} accepted={}",
                    result.rows,
                    result.with_benchmark,
                    result.with_board,
                    result.sample_size,
                    result.benchmark_accepted
                ),
            ) {
                log::warn!("[归因基准] marker 写入失败（下一轮会重试）: {error}");
            }
        }
        Err(error) => log::warn!("[归因基准] 失败，下一轮重试 date={date_text}: {error}"),
    }
}

/// 全市场日线落库后，补跑一次「观察池 → 入场参考」。
///
/// 15:40 的观察池跑在当日日线之前，buy_zone 会因为没有当日 bar 把大量票记成
/// no_data；只在 15:40 调一次 proposal 会让这些票永远进不了决策内核。
/// 这里按同一套幂等（同日同票已有 entry_proposed 不再写）重试，不补价、不猜。
fn retry_entry_proposals_after_daily(date_text: &str) {
    let Some(db) = stock_analysis::database::DatabaseManager::try_get() else {
        log::warn!("[入场参考] 日线后重试跳过：数据库不可用 date={date_text}");
        return;
    };
    match stock_analysis::monitor::ticket_entry_proposal::propose_for_observing(&db, date_text) {
        Ok(report) => log::info!("[入场参考] 日线后重试 {}", report.summary_line()),
        Err(error) => log::warn!("[入场参考] 日线后重试失败 date={date_text}: {error}"),
    }
}

/// 日线之后补算 ma5/ma10/ma20；TDX 导入只写 OHLCV。
fn recompute_ma_after_daily(date_text: &str) {
    let Some(db) = stock_analysis::database::DatabaseManager::try_get() else {
        log::warn!("[日线均线] 重算跳过：数据库不可用 date={date_text}");
        return;
    };
    match stock_analysis::monitor::daily_bars_indicators::recompute_ma_for_date(&db, date_text) {
        Ok(rows) => log::info!("[日线均线] 重算完成 date={date_text} rows={rows}"),
        Err(error) => log::warn!("[日线均线] 重算失败 date={date_text}: {error}"),
    }
}

/// 盘后观察池与明日计划前优先导入已到齐的通达信文件。
/// 每个窗口只尝试一次，防止 Windows 尚未更新时不断打包传输。
fn early_daily_slot(time: chrono::NaiveTime) -> Option<u8> {
    let at = |hour, minute| chrono::NaiveTime::from_hms_opt(hour, minute, 0).unwrap();
    if (at(15, 15)..at(15, 40)).contains(&time) {
        Some(1)
    } else if (at(16, 5)..at(16, 30)).contains(&time) {
        Some(2)
    } else {
        None
    }
}

async fn full_universe_bars_loop() {
    let mut last_early = None;
    let mut early_complete = None;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(300)).await;
        let now = chrono::Local::now();
        let today = now.date_naive();
        if !calendar::is_trading_day(today) {
            continue;
        }
        let date_text = today.format("%Y-%m-%d").to_string();
        let marker = std::path::Path::new("data/daily_bars_full").join(&date_text);
        if now.time() < chrono::NaiveTime::from_hms_opt(21, 30, 0).unwrap() {
            let Some(slot) = early_daily_slot(now.time()) else {
                continue;
            };
            if marker.exists() || early_complete == Some(today) || last_early == Some((today, slot))
            {
                continue;
            }
            last_early = Some((today, slot));
            // 提前导入只为盘后选股和计划提供已确认的收盘数据。
            // 不写全量标记，晚间保留原有复核、重算和兜底。
            if tdx_lday_daily_sync(&date_text, true).await {
                early_complete = Some(today);
                recompute_ma_after_daily(&date_text);
                log::info!("[日线全量] 盘后提前导入完成 date={date_text} slot={slot}");
            }
            continue;
        }
        if marker.exists() {
            refresh_attribution_benchmark_if_needed(&date_text);
            recompute_ma_after_daily(&date_text);
            retry_entry_proposals_after_daily(&date_text);
            continue;
        }
        // 2026-10-24：先走通达信盘后文件。脚本自己校验「文件最新日期 >= 今天」
        // 与「当日覆盖 >= 800」，成功就在这里结束，不再跑 provider 全量
        // （那条路从 10-19 起四路全灭，仍会烧 45 分钟预算）。
        if tdx_lday_daily_sync(&date_text, false).await {
            log::info!("[日线全量] 通达信盘后文件导入完成，跳过 provider 路径 date={date_text}");
            if let Some(parent) = marker.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(error) = std::fs::write(&marker, "tdx_lday") {
                log::warn!("[日线全量] marker 写入失败（重启会重放）: {error}");
            }
            refresh_attribution_benchmark_if_needed(&date_text);
            recompute_ma_after_daily(&date_text);
            retry_entry_proposals_after_daily(&date_text);
            continue;
        }
        log::warn!("[日线全量] 通达信盘后文件不可用，退回 provider 路径 date={date_text}");
        let db = match stock_analysis::database::DatabaseManager::try_get() {
            Some(db) => db,
            None => {
                log::warn!("[日线全量] 数据库不可用, 本轮跳过");
                continue;
            }
        };
        let codes = db.get_conn().ok().and_then(|mut conn| {
            stock_analysis::monitor::daily_bars_indicators::collect_full_universe_codes(&mut conn)
                .ok()
        });
        let codes = match codes {
            Some(list) if !list.is_empty() => list,
            _ => {
                log::warn!("[日线全量] 标的查询为空或失败, 本轮跳过");
                continue;
            }
        };
        match stock_analysis::monitor::daily_bars_indicators::refresh_daily_bars_and_ma(
            &db,
            &date_text,
            Some(&codes),
        )
        .await
        {
            Ok(report) => {
                report.log();
                // 覆盖度自检：当日全市场日线不足 800 只 → 告警。
                #[derive(diesel::QueryableByName)]
                struct Cov {
                    #[diesel(sql_type = diesel::sql_types::BigInt)]
                    n: i64,
                }
                use diesel::RunQueryDsl as _;
                let coverage: i64 = db
                    .get_conn()
                    .ok()
                    .and_then(|mut conn| {
                        diesel::sql_query("SELECT COUNT(*) AS n FROM stock_daily WHERE date = ?")
                            .bind::<diesel::sql_types::Text, _>(date_text.clone())
                            .get_result::<Cov>(&mut conn)
                            .ok()
                    })
                    .map(|row| row.n)
                    .unwrap_or(0);
                log::info!(
                    "[日线全量] targets={} written={} failed={} coverage_today={coverage}",
                    report.targets,
                    report.persisted_bars,
                    report.failed
                );
                if coverage < 800 {
                    log::warn!(
                        "[日线全量] 覆盖异常：今日 stock_daily 仅 {coverage} 只（阈值 800）"
                    );
                    let alert = format!(
                        "⚠ 日线覆盖异常（{date_text}）：stock_daily 今日仅 {coverage} 只，选票与归因基准会失真。检查 bridge / HistoricalBars。"
                    );
                    let _ = crate::notify::push_wechat(&alert).await;
                }
                if let Some(parent) = marker.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if let Err(error) = std::fs::write(&marker, coverage.to_string()) {
                    log::warn!("[日线全量] marker 写入失败（重启会重放）: {error}");
                }
                refresh_attribution_benchmark_if_needed(&date_text);
                retry_entry_proposals_after_daily(&date_text);
            }
            Err(error) => log::warn!("[日线全量] 失败, 保留重试 date={date_text}: {error}"),
        }
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let process_started = std::time::Instant::now();
    let process_stock_list = std::env::var("STOCK_LIST").ok();
    dotenvy::dotenv().ok();

    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format(|buf, record| {
            writeln!(
                buf,
                "[{} {}] {}",
                chrono::Local::now().format("%H:%M:%S"),
                record.level(),
                record.args()
            )
        })
        .init();

    let process_args = std::env::args().collect::<Vec<_>>();
    match health_cmd::parse(&process_args) {
        Ok(Some(command)) => std::process::exit(health_cmd::run(command)),
        Ok(None) => {}
        Err(error) => {
            eprintln!("[health] {error}");
            std::process::exit(2);
        }
    }
    match parse_br194_terminal_replay_command(&process_args) {
        Ok(Some(command)) => {
            match durable_delivery_runtime::run_production_audited_terminal_replay(
                command.business_date,
                command.task,
            ) {
                Ok(evidence) => {
                    println!(
                        "BR194_REPLAY task={} state=Passed attempts=1 provider_calls=0 \
                         resume_calls=0 sink_calls=0 delivery_audit_appends=0 \
                         sink_watermark_equal=true delivery_audit_watermark_equal=true",
                        command.task.label()
                    );
                    log::info!(
                        "[BR-194] replay evidence attempt={} decision={} ordinal={}",
                        evidence.attempt_identity,
                        evidence.decision_identity,
                        evidence.replay_ordinal
                    );
                    return;
                }
                Err(error) => {
                    eprintln!("[BR-194] audited terminal replay failed: {error}");
                    std::process::exit(1);
                }
            }
        }
        Ok(None) => {}
        Err(error) => {
            eprintln!("[BR-194] audited terminal replay arguments rejected: {error}");
            std::process::exit(2);
        }
    }

    // BR-179/BR-183: one library-owned zero-argument facade reads the real
    // args_os. Terminal and service-disabled invocations remain storage-free;
    // operational core business continues while unreleased selection-v2 stays
    // capability-scoped fail-closed.
    let selection_cli = match stock_analysis::selection::bootstrap_selection_process() {
        Ok(proof) => proof,
        Err(error) => {
            eprintln!(
                "[BR-051][BR-179] selection process bootstrap failed code={}: {error}",
                error.code()
            );
            std::process::exit(2);
        }
    };
    if selection_cli.is_help() {
        print_event_help();
        std::process::exit(0);
    }
    if selection_cli.is_version() {
        println!("monitor {}", env!("CARGO_PKG_VERSION"));
        std::process::exit(0);
    }
    if selection_cli.is_service_disabled() {
        log::info!("[monitor] disabled: MONITOR_ENABLED is not true");
        return;
    }
    let test_mode = selection_cli.is_test();
    log::info!(
        "[monitor] bound root mode={} path={}",
        if test_mode { "test" } else { "production" },
        stock_analysis::production_root::root_for_mode(test_mode).display()
    );
    // BR-192/Rule 2.5: reject a production dry-run configuration before the
    // singleton lease or any durable runtime can be opened. This check is
    // intentionally process-local and side-effect free so a running production
    // monitor cannot mask the unsafe configuration with an AlreadyRunning error.
    if !test_mode && std::env::var("V10_DRY_RUN_PUSH").as_deref() == Ok("1") {
        eprintln!(
            "[DurableDelivery][BR-192] production configuration rejected: V10_DRY_RUN_PUSH=1"
        );
        std::process::exit(2);
    }
    let read_only_history = matches!(
        selection_cli.event_command(),
        Some(stock_analysis::event::cli::EventCommand::History { .. })
    );
    let _monitor_instance_lease = if read_only_history {
        None
    } else {
        match acquire_monitor_instance_lease(test_mode) {
            Ok(lease) => Some(lease),
            Err(error) => {
                eprintln!("[BR-238] code={} {error}", error.code());
                std::process::exit(2);
            }
        }
    };
    if let Some(lease) = &_monitor_instance_lease {
        match HEALTH_SNAPSHOT_OWNER.lock() {
            Ok(mut owner) => *owner = Some((test_mode, lease.boot_id.clone())),
            Err(_) => log::error!("[health] snapshot owner lock poisoned"),
        }
    }
    // The startup health check and webhook can await indefinitely. Start
    // process liveness before either, but only for the leased resident entry.
    let mut operational_heartbeat = if selection_cli.requires_service_enablement() {
        let boot_id = _monitor_instance_lease
            .as_ref()
            .expect("resident monitor holds the singleton lease")
            .boot_id
            .clone();
        let mut consecutive_failures = 0;
        record_operational_heartbeat_result(
            health_cmd::write_process_heartbeat(test_mode, &boot_id, chrono::Utc::now()),
            &mut consecutive_failures,
        );
        let interval = operational_heartbeat_interval(health_cmd::HEARTBEAT_INTERVAL);
        Some(OperationalHeartbeatTask(Some(tokio::spawn(
            run_operational_heartbeat_scheduler(
                interval,
                chrono::Utc::now,
                move |now| health_cmd::write_process_heartbeat(test_mode, &boot_id, now),
                consecutive_failures,
            ),
        ))))
    } else {
        None
    };
    let mut durable_health_observer = if selection_cli.requires_service_enablement() {
        let boot_id = _monitor_instance_lease
            .as_ref()
            .expect("resident monitor holds the singleton lease")
            .boot_id
            .clone();
        Some(OperationalHeartbeatTask(Some(
            health_cmd::durable_delivery::start_resident(test_mode, boot_id),
        )))
    } else {
        None
    };

    // BR-241: reject an invalid P-01 compensation command after acquiring the
    // production singleton lease, but before audit/sink initialization or the
    // global durable startup barrier can resume an unrelated PushKind.
    let p01_compensation = selection_cli.p01_compensation_request().map(|request| {
        let requested_business_date = request.business_date();
        let captured_at = chrono::Local::now();
        match p01::classify_compensation_due(requested_business_date, captured_at) {
            p01::P01Due::Due(context) => {
                let capability = durable_delivery_runtime::authorize_p01_compensation_scope(
                    _monitor_instance_lease
                        .as_ref()
                        .expect("P-01 compensation requires the production monitor lease"),
                    &selection_cli,
                )
                .unwrap_or_else(|reason_code| {
                    eprintln!("[P-01][BR-241] compensation_rejected reason={reason_code}");
                    std::process::exit(2);
                });
                (context, captured_at, capability)
            }
            p01::P01Due::NotDue(reason) => {
                eprintln!(
                    "[P-01][BR-241] compensation_rejected business_date={} reason={:?}",
                    requested_business_date, reason
                );
                std::process::exit(2);
            }
        }
    });
    let selection_v2_enabled = match selection_cli.selection_v2_disabled_reason_code() {
        Some(reason_code) => {
            log::warn!(
                "[selection-v2][BR-183] capability=disabled reason_code={} providers=0 database_operations=0 sinks=0 schedulers=0",
                reason_code
            );
            false
        }
        None => true,
    };
    let review_mode = selection_cli.is_review();
    let e2e_mode = selection_cli.is_e2e();
    if stock_analysis::data_gateway::cffex_futures_delivery_live_supported() {
        log::info!("[R-08][BR-165][BR-199] component=cffex_futures_delivery capability=supported");
    } else {
        log::warn!(
            "[R-08][BR-165][BR-199] component=cffex_futures_delivery capability=unavailable reason_code=cffex_confirmed_delivery_authority_unavailable_v2; upstream only supplies a planned calendar without month-specific confirmation; EventCalendar sink remains blocked"
        );
    }
    if test_mode {
        std::env::set_var("STOCK_ENV_MODE", "test");
        std::env::set_var("V10_DRY_RUN_PUSH", "1");
        let durable_test_code = match allocate_durable_test_code() {
            Ok(test_code) => test_code,
            Err(error) => {
                eprintln!("[BR-051][BR-192] {error}");
                std::process::exit(2);
            }
        };
        std::env::set_var("DURABLE_DELIVERY_TEST_CODE", durable_test_code);
        match process_stock_list {
            Some(stock_list) => {
                for code in stock_list
                    .split(',')
                    .map(str::trim)
                    .filter(|code| !code.is_empty())
                {
                    if let Err(error) =
                        stock_analysis::risk::env_guard::validate_symbol_for_current_env(code)
                    {
                        eprintln!("[BR-051] --test 拒绝显式 STOCK_LIST: {error}");
                        std::process::exit(2);
                    }
                }
                std::env::set_var("STOCK_LIST", stock_list);
            }
            None => std::env::remove_var("STOCK_LIST"),
        }
    } else {
        std::env::set_var("STOCK_ENV_MODE", "prod");
    }
    if let Err(error) = durable_delivery_runtime::validate_runtime_delivery_mode() {
        log::error!("[DurableDelivery][BR-192] {error}");
        log::logger().flush();
        std::process::exit(2);
    }
    // BR-144/145: prove the delivery audit chain is readable and writable
    // before warming any sink. A failed preflight blocks ordinary pushes.
    let audit_preflight_started = std::time::Instant::now();
    let audit_preflight =
        tokio::task::spawn_blocking(stock_analysis::event::preflight_runtime_delivery_audit).await;
    match audit_preflight {
        Ok(Ok(receipt)) => {
            log_startup_profile(
                "delivery_audit_preflight",
                audit_preflight_started,
                process_started,
                "ok",
            );
            log::info!(
                "[AuditDegraded][BR-144] delivery audit preflight healthy: year={} previous_hash={:?}",
                receipt.year,
                receipt.previous_hash
            );
        }
        Ok(Err(error)) => {
            log_startup_profile(
                "delivery_audit_preflight",
                audit_preflight_started,
                process_started,
                "failed",
            );
            log::error!(
                "[event_bus.jsonl] initialization failed [AuditDegraded][BR-144] delivery audit preflight: {error}"
            );
            std::process::exit(2);
        }
        Err(error) => {
            log_startup_profile(
                "delivery_audit_preflight",
                audit_preflight_started,
                process_started,
                "worker_failed",
            );
            log::error!("[AuditDegraded][BR-144] delivery audit preflight worker failed: {error}");
            std::process::exit(2);
        }
    }
    let artifact_bind_started = std::time::Instant::now();
    if let Err(error) = durable_delivery_runtime::eager_bind_runtime_artifacts() {
        log_startup_profile(
            "durable_artifact_bind",
            artifact_bind_started,
            process_started,
            "failed",
        );
        log::error!(
            "[DurableDelivery][BR-192] eager artifact capability binding failed before sink initialization: {error}"
        );
        log::logger().flush();
        std::process::exit(2);
    }
    log_startup_profile(
        "durable_artifact_bind",
        artifact_bind_started,
        process_started,
        "ok",
    );

    // 修复 F20 (2026-06-29 codex review): 启动 banner 显示当前 LaunchStage

    // (从 env STAGE 读, 默认 Shadow). operator 一眼看清推送策略.

    use stock_analysis::opportunity::launch_gate;

    let stage = launch_gate::current_stage();

    log::info!("═══════════════════════════════════════════════════════════════");

    // v16.3 Commit 1: 启动 banner 打印 v16.3 paper_trade 默认值 (v15.1.1 硬规则 1)
    stock_analysis::trading::risk_adapter::print_startup_banner();

    // v17.1-r2 §3.6: L6 SinkRouter 暖身 (默认行为不变, 仅注册 ConsoleSink + MagiclawSink)
    // env opt-in 触发: STOCK_ANALYSIS_PUSH_V6_ENABLE=1 后 notify::push_governor_inner 才走 L6.route().
    let _sink_count = l6_sink::sink_count();
    let push_v6_enabled = std::env::var("STOCK_ANALYSIS_PUSH_V6_ENABLE")
        .ok()
        .as_deref()
        == Some("1");
    log::info!(
        "[v17.1-r2 §3.6] L6 SinkRouter 已就绪 ({} sinks); 推送路径 = {}",
        _sink_count,
        if push_v6_enabled {
            "L6 SinkRouter (env opt-in 启用)"
        } else {
            "默认 push_wechat (L5 未切到 L6, 回滚 env: STOCK_ANALYSIS_PUSH_V6_ENABLE=1 才走 L6)"
        }
    );

    // 2026-11-14 B1：新闻采集不再等 selection-v2 激活。此前 selection 关闭时
    // 走 uninitialized 注册（0 feeds），股票级 news_ai_assessment 整月断供；
    // selection 只应影响选票/候选 ingest，不应让新闻源整体不注册。
    let news_registration = news_aggregator_init::init_global_news_pipeline();
    log::info!(
        "[v17.4][BR-174] NewsAggregator 已初始化 ({} feeds registered; selection_v2_enabled={})",
        news_registration.feed_count,
        selection_v2_enabled
    );
    let br196_news_capability = match br196_test_delivery::capture_news_process_capability(
        selection_v2_enabled,
        news_registration.feed_count,
        news_registration.registered_feed_set_sha256,
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            log::error!("[BR-196] NewsFlash process capability capture failed: {error}");
            std::process::exit(2);
        }
    };

    // BR-091: delivery audit is persisted synchronously inside the governor;
    // the event bus below is observation/replay only and cannot acknowledge delivery.
    use stock_analysis::event::global_bus;
    let bus = global_bus();
    log::info!("[event_bus] delivery audit mode=synchronous_durable; bus=observation_only");

    // BR-141: JSONL initialization is awaited before the background consumer
    // starts, so setup failures cannot hide inside an unobserved nested task.
    let event_receiver = match bus.subscribe() {
        Ok(receiver) => receiver,
        Err(error) => {
            log::error!("[event_bus.jsonl] subscription failed: {error:?}");
            log::logger().flush();
            std::process::exit(2);
        }
    };
    let jsonl_writer_started = std::time::Instant::now();
    let mut jsonl_writer_handle = Some(
        match stock_analysis::event::JsonlWriter::spawn(
            event_receiver,
            runtime_data_path(test_mode, "event_bus"),
            1_827,
        )
        .await
        {
            Ok(handle) => handle,
            Err(error) => {
                log_startup_profile(
                    "jsonl_writer_init",
                    jsonl_writer_started,
                    process_started,
                    "failed",
                );
                log::error!("[event_bus.jsonl] initialization failed: {error}");
                log::logger().flush();
                std::process::exit(2);
            }
        },
    );
    log_startup_profile(
        "jsonl_writer_init",
        jsonl_writer_started,
        process_started,
        "ok",
    );
    log::info!(
        "[event_bus.jsonl] mode=enabled retention_days=1827 isolated_test={}",
        test_mode
    );

    // v17.x: DispatchTable 启动 audit (15 audit-marked rows: v17.6=3 + v17.7=6 + v17.8=6)
    notify::dispatch_table_init_audit();

    log::info!(
        "🚀 Stock Monitor 启动 | LaunchStage = {} | 推送策略 = {}",
        stage.name(),
        match stage {
            launch_gate::LaunchStage::Shadow => "推全量 (沙盘默认, F20 修复后 Shadow 也推)",

            launch_gate::LaunchStage::Gray => "仅 critical alert (止损/风控)",

            launch_gate::LaunchStage::Live => "全量推送",
        }
    );

    log::info!("═══════════════════════════════════════════════════════════════");

    // 启动时单次加载 runtime 配置。
    stock_analysis::config::load_all();

    // 配置激活后再打印阈值，避免输出 pre-load 默认值。
    log::info!(
        "[v17.4-D] screener_min_score={} | holding_health.dedup=on_same_state",
        stock_analysis::config::get_monitor_config().screener_min_score,
    );

    // --push 按当前调度窗口运行对应的 active dispatcher 后退出。

    let push_mode = selection_cli.is_push();

    // v14.0: dry-run 模式, 验证 dispatcher 加载 + 渲染, 不实际推送

    let push_dry_run = selection_cli.is_push_dry_run();

    // v70: 隔离 e2e 模式 (--e2e), 跑所有 v12 §14 + v13.1 测试模板。

    // v14.1 F7: stock_position.st_type 回填 (从 name LIKE 推断 ST/*ST)

    let backfill_st_type = selection_cli.is_backfill_st_type();

    // BR-170: refresh linked position-chain evidence through Magic TDX.

    let backfill_chain_name = selection_cli.is_backfill_chain_name();

    // v17.3 Task 5: Handle terminal event commands before entering long-running monitor loops.
    // Parse CLI args early to detect --replay / --history / --help before any background loops start.
    match selection_cli.event_command() {
        Some(stock_analysis::event::cli::EventCommand::Help) => {
            print_event_help();
            exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, 0).await;
        }
        Some(stock_analysis::event::cli::EventCommand::Replay {
            date,
            force,
            rate_ms,
        }) => {
            use stock_analysis::event::ReplayRunner;
            let publisher = MonitorReplayPublisher {
                notification: RealReplayNotificationSink,
                audit: FileReplayAuditSink::new(runtime_data_path(test_mode, "replay_audit")),
                dry_run_active: std::env::var("V10_DRY_RUN_PUSH").as_deref() == Ok("1"),
            };
            let base_dir = runtime_data_path(test_mode, "event_bus");
            let runner = ReplayRunner::new(base_dir, publisher);
            match runner.run(date, force, rate_ms).await {
                Ok(summary) => {
                    println!(
                        "[replay] date={} force={} mode={} attempted={} replayable={} published={} skipped={} failed={}",
                        date,
                        force,
                        if force { "FORCE" } else { "DRY-RUN" },
                        summary.attempted,
                        summary.replayable,
                        summary.published,
                        summary.skipped,
                        summary.failed
                    );
                    let exit_code = if summary.has_failures() { 1 } else { 0 };
                    exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, exit_code).await;
                }
                Err(error) => {
                    eprintln!("[replay] failed: {error}");
                    exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, 1).await;
                }
            }
        }
        Some(stock_analysis::event::cli::EventCommand::History {
            date,
            code,
            kind,
            limit,
            success_rate,
            sink,
        }) => {
            use stock_analysis::event::{
                format_history_lines, HistoryFilter, HistoryOrder, HistoryQuery, Window,
            };
            let base_dir = runtime_data_path(test_mode, "event_bus");
            let query = HistoryQuery::new(base_dir);
            let history_result = if success_rate {
                let window = date
                    .map(|d| {
                        let now = chrono::Local::now().date_naive();
                        let days = (now - d).num_days().max(1) as u32;
                        Window::Days(days)
                    })
                    .unwrap_or(Window::Days(1));
                match query
                    .push_success_rate(kind.as_deref(), window, sink.as_deref())
                    .await
                {
                    Ok(stats) => {
                        println!("[history.success_rate] {:?}", stats);
                        println!(
                            "total={} pushed={} failed={} denied={} deduped={} success_rate={:.2}%",
                            stats.total,
                            stats.pushed,
                            stats.failed,
                            stats.denied,
                            stats.deduped,
                            stats.success_rate * 100.0
                        );
                        Ok(())
                    }
                    Err(e) => Err(format!("success_rate query failed: {e}")),
                }
            } else {
                let filter = HistoryFilter {
                    date,
                    code,
                    kind,
                    limit: limit.unwrap_or(100),
                    order: HistoryOrder::Desc,
                };
                match query.query(filter).await {
                    Ok(entries) => {
                        println!("[history] {} entries", entries.len());
                        for line in format_history_lines(&entries) {
                            println!("{line}");
                        }
                        Ok(())
                    }
                    Err(e) => Err(format!("query failed: {e}")),
                }
            };
            let exit_code = match history_result {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("[history] {error}");
                    1
                }
            };
            exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, exit_code).await;
        }
        None => {
            // No event command — fall through to existing monitor behavior.
        }
    }

    let core_database_started = std::time::Instant::now();
    let core_database_path = match install_mode_owned_core_database(test_mode) {
        Ok(path) => {
            log_startup_profile(
                "core_database_bind",
                core_database_started,
                process_started,
                "ok",
            );
            path
        }
        Err(error) => {
            log_startup_profile(
                "core_database_bind",
                core_database_started,
                process_started,
                "failed",
            );
            log::error!("[DB init][BR-051][BR-183] {error}");
            exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, 2).await;
        }
    };
    log::info!(
        "[DB init][BR-051][BR-183] core database bound mode={} path={}",
        if test_mode { "test" } else { "production" },
        core_database_path.display()
    );

    // BR-192: counted producers remain frozen until every unresolved business
    // date has reached the durable local fixed point. P-01 compensation is an
    // exclusive single-kind command, so it deliberately skips this global
    // barrier and uses the P-01 stored-envelope reconcile seam instead.
    if p01_compensation.is_none() {
        let reconcile_started = std::time::Instant::now();
        match durable_delivery_runtime::ensure_startup_reconciled().await {
            Ok(evidence) => {
                log_startup_profile(
                    "durable_reconcile",
                    reconcile_started,
                    process_started,
                    "ok",
                );
                log::info!(
                    "[DurableDelivery][BR-192] startup fixed point reached progress={} resumed_sink_calls={} foreign_lease_boundaries={} manual_review_boundaries={} schedule_hydrations={}",
                    evidence.progress_count,
                    evidence.resumed_sink_calls,
                    evidence.non_progressable_foreign_attempts.len(),
                    evidence.non_progressable_manual_reviews.len(),
                    evidence.schedule_hydrations.len()
                );
                if !evidence.non_progressable_foreign_attempts.is_empty() {
                    log::warn!(
                        "[DurableDelivery][BR-192] non-expired foreign attempts retained without resend: {:?}",
                        evidence.non_progressable_foreign_attempts
                    );
                }
                if !evidence.non_progressable_manual_reviews.is_empty() {
                    log::warn!(
                        "[DurableDelivery][BR-192] uncertain decisions retained for manual review without resend: {:?}",
                        evidence.non_progressable_manual_reviews
                    );
                }
            }
            Err(error) => {
                log_startup_profile(
                    "durable_reconcile",
                    reconcile_started,
                    process_started,
                    "failed",
                );
                log::error!("[DurableDelivery][BR-192] producer activation blocked: {error}");
                exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, 2).await;
            }
        }
    } else {
        log::info!(
            "[P-01][BR-241] global durable startup reconciliation skipped; compensation owns only the P-01 BusinessDateOnce claim"
        );
    }

    if let Some((context, captured_at, capability)) = p01_compensation {
        let exit_code = match p01::run_p01_compensation_once(&capability, context, captured_at)
            .await
        {
            p01::P01RunOutcome::Delivered {
                decision_identity,
                receipt_sha256,
            } => {
                log::info!(
                            "[P-01][BR-241] compensation_delivered business_date={} decision={} receipt_sha256={}",
                            context.business_date,
                            decision_identity,
                            receipt_sha256
                        );
                0
            }
            p01::P01RunOutcome::AlreadyDelivered { decision_identity } => {
                log::info!(
                    "[P-01][BR-241] compensation_already_delivered business_date={} decision={}",
                    context.business_date,
                    decision_identity
                );
                0
            }
            p01::P01RunOutcome::AwaitingReconciliation { attempt_identity } => {
                log::error!(
                            "[P-01][BR-241] compensation_awaiting_reconciliation business_date={} attempt={}",
                            context.business_date,
                            attempt_identity
                        );
                2
            }
            p01::P01RunOutcome::RetryableFailure(failure)
            | p01::P01RunOutcome::TerminalFailure(failure) => {
                log::error!(
                            "[P-01][BR-241] compensation_failed business_date={:?} evidence_date={:?} reason_code={} retryable={} stage={}",
                            failure.business_date(),
                            failure.evidence_date(),
                            failure.reason_code(),
                            failure.retryable(),
                            failure.stage()
                        );
                2
            }
        };
        exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, exit_code).await;
    }

    log::info!(
        "实盘监控启动 | {} | 当前: {} | 模式: {}",
        if calendar::today_is_trading_day() {
            "交易日"
        } else {
            "非交易日"
        },
        calendar::session_label(),
        if test_mode {
            "测试"
        } else if review_mode {
            "复盘"
        } else {
            "正常"
        },
    );

    // 事件总线 — 允许多个消费者独立订阅监控事件（生产者无需感知消费者）

    use stock_analysis::monitor::event_bus::{EventBus, MonitorEvent};

    // v14.1 task #170: 探测 broker 数据源, 注册到全局 (用户决策: 未付费用公开数据)

    let broker_src = match stock_analysis::broker::detect_and_register() {
        Ok(source) => source,
        Err(error) => {
            log::error!("[broker] 启动失败: {}", error);
            exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, 2).await;
        }
    };

    log::info!("[broker] 启动完成 | 当前数据源 = {}", broker_src.label());

    // Market data is always served by the remote gRPC provider host.
    log::info!(
        "{}",
        stock_analysis::data_gateway::grpc_source::startup_banner()
    );

    if test_mode {
        log::info!("opening_readiness=not_applicable mode=test");
    } else if review_mode {
        log::info!("opening_readiness=not_applicable mode=review");
    }

    stock_analysis::strategy::v16_4::register_all();

    let health_check_started = std::time::Instant::now();
    let startup_health = health::health_check().await;
    log_startup_profile(
        "startup_health_check",
        health_check_started,
        process_started,
        if startup_health.all_ok() {
            "ok"
        } else {
            "degraded"
        },
    );
    if !startup_health.all_ok() {
        log::error!("[health] 启动健康检查失败: {:?}", startup_health);
        let health_alert_started = std::time::Instant::now();
        match webhook_alert::on_health_fail(&startup_health).await {
            Ok(webhook_alert::WebhookDelivery::Delivered) => {
                log::info!("[health] 失败告警已投递")
            }
            Ok(webhook_alert::WebhookDelivery::Disabled) => {
                log::warn!("[health] 失败告警未投递: webhook 未配置")
            }
            Ok(webhook_alert::WebhookDelivery::TestIsolated) => {
                log::info!("[health] 测试环境已隔离健康告警外发")
            }
            Err(error) => log::error!("[health] 失败告警投递失败: {}", error),
        }
        log_startup_profile(
            "startup_health_alert",
            health_alert_started,
            process_started,
            "completed",
        );
    }

    // BR-164: 盘中/盘后共用同一完整批次路由，不保留消费端旧源或第二套协议。
    log::info!(
        "[启动] K线统一路由（盘中/盘后）: magic_tdx (P1) → magic_tencent (P2) → \
         magic_sina (P3) → magic_baidu (P4) | HistoricalBarsGateway BR-164"
    );

    log::info!("[启动] 新闻轮询: GlobalNewsGateway（默认 120s，可由 NEWS_POLL_INTERVAL 覆盖）");

    log::info!("[启动] 盘后回溯: SinaInstrumentNewsGateway（15:30 后, 30 天, 持仓代码）");

    // v14.1 F7: stock_position.st_type 回填 (从 name LIKE 推断)

    if backfill_st_type {
        log::info!("[v14.1 F7] --backfill-st-type 模式启动 | 从 name 字段推断 ST/*ST");

        use stock_analysis::database::DatabaseManager;

        let db = DatabaseManager::get();

        let exit_code = match db.backfill_st_type() {
            Ok(n) => {
                log::info!("[v14.1 F7] 回填完成 | 更新行数 = {}", n);
                0
            }
            Err(error) => {
                log::error!("[v14.1 F7] 回填失败: {error}");
                2
            }
        };

        exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, exit_code).await;
    }

    // BR-170: terminal refresh and evidence audit for every open position.

    if backfill_chain_name {
        log::info!("[BR-170] --backfill-chain-name 模式启动 | Magic TDX BoardDataGateway 完整批次");

        use stock_analysis::data_gateway::{refresh_position_chains, PositionChainRefreshStatus};
        use stock_analysis::database::DatabaseManager;

        let db = DatabaseManager::get();

        let exit_code = match db.get_all_open_positions() {
            Ok(positions) => {
                let codes = positions
                    .into_iter()
                    .map(|position| position.code)
                    .collect::<Vec<_>>();
                let report = refresh_position_chains(db, &codes).await;
                for outcome in &report.outcomes {
                    match &outcome.status {
                        PositionChainRefreshStatus::Assigned { inserted } => log::info!(
                            "[BR-170] code={} status=assigned inserted={inserted}",
                            outcome.code
                        ),
                        PositionChainRefreshStatus::VerifiedEmpty { cleared_positions } => {
                            log::info!(
                                "[BR-170] code={} status=verified_empty cleared_positions={cleared_positions}",
                                outcome.code
                            )
                        }
                        PositionChainRefreshStatus::Failed {
                            reason_code,
                            retryable,
                            message,
                        } => log::error!(
                            "[BR-170] code={} status=failed reason_code={} retryable={} error={}",
                            outcome.code,
                            reason_code,
                            retryable,
                            message
                        ),
                    }
                }
                log::info!(
                    "[BR-170] 回填完成 | requested={} assigned={} verified_empty={} failed={}",
                    codes.len(),
                    report.assigned(),
                    report.verified_empty(),
                    report.failed()
                );
                if report.has_failures() {
                    2
                } else {
                    0
                }
            }
            Err(error) => {
                log::error!("[BR-170] 持仓代码加载失败: {error}");
                2
            }
        };

        exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, exit_code).await;
    }

    if review_mode {
        log::info!("[复盘] --review 终端模式启动，完成后退出，不进入常驻监控");
        // BR-147: 收盘估值原本只在常驻主循环的盘后分支计算。--review 在主循环
        // 启动前返回，因此手动复盘永远拿不到当日估值，banner 与复盘正文只能显示
        // 上一交易日的结果。此处复用与主循环完全相同的入口，且必须在
        // evaluate_account_mode_hook 之前执行，使刷新出的 note 携带当日估值。
        // 落库按 run_id 内容哈希幂等，重复执行不会产生重复批次。
        {
            let now = chrono::Local::now();
            if stock_analysis::calendar::is_trading_day(now.date_naive())
                && closing_valuation_runtime::eligible_after_close(now.fixed_offset())
            {
                match closing_valuation_runtime::run_closing_valuation_once(now.date_naive()).await
                {
                    Ok(receipt) => log::info!(
                        "[BR-147] closing valuation persisted: run_id={} inserted={}",
                        receipt.run_id,
                        receipt.inserted
                    ),
                    // §2.2: 估值失败保持显式，不用旧批次或 0 值冒充当日结果。
                    Err(error) => log::error!("[BR-147] closing valuation failed: {error}"),
                }
            } else {
                log::info!(
                    "[BR-147] closing valuation skipped: trading_day={} after_close={}",
                    stock_analysis::calendar::is_trading_day(now.date_naive()),
                    closing_valuation_runtime::eligible_after_close(now.fixed_offset())
                );
            }
        }
        // BR-194: strict review dispatchers own their declared dependencies.
        // Do not run the normal AccountMode/DataMode notification hooks here:
        // those hooks are independent sink calls and would make `--review`
        // report delivery before any review task has acquired its evidence.
        let result = match ReviewExecutionPath::StrictDispatchers {
            ReviewExecutionPath::StrictDispatchers => run_review_only().await,
        };
        let exit_code = match result {
            Ok(()) => 0,
            Err(error) => {
                log::error!("[复盘] {error}. exit 2.");
                2
            }
        };
        exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, exit_code).await;
    }

    if test_mode {
        log::info!("[v30] --test 模式启动");

        if selection_cli.is_e2e() {
            // 兼容历史参数：`--test --e2e` 走 E2E 完整模板验收；
            // `--push-dry-run` 通过 explicit_dry_run 开关进入隔离审计路径。
            log::info!("[v70] --test --e2e 模式启动 — 跑所有 v12 §14 模板 (忽略时间窗口)");
            let exit_code = match e2e_all_templates_run(push_dry_run, &br196_news_capability).await
            {
                Ok(()) => 0,
                Err(error) => {
                    log::error!("[v70][BR-051][BR-103] E2E 失败: {error}");
                    2
                }
            };
            exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, exit_code).await;
        }

        if selection_cli.is_v13_diag() {
            // v13.27: 端到端诊断 (5 dispatcher 全链路, 输出 data/v13_diag_report.json)

            let exit_code = match v13_diag::report_v13_diag().await {
                Ok(()) => 0,
                Err(error) => {
                    log::error!("[v13.27] diagnostic failed: {error}");
                    2
                }
            };

            exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, exit_code).await;
        }

        if !selection_cli.is_e2e() {
            // 兼容历史单一 `--test` 入口：仍保持完整模板闭环验收。
            // 与 `--test --push-dry-run` 的差异仅在于是否走外部投递/回执校验。
            if let Err(error) = e2e_all_templates_run(push_dry_run, &br196_news_capability).await {
                log::error!("[v30][BR-108] --test 批次拒绝: {error}");
                exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, 2).await;
            }

            log::info!("[v30] --test 完成");
        }

        exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, 0).await;
    } else if push_dry_run {
        // v70: 隔离 e2e 模式 (--e2e) — 跑所有 v12 §14 + v13.1 测试模板。
        // 仅当未开启 --test 时才独立触发。
        if e2e_mode {
            log::info!("[v70] E2E 模式启动 — 跑所有 v12 §14 模板 (忽略时间窗口)");
            let exit_code = match e2e_all_templates_run(true, &br196_news_capability).await {
                Ok(()) => 0,
                Err(error) => {
                    log::error!("[v70][BR-051][BR-103] E2E 失败: {error}");
                    2
                }
            };
            exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, exit_code).await;
        }

        log::info!("[v14.0] --push-dry-run 模式启动");
        if let Err(error) = run_daily_pushes_dry_run().await {
            log::error!("[v14.0] --push-dry-run 失败: {error}");
            exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, 2).await;
        }

        log::info!("[v14.0] --push-dry-run 完成");

        exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, 0).await;
    } else if push_mode {
        // v30: --push 模式 (修复 v22 死代码)

        //   按当前窗口运行对应的 active dispatcher 后退出，时刻来自 OpportunitySchedule::default()

        //   替代 v17.6 写死的 09:00 / 10:30 / 11:00 / 14:30 / 19:00

        log::info!("[v30] --push 模式启动");

        if let Err(error) = run_daily_pushes().await {
            log::error!("[v30][BR-108] --push 批次拒绝: {error}");
            exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, 2).await;
        }

        log::info!("[v30] --push 完成");

        exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, 0).await;
    } else if !selection_cli.requires_service_enablement() {
        log::warn!(
            "[monitor] non-service 入口命中短路路径：未匹配到已识别终端模式，已完成 JSONL 初始化并安全退出"
        );
        exit_after_jsonl_writer(bus, &mut jsonl_writer_handle, 0).await;
    } else {
        // The existing startup barrier has completed. Observe a genuinely new
        // current zero head before any resident input writer starts.
        g5b_v2::initialize_before_input_writers().await;
        // Recover saved P05 Units even on non-trading days before the resident
        // market wait. This cannot acquire a new batch or seed a Test CLI.
        if let Err(e) = push_templates::dispatch_auction_candidate_unit_tick(false).await {
            log::warn!("[P05 Unit] resident saved recovery blocked: {e}");
        }
        push_templates::initialize_p05_family_before_window().await;
        let dryrun_reporter = dryrun_report::spawn_dryrun_reporter(1_800);

        // 订阅者示例：独立任务消费告警/扫描事件并写入审计日志，

        // 与告警推送（生产者）完全解耦——新增消费者无需改动 push_wechat。

        let mut event_rx = EventBus::global().subscribe();
        let market_action_state = std::sync::Arc::new(std::sync::Mutex::new(
            crate::v17_sources::MarketActionState::default(),
        ));

        let event_consumer = tokio::spawn(async move {
            loop {
                match event_rx.recv().await {
                    Ok(ev) => match &ev {
                        MonitorEvent::Alert { title, success } => {
                            log::info!("[event_bus] 告警事件 success={} | {}", success, title);
                        }

                        MonitorEvent::OpportunityScan { candidates } => {
                            log::info!("[event_bus] 机会扫描完成，候选 {} 个", candidates);
                        }

                        // 修复 P3.6: 处理新事件类型
                        MonitorEvent::OrderUpdate {
                            code: _,

                            action: _,

                            shares: _,
                        } => {
                            if let Some(attempt) =
                                crate::v17_sources::handle_monitor_event(&ev, &market_action_state)
                                    .await
                            {
                                log::info!(
                                    "[event_bus] OrderUpdate → {:?} code={:?} pushed={:?} len={}",
                                    attempt.kind,
                                    attempt.code,
                                    attempt.outcome,
                                    attempt.rendered_len
                                );
                            }
                        }

                        MonitorEvent::PriceUpdate {
                            code,

                            change_pct,

                            reason,
                        } => {
                            log::info!(
                                "[event_bus] 价格变动 {}({:+.2}%) {}",
                                code,
                                change_pct,
                                reason
                            );
                        }

                        MonitorEvent::DataQuality {
                            source,

                            issue,

                            severity,
                        } => match severity {
                            stock_analysis::monitor::event_bus::DataQualityLevel::Warn => {
                                log::warn!("[event_bus] 数据质量 {}: {}", source, issue);
                            }

                            stock_analysis::monitor::event_bus::DataQualityLevel::Error => {
                                log::error!(
                                    "[event_bus] 数据质量 {}: {} (功能降级)",
                                    source,
                                    issue
                                );
                            }

                            stock_analysis::monitor::event_bus::DataQualityLevel::Fatal => {
                                log::error!("[event_bus] 数据质量 {}: {} (致命)", source, issue);
                            }
                        },

                        MonitorEvent::Info(msg) => log::info!("[event_bus] {}", msg),
                    },

                    // Lagged：消费过慢丢失部分事件，记录后继续
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        log::warn!("[event_bus] 消费滞后，丢失 {} 条事件", n);
                    }

                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        // BR-255: once an epoch exists, every service startup verifies its
        // complete retained state and frozen source prefix. This path is
        // verify-only: a missing epoch remains eligible for the normal daily
        // activation window, and any failure is reported without preventing
        // unrelated long-running trading tasks from starting.
        match attribution_epoch_runtime::run_attribution_epoch_startup_verify(
            stock_analysis::database::DatabaseManager::get(),
        ) {
            attribution_epoch_runtime::AttributionEpochStartupOutcome::Verified(receipt) => {
                log::info!(
                    "[attribution-epoch][startup] verified epoch_id={} receipt_hash={}",
                    receipt.epoch_id,
                    receipt.receipt_hash
                );
            }
            attribution_epoch_runtime::AttributionEpochStartupOutcome::MissingOrUnavailable {
                code,
                retryable,
            } => {
                log::warn!(
                    "[attribution-epoch][startup] missing_or_unavailable code={code} retryable={retryable}"
                );
            }
            attribution_epoch_runtime::AttributionEpochStartupOutcome::FailedIntegrity { code } => {
                log::error!("[attribution-epoch][startup] failed_integrity code={code}");
            }
        }

        // BR-108/BR-116: establish the conservative governance context before
        // any long-running loop starts. This must run outside the market-active
        // branch so after-hours, weekends, and startup source failures can still
        // produce governed state alerts instead of repeating banner-unavailable.
        if !evaluate_account_mode_hook(true).await {
            log::error!(
                "[startup-governance][BR-108/BR-116] AccountMode notification unconfirmed; context remains conservative and periodic retry stays eligible"
            );
        }
        evaluate_data_mode_hook().await;
        audit_full_market_rankings_unavailable("monitor_startup");

        // 任务#3: 启动时快照过期检查（stale 则推提醒；每日去重）
        check_snapshot_staleness_and_notify().await;

        let paper_scans = PaperScanSession::new();
        let main_loops = async {
            // Phase 3: 移除 news_pipeline_loop_v15_3 (#2)；统一新闻 Gateway
            // 已由 news_monitor_loop 消费，旧 loop 会重复取数。
            tokio::join!(
                p01::p01_scheduler_loop(),
                monitor_loop(&paper_scans),
                news_monitor_loop(selection_v2_enabled),
                data_mode_monitor_loop(),
                retained_market_observation::run()
            );
        };

        // Phase 3: 移除 poll_news_loop (#3)；news_monitor_loop 已消费统一新闻
        // Gateway，旧 loop 会重复取数并重复写入。

        // 盘后回溯调度：30 min tick，15:30 后通过统一个股新闻 Gateway
        // 抓取持仓股近 30 天事实。

        let post_close_news = tokio::spawn(post_close_news_scheduler());
        // 6.6：交易日 16:30 后为活跃票预取财报缓存（ticket_fundamentals CLI）。
        let post_close_fundamentals = tokio::spawn(post_close_fundamentals_scheduler());
        // 明日计划 16:00：独立调度，不再依赖 market_loop 的盘后分支。
        let post_close_plan = tokio::spawn(post_close_plan_scheduler());
        // 社保/养老金：盘中数据入库后 21:50 由 monitor 自己触发，不再依赖外部 launchd。
        let social_holdings_push = tokio::spawn(social_holdings_push_scheduler());
        // 观察池定向监控（2026-10-18）：盘中每 30 秒扫异动，只落日志不推送。
        let watch_pool_monitor = tokio::spawn(watch_pool_monitor_loop());
        // 7.4：10:30/14:00 各一次多周期只读评估（ExternalV1 minute）。
        let intraday_multi_timeframe = tokio::spawn(intraday_multi_timeframe_loop());
        // 观察池竞价观测（2026-10-18）：09:25 拉竞价终态，比实时扫描早 5 分钟。
        let auction_watch = tokio::spawn(auction_watch_loop());
        let post_session_review = spawn_post_session_review_scheduler(selection_v2_enabled);
        // 2026-08-31: 复盘欠账补推 (启动一次性)。等待 durable startup
        // reconciliation (producer_ready 屏障) 完成, 30s × 20 ≈ 10 分钟上限;
        // 错过窗口/未启动的复盘任务在此补推。每日 19:00 窗口内 scheduler 还会
        // 再触发一次, 启动补推失败不阻塞任何主流程。
        let review_backfill = tokio::spawn(async move {
            for _ in 0..20 {
                if durable_delivery_runtime::runtime_producer_ready() {
                    match run_review_backfill().await {
                        Ok(summary) if summary.pushed > 0 || summary.valuation_backfilled > 0 => {
                            log::warn!(
                                "[复盘补推] 启动补推有进展 pushed={} already_delivered={} skipped={} no_data={} failed={} valuation_backfilled={} valuation_failed={}",
                                summary.pushed,
                                summary.already_delivered,
                                summary.skipped,
                                summary.no_data,
                                summary.failed,
                                summary.valuation_backfilled,
                                summary.valuation_failed
                            )
                        }
                        Ok(summary) => {
                            if summary.failed > 0
                                || summary.no_data > 0
                                || summary.skipped > 0
                                || summary.valuation_failed > 0
                            {
                                log::warn!(
                                    "[复盘补推] 启动扫描仍有未投递任务 failed={} no_data={} skipped={} valuation_failed={}；保留欠账，不记作完成",
                                    summary.failed,
                                    summary.no_data,
                                    summary.skipped,
                                    summary.valuation_failed
                                );
                            } else {
                                log::info!("[复盘补推] 启动扫描无欠账");
                            }
                        }
                        Err(error) => log::warn!("[复盘补推] 启动补推失败: {error}"),
                    }
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
            log::warn!("[复盘补推] 启动补推放弃: durable startup reconciliation 10 分钟超时");
        });
        let position_chain_refresh = tokio::spawn(position_chain_refresh_loop());
        let opening_static_readiness = tokio::spawn(opening_static_readiness_loop());
        let opening_live_readiness = tokio::spawn(opening_live_readiness_loop());
        // 全市场日线：独立任务，21:30 起跑，不占 market_loop（理由见函数注释）。
        let full_universe_bars = tokio::spawn(full_universe_bars_loop());
        // 龙虎榜归档同步：21:40 起跑（ReviewLhb 21:00 推送之后）。
        let lhb_sync = tokio::spawn(lhb_sync_loop());
        // T0Evidence 证据缺省降级事件（对端 3faa9d8 起在 Subscribe 通道推送）：
        // **纯观测**订阅，只记录与计数，不参与任何准入门控。未配置外连 bundle 时
        // 保持长驻（不返回），避免被生命周期监督当成提前结束；循环自身退避重连。
        let t0_evidence_degradation = tokio::spawn(async move {
            match std::env::var_os("GRPC_MARKET_CLIENT_BUNDLE") {
                Some(value) if !value.is_empty() => {
                    stock_analysis::data_gateway::t0_evidence_degradation::
                        run_degradation_subscriber(std::path::PathBuf::from(value))
                        .await
                }
                _ => {
                    log::info!(
                        "[t0_evidence_degraded] 未配置 GRPC_MARKET_CLIENT_BUNDLE，观测订阅不启动"
                    );
                    std::future::pending::<()>().await
                }
            }
        });
        let background_tasks = vec![
            (
                "operational_heartbeat",
                operational_heartbeat
                    .as_mut()
                    .expect("resident heartbeat task was started")
                    .take(),
            ),
            (
                "durable_health_observer",
                durable_health_observer
                    .as_mut()
                    .expect("resident durable health observer was started")
                    .take(),
            ),
            ("dryrun_reporter", dryrun_reporter),
            ("monitor_event_consumer", event_consumer),
            ("post_close_news", post_close_news),
            ("social_holdings_push", social_holdings_push),
            ("post_session_review", post_session_review),
            ("review_backfill", review_backfill),
            ("position_chain_refresh", position_chain_refresh),
            ("opening_static_readiness", opening_static_readiness),
            ("opening_live_readiness", opening_live_readiness),
            ("full_universe_bars", full_universe_bars),
            ("lhb_sync", lhb_sync),
            (
                "t0_evidence_degradation_subscriber",
                t0_evidence_degradation,
            ),
        ];

        let shutdown_signal = async {
            tokio::signal::ctrl_c()
                .await
                .map_err(|error| format!("install/receive SIGINT handler: {error}"))?;
            log::warn!("收到 SIGINT，正在优雅关闭监控...");
            Ok(())
        };
        if let Err(error) = supervise_long_running_lifecycle(
            bus,
            &mut jsonl_writer_handle,
            &paper_scans,
            background_tasks,
            main_loops,
            shutdown_signal,
        )
        .await
        {
            log::error!("[BR-141] monitor lifecycle failed: {error}");
            log::logger().flush();
            std::process::exit(2);
        }
        log::info!("监控已安全关闭");
    }
}

#[cfg(test)]
fn contains_legacy_manual_trade_flag(args: &[String]) -> bool {
    args.iter()
        .any(|argument| matches!(argument.as_str(), "--buy" | "--sell"))
}

#[cfg(test)]
fn terminal_review_requested(args: &[String]) -> bool {
    args.iter().any(|argument| argument == "--review")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReviewExecutionPath {
    StrictDispatchers,
}

#[cfg(test)]
fn review_execution_path(args: &[String]) -> ReviewExecutionPath {
    debug_assert!(terminal_review_requested(args));
    ReviewExecutionPath::StrictDispatchers
}

fn review_timeout_secs() -> u64 {
    std::env::var("MONITOR_REVIEW_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|&value| value > 0)
        .unwrap_or(300)
}

fn apply_durable_review_hydrations(
    schedule: &mut review_batch::ReviewScheduleState,
) -> Result<std::collections::BTreeSet<review_batch::ReviewTask>, String> {
    let hydrations = durable_delivery_runtime::pending_schedule_hydrations()?;
    if hydrations.is_empty() {
        return Ok(std::collections::BTreeSet::new());
    }
    apply_durable_review_hydrations_and_acknowledge(
        schedule,
        &hydrations,
        durable_delivery_runtime::acknowledge_local_schedule_hydrations,
    )
}

fn apply_durable_review_hydrations_and_acknowledge(
    schedule: &mut review_batch::ReviewScheduleState,
    hydrations: &[stock_analysis::durable_delivery::ScheduleHydration],
    acknowledge: impl FnOnce(&std::collections::BTreeSet<String>) -> Result<(), String>,
) -> Result<std::collections::BTreeSet<review_batch::ReviewTask>, String> {
    let mut candidate = schedule.clone();
    let application = candidate.apply_durable_hydrations_with_evidence(hydrations)?;
    acknowledge(&application.transition_identities)?;
    *schedule = candidate;
    let applied = application.tasks;
    if !applied.is_empty() {
        log::info!(
            "[复盘调度][BR-140][BR-192] applied durable task hydration date={} tasks={:?} transitions={}",
            schedule.date(),
            applied,
            application.transition_identities.len()
        );
    }
    Ok(applied)
}

/// 手动复盘：`cargo run --bin monitor -- --review`

async fn run_review_only() -> Result<(), String> {
    log::info!("[复盘] 手动触发盘后分析...");

    // 修复 P0-G (2026-06-30 codex review): 顶层 5min fast-fail (BR-009).

    // 沙箱 / 数据源全失联时, 进程可能在 reqwest 内部回调里死锁,

    // 5min 后显式 exit 2 + ERROR 日志, 不推送噪声给用户.

    let review_timeout_secs = review_timeout_secs();

    log::info!(
        "[复盘] 顶层超时保护: {}s (env MONITOR_REVIEW_TIMEOUT_SECS 可覆盖)",
        review_timeout_secs
    );

    // BR-223: 无生产者 PushKind 启动声明 (Once 保护, 每次进程只打一次)
    static IPO_NO_PRODUCER_BANNER: std::sync::Once = std::sync::Once::new();
    IPO_NO_PRODUCER_BANNER.call_once(|| {
        log::warn!(
            "[BR-223] PushKind::IpoListingApproval / IpoProspectus disabled=no_producer; \
             仅 IpoCatalyst 有静态供应链表生产者"
        );
    });

    let review_start = std::time::Instant::now();

    let due: std::collections::BTreeSet<_> = review_batch::ReviewTask::ALL.into_iter().collect();
    // 2026-08-06: --review CLI 手动触发 → at_manual (跳过 21:00 龙虎榜门,
    // R-04/R-07 立即尝试; 未发布数据 dispatcher 降级 + 出声)。
    let context = review_batch::ReviewRunContext::at_manual(chrono::Local::now().naive_local());
    log::info!(
        "[复盘][BR-140] effective_review_date={} observed_at={} manual_override=true",
        context.review_date(),
        context.observed_at().format("%Y-%m-%dT%H:%M:%S")
    );
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(review_timeout_secs),
        run_strict_review_only_inner(&due, context),
    )
    .await;

    match outcome {
        Ok(Ok(batch)) => {
            let deferred = batch
                .tasks
                .iter()
                .filter_map(|(task, outcome)| match outcome {
                    review_batch::ReviewTaskOutcome::DeferredUntil { at, .. } => {
                        Some(format!("{}@{}", task.label(), at.to_rfc3339()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            let mut audit_state =
                review_batch::ReviewScheduleState::for_date(context.review_date());
            let durable_tasks = apply_durable_review_hydrations(&mut audit_state)?;
            let legacy_batch = batch.without_tasks(&durable_tasks);
            let transitions = audit_state.apply_for_run(&legacy_batch, context);
            if !transitions.is_empty() {
                if let Err(error) =
                    review_batch::append_task_transition_audit(transitions, context.review_date())
                {
                    return Err(format!("[BR-110][BR-140] 逐任务结果审计失败: {error}"));
                }
            }
            if !deferred.is_empty() {
                log::warn!(
                    "[复盘][BR-209] A-10 静默期前置延后；A-10 本任务 provider/renderer/sink 均未调用，请在指定时间后重新执行 --review: {:?}",
                    deferred
                );
            }
            let task_statuses = batch
                .tasks
                .iter()
                .map(|(task, outcome)| format!("{}:{}", task.label(), outcome.status_label()))
                .collect::<Vec<_>>();
            match batch.completion() {
                review_batch::ReviewCompletion::Complete => {
                    log::info!(
                        "[复盘][BR-212] ======== 盘后分析完整完成 ({}s) statuses={:?} ========",
                        review_start.elapsed().as_secs(),
                        task_statuses
                    );
                    Ok(())
                }
                review_batch::ReviewCompletion::Partial => {
                    log::warn!(
                        "[复盘][BR-212] ======== 盘后分析部分完成 ({}s) statuses={:?}; 已保留确认投递，未完成任务保持原状态 ========",
                        review_start.elapsed().as_secs(),
                        task_statuses
                    );
                    Ok(())
                }
                review_batch::ReviewCompletion::NoDelivery if !deferred.is_empty() => {
                    Err(format!(
                        "[BR-140][BR-209][BR-212] 严格盘后复盘没有确认投递；A-10 已在数据请求前延后，请在以下时间后重新运行 --review: {}",
                        deferred.join(", ")
                    ))
                }
                review_batch::ReviewCompletion::NoDelivery => Err(
                    "[BR-140][BR-212] 严格盘后复盘没有任何确认投递；逐任务状态已写审计"
                        .to_string(),
                ),
            }
        }

        Ok(Err(error)) => Err(format!("关键数据不可用: {error}")),

        Err(_elapsed) => Err(format!(
            "{}s 超时未完成, 上游数据源可能全部不可用 / 网络黑洞 / 死锁",
            review_timeout_secs
        )),
    }
}

#[cfg(test)]
mod tests_br212_review_cli_completion {
    #[test]
    fn br212_review_cli_has_distinct_complete_partial_and_no_delivery_branches() {
        let source = include_str!("main.rs");
        let run_review_only = source
            .split("async fn run_review_only()")
            .nth(1)
            .expect("run_review_only declaration")
            .split("async fn run_strict_review_only_inner(")
            .next()
            .expect("run_review_only body");

        for required in [
            "ReviewCompletion::Complete",
            "ReviewCompletion::Partial",
            "ReviewCompletion::NoDelivery",
            "盘后分析完整完成",
            "盘后分析部分完成",
        ] {
            assert!(run_review_only.contains(required), "missing {required}");
        }
        assert!(!run_review_only.contains("batch.has_confirmed_delivery()"));
        assert!(run_review_only.contains("严格盘后复盘没有任何确认投递"));
        assert!(!run_review_only.contains("should_treat_no_delivery_as_non_fatal"));
    }
}

/// BR-194: strict review enters the dependency-partitioned post-session
/// dispatcher directly; account/banner state is evaluated only by the tasks
/// whose declared dependency requires it.
async fn run_strict_review_only_inner(
    due: &std::collections::BTreeSet<review_batch::ReviewTask>,
    context: review_batch::ReviewRunContext,
) -> Result<review_batch::ReviewBatchOutcome, String> {
    push_templates::dispatch_post_session_review(context, due).await
}

fn post_session_review_window_open(now: chrono::NaiveDateTime, is_trading_day: bool) -> bool {
    let threshold = chrono::NaiveTime::from_hms_opt(19, 0, 0)
        .expect("BR-139 post-session review threshold must be valid");
    is_trading_day && now.time() >= threshold
}

struct ReviewAttemptLease {
    active: &'static std::sync::atomic::AtomicBool,
}

impl ReviewAttemptLease {
    fn try_acquire(active: &'static std::sync::atomic::AtomicBool) -> Result<Self, String> {
        active
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .map_err(|_| {
                "BR-239 previous strict review attempt is already in flight; retry suppressed"
                    .to_owned()
            })?;
        Ok(Self { active })
    }
}

impl Drop for ReviewAttemptLease {
    fn drop(&mut self) {
        self.active
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

async fn run_tracked_review_attempt_with_timeout<Future, Output>(
    active: &'static std::sync::atomic::AtomicBool,
    timeout: std::time::Duration,
    future: Future,
) -> Result<Output, String>
where
    Future: std::future::Future<Output = Result<Output, String>> + Send + 'static,
    Output: Send + 'static,
{
    let lease = ReviewAttemptLease::try_acquire(active)?;
    // A timed-out JoinHandle is deliberately detached. The lease lives inside
    // the task and therefore remains held until every awaited blocking worker
    // has returned; subsequent scheduler ticks fail closed without overlap.
    let worker = tokio::spawn(async move {
        let _lease = lease;
        future.await
    });
    match tokio::time::timeout(timeout, worker).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(format!("strict review worker join failed: {error}")),
        Err(_) => Err(format!(
            "strict review timed out after {}s; detached worker remains in flight",
            timeout.as_secs()
        )),
    }
}

async fn attempt_post_session_review(
    due: &std::collections::BTreeSet<review_batch::ReviewTask>,
) -> Result<review_batch::ReviewBatchOutcome, String> {
    static REVIEW_ATTEMPT_ACTIVE: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    let timeout_secs = review_timeout_secs();
    // 2026-08-06: 手动 --review 用 at_manual — 跳过 21:00 龙虎榜发布门,
    // R-04/R-07 立即尝试 (未发布数据 dispatcher 内部降级)。
    let context = review_batch::ReviewRunContext::at_manual(chrono::Local::now().naive_local());
    let due = due.clone();
    run_tracked_review_attempt_with_timeout(
        &REVIEW_ATTEMPT_ACTIVE,
        std::time::Duration::from_secs(timeout_secs),
        async move { run_strict_review_only_inner(&due, context).await },
    )
    .await
}

/// 复盘欠账补推扫描窗口: 最近 N 个交易日 (不含今天)。今天由现有
/// due_tasks/Retry 机制管; 补推只覆盖历史交易日 (review_date < 今天)。
const BACKFILL_SCAN_TRADING_DAYS: usize = 5;

/// 2026-08-31: 纳入欠账扫描的复盘任务。A-01 (PaperReview) 是 notify 层
/// 非 counted 推送 (BR-192 设计, 无 durable 决策可判定欠账) → 排除, 避免
/// 跨天补推产生重复推送。
const BACKFILL_REVIEW_TASKS: [review_batch::ReviewTask; 8] = [
    review_batch::ReviewTask::R04,
    review_batch::ReviewTask::R07,
    review_batch::ReviewTask::R08,
    review_batch::ReviewTask::R09,
    review_batch::ReviewTask::R11,
    review_batch::ReviewTask::R12,
    review_batch::ReviewTask::R13,
    review_batch::ReviewTask::A10,
];

fn backfill_task_push_kind(
    task: review_batch::ReviewTask,
) -> Result<stock_analysis::durable_delivery::PushKind, String> {
    use stock_analysis::durable_delivery::PushKind;
    Ok(match task {
        review_batch::ReviewTask::R04 => PushKind::ReviewLhb,
        review_batch::ReviewTask::R07 => PushKind::TomorrowWatch,
        review_batch::ReviewTask::R08 => PushKind::EventCalendar,
        review_batch::ReviewTask::R09 => PushKind::ReviewProviderTopN,
        review_batch::ReviewTask::R11 => PushKind::PositionReview,
        review_batch::ReviewTask::R12 => PushKind::ReviewBacktest,
        review_batch::ReviewTask::R13 => PushKind::WatchlistTracking,
        review_batch::ReviewTask::A10 => PushKind::CatalystReview,
        other => {
            return Err(format!(
                "复盘补推不支持任务 {} (非 counted 或无政策行)",
                other.label()
            ))
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct BackfillScanSummary {
    pushed: usize,
    already_delivered: usize,
    skipped: usize,
    no_data: usize,
    failed: usize,
    valuation_backfilled: usize,
    valuation_already_present: usize,
    valuation_failed: usize,
}

/// 复盘任务欠账补推 (2026-08-31): 历史交易日 (review_date < 今天) 的复盘
/// 任务若未投递 (无 claim → 补跑; RejectedDurable → 授权重试), 下次启动 /
/// 每日复盘窗口自动补推。逐任务独立 try — 一个失败不阻塞其他
/// (apply_durable_review_hydrations Err 卡死教训)。补推完成 claim 落
/// Delivered → 下次扫描幂等跳过; 失败保留 RejectedDurable → 下次再试。
/// 补推扫描日期集: 最近 N 个交易日 (不含 today), 从旧到新。
fn backfill_scan_dates(today: chrono::NaiveDate) -> Vec<chrono::NaiveDate> {
    let mut dates = Vec::new();
    let mut cursor = today;
    while dates.len() < BACKFILL_SCAN_TRADING_DAYS {
        cursor = match stock_analysis::calendar::verified_prev_a_share_trading_day(cursor) {
            Ok(date) => date,
            Err(error) => {
                log::warn!("[复盘补推] 交易日历不可用, 提前结束扫描: {error}");
                break;
            }
        };
        dates.push(cursor);
    }
    dates.reverse(); // 从旧到新 — 先补最旧的欠账
    dates
}

enum BackfillValuationState {
    Backfilled(stock_analysis::database::closing_valuation::SaveClosingValuationReceipt),
    AlreadyPresent,
}

/// 2026-08-31: 历史交易日收盘估值回填。R-07 的做T 档与 LHB 补价 (BR-233)
/// 依赖 review_date 当日的 closing_valuation 视图; 历史日期估值缺失 (如
/// 08-28 从未 persist) 时先回填, 再做任务补推。先 EXISTS 轻量判定, 缺失才跑
/// BR-147 run_closing_valuation_once (日K回查 + stock_daily 精确回填 + 确定
/// 性 run_id 幂等; 历史日期已结算, 无需 eligible_after_close 门)。
async fn ensure_closing_valuation_for_backfill(
    date: chrono::NaiveDate,
) -> Result<BackfillValuationState, String> {
    use stock_analysis::database::closing_valuation::has_persisted_valuation_for_date;
    if has_persisted_valuation_for_date(date)? {
        return Ok(BackfillValuationState::AlreadyPresent);
    }
    let receipt = crate::closing_valuation_runtime::run_closing_valuation_once(date).await?;
    Ok(BackfillValuationState::Backfilled(receipt))
}

async fn run_review_backfill() -> Result<BackfillScanSummary, String> {
    if !durable_delivery_runtime::runtime_producer_ready() {
        return Err(
            "复盘补推需要 durable startup reconciliation 完成 (producer_ready 屏障)".to_owned(),
        );
    }
    let today = chrono::Local::now().date_naive();
    let dates = backfill_scan_dates(today);
    let scan_count = dates.len();
    let mut summary = BackfillScanSummary::default();
    for date in dates {
        // 2026-08-31: 收盘估值回填 (R-07 08-28 no_data 根因修复)。做T/LHB 补价
        // 依赖 review_date 当日 closes 视图; 历史日期估值缺失时先补, 再做任务
        // 补推。独立 try — 失败仅计 valuation_failed, 不阻塞本日期其他任务
        // (R-04/R-08/R-09 等不依赖估值) 与后续日期。幂等: EXISTS + run_id 哈希。
        match ensure_closing_valuation_for_backfill(date).await {
            Ok(BackfillValuationState::Backfilled(receipt)) => {
                summary.valuation_backfilled += 1;
                log::warn!(
                    "[复盘补推] {date} 收盘估值回填 run_id={} inserted={}",
                    receipt.run_id,
                    receipt.inserted
                );
            }
            Ok(BackfillValuationState::AlreadyPresent) => {
                summary.valuation_already_present += 1;
                log::info!("[复盘补推] {date} 收盘估值已存在, 跳过回填");
            }
            Err(error) => {
                summary.valuation_failed += 1;
                log::warn!(
                    "[复盘补推] {date} 收盘估值回填失败 (R-07 做T/LHB 补价可能仍缺, 保留欠账下次扫描再试): {error}"
                );
            }
        }
        for task in BACKFILL_REVIEW_TASKS {
            match backfill_one_review_task(date, task).await {
                Ok(BackfillTaskOutcome::Pushed) => summary.pushed += 1,
                Ok(BackfillTaskOutcome::AlreadyDelivered) => summary.already_delivered += 1,
                Ok(BackfillTaskOutcome::Skipped(reason)) => {
                    summary.skipped += 1;
                    log::warn!(
                        "[复盘补推] {task} {date} 跳过: {reason}",
                        task = task.label()
                    );
                }
                Ok(BackfillTaskOutcome::NoData) => summary.no_data += 1,
                Ok(BackfillTaskOutcome::FailedAttempt) => summary.failed += 1,
                Err(error) => {
                    summary.failed += 1;
                    log::warn!(
                        "[复盘补推] {task} {date} 失败 (保留欠账, 下次扫描再试): {error}",
                        task = task.label()
                    );
                }
            }
        }
    }
    log::info!(
        "[复盘补推] 扫描完成 dates={} pushed={} already_delivered={} skipped={} no_data={} failed={} valuation_backfilled={} valuation_already_present={} valuation_failed={}",
        scan_count,
        summary.pushed,
        summary.already_delivered,
        summary.skipped,
        summary.no_data,
        summary.failed,
        summary.valuation_backfilled,
        summary.valuation_already_present,
        summary.valuation_failed
    );
    Ok(summary)
}

enum BackfillTaskOutcome {
    Pushed,
    AlreadyDelivered,
    Skipped(String),
    /// 2026-08-31: 补跑完成但零投递 (no_data/全失败) — 不落 claim, 保留欠账
    /// 下次扫描再试; 与 Pushed 区分记账, 避免把无产出当成功。
    NoData,
    /// 2026-08-31: 补跑完成、零投递且 attempt 报错 (failed_tasks>0) — 与
    /// NoData 区分: 无货 (真无数据) vs 报错 (attempt 级失败, 如 consensus
    /// invalid_evidence 门)。两者都不落 claim 保留欠账, 但报错应计 failed。
    FailedAttempt,
}

/// 补跑投递分类纯函数 (2026-08-31): delivered>0 为 Pushed; 零投递时按
/// attempt 是否报错分 FailedAttempt (计 failed) 与 NoData (计 no_data) —
/// 汇总层「报错 vs 无货」有区分度, 新失败原因不会被淹没在 no_data 里。
fn classify_backfill_delivery(delivered: usize, failed: usize) -> BackfillTaskOutcome {
    if delivered > 0 {
        BackfillTaskOutcome::Pushed
    } else if failed > 0 {
        BackfillTaskOutcome::FailedAttempt
    } else {
        BackfillTaskOutcome::NoData
    }
}

async fn backfill_one_review_task(
    date: chrono::NaiveDate,
    task: review_batch::ReviewTask,
) -> Result<BackfillTaskOutcome, String> {
    use stock_analysis::durable_delivery::DecisionState;
    let push_kind = backfill_task_push_kind(task)?;
    let task_identity = review_batch::review_task_identity(date, task);
    let evidence =
        durable_delivery_runtime::resume_review_task_occurrence(date, push_kind, task_identity)
            .await?;
    let Some(evidence) = evidence else {
        // 无 claim: 从未尝试 → 补跑 (at_business_date 固定 review_date,
        // 跨天 eligibility_time=23:59:59 自动打开 R-04/R-07 21:00 门)。
        let context = review_batch::ReviewRunContext::at_business_date(
            date,
            chrono::Local::now().naive_local(),
        );
        let due = std::collections::BTreeSet::from([task]);
        let batch = crate::push_templates::dispatch_post_session_review(context, &due).await?;
        let delivered = batch.delivered_count();
        let failed = batch.failed_tasks().len();
        let outcome = classify_backfill_delivery(delivered, failed);
        log::warn!(
            "[复盘补推] {task} {date} 无 claim 补跑完成 delivered={delivered} failed={failed}",
            task = task.label()
        );
        if matches!(
            outcome,
            BackfillTaskOutcome::NoData | BackfillTaskOutcome::FailedAttempt
        ) {
            let cause = if matches!(outcome, BackfillTaskOutcome::FailedAttempt) {
                "attempt 失败"
            } else {
                "no_data"
            };
            log::warn!(
                "[复盘补推] {task} {date} 补跑无投递 ({cause}, 不落 claim, 保留欠账下次扫描再试)",
                task = task.label()
            );
        }
        return Ok(outcome);
    };
    match evidence.state {
        DecisionState::Delivered => Ok(BackfillTaskOutcome::AlreadyDelivered),
        DecisionState::RejectedDurable => {
            log::warn!(
                "[复盘补推] {task} {date} RejectedDurable 授权重试 decision={decision}",
                task = task.label(),
                decision = evidence.decision_identity
            );
            durable_delivery_runtime::authorize_rejected_review_retry(evidence.decision_identity)
                .await?;
            let resumed = durable_delivery_runtime::resume_review_task_occurrence(
                date,
                push_kind,
                review_batch::review_task_identity(date, task),
            )
            .await?;
            match resumed {
                Some(resumed_evidence) if resumed_evidence.state == DecisionState::Delivered => {
                    log::warn!(
                        "[复盘补推] {task} {date} RejectedDurable 重投已交付 decision={decision}",
                        task = task.label(),
                        decision = resumed_evidence.decision_identity
                    );
                    Ok(BackfillTaskOutcome::Pushed)
                }
                Some(resumed_evidence) => Ok(BackfillTaskOutcome::Skipped(format!(
                    "RejectedDurable 重投后仍为 {} (sink 再拒, 下轮再试)",
                    resumed_evidence.state
                ))),
                None => Ok(BackfillTaskOutcome::Skipped(
                    "RejectedDurable 重投后 claim 消失".to_owned(),
                )),
            }
        }
        other => Ok(BackfillTaskOutcome::Skipped(format!(
            "occurrence 状态 {other} 不欠账"
        ))),
    }
}

#[cfg(test)]
mod tests_review_backfill {
    use super::*;
    use chrono::Datelike;

    #[test]
    fn backfill_scan_excludes_today_and_walks_back_trading_days() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 22).unwrap(); // 周三
        let dates = backfill_scan_dates(today);
        assert_eq!(dates.len(), BACKFILL_SCAN_TRADING_DAYS);
        // 不含今天; 全部 < today; 升序 (从旧到新)
        assert!(!dates.contains(&today));
        for window in dates.windows(2) {
            assert!(window[0] < window[1]);
        }
        assert_eq!(*dates.last().unwrap(), today.pred_opt().unwrap()); // 07-21 周二
                                                                       // 全部是交易日
        for date in &dates {
            assert!(
                stock_analysis::calendar::verified_a_share_trading_day(*date)
                    .expect("calendar authority must be loaded in tests"),
                "{date} should be a trading day"
            );
        }
    }

    #[test]
    fn backfill_scan_skips_weekends() {
        // 周一 2026-07-20 回看 5 个交易日 → 不含 07-18(六)/07-19(日)
        let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 20).unwrap();
        let dates = backfill_scan_dates(today);
        assert_eq!(dates.len(), BACKFILL_SCAN_TRADING_DAYS);
        assert_eq!(
            dates[0],
            chrono::NaiveDate::from_ymd_opt(2026, 7, 13).unwrap()
        );
        assert_eq!(
            *dates.last().unwrap(),
            chrono::NaiveDate::from_ymd_opt(2026, 7, 17).unwrap()
        );
        for date in &dates {
            assert!(!matches!(
                date.weekday(),
                chrono::Weekday::Sat | chrono::Weekday::Sun
            ));
        }
    }

    #[test]
    fn backfill_task_set_covers_durable_review_kinds_only() {
        // A-01 (PaperReview, notify 层非 counted) 不纳入扫描
        assert_eq!(BACKFILL_REVIEW_TASKS.len(), 8);
        assert!(!BACKFILL_REVIEW_TASKS.contains(&review_batch::ReviewTask::A01));
        for task in BACKFILL_REVIEW_TASKS {
            assert!(backfill_task_push_kind(task).is_ok());
        }
    }

    #[test]
    fn classify_backfill_delivery_distinguishes_no_data_from_pushed() {
        // delivered>0 → Pushed (真实投递)
        assert!(matches!(
            classify_backfill_delivery(1, 0),
            BackfillTaskOutcome::Pushed
        ));
        assert!(matches!(
            classify_backfill_delivery(3, 2),
            BackfillTaskOutcome::Pushed
        ));
        // delivered=0 且 attempt 无报错 → NoData (无货, 保留欠账)
        assert!(matches!(
            classify_backfill_delivery(0, 0),
            BackfillTaskOutcome::NoData
        ));
        // delivered=0 且 attempt 报错 → FailedAttempt (计 failed, 保留欠账)
        assert!(matches!(
            classify_backfill_delivery(0, 5),
            BackfillTaskOutcome::FailedAttempt
        ));
    }

    #[test]
    fn backfill_summary_defaults_to_zero() {
        let summary = BackfillScanSummary::default();
        assert_eq!(
            (
                summary.pushed,
                summary.already_delivered,
                summary.skipped,
                summary.no_data,
                summary.failed,
                summary.valuation_backfilled,
                summary.valuation_already_present,
                summary.valuation_failed
            ),
            (0, 0, 0, 0, 0, 0, 0, 0)
        );
        // 模拟一次扫描累加: 2 pushed + 1 no_data + 1 valuation_backfilled
        let mut summary = BackfillScanSummary::default();
        for _ in 0..2 {
            summary.pushed += 1;
        }
        summary.no_data += 1;
        summary.valuation_backfilled += 1;
        assert_eq!(summary.pushed, 2);
        assert_eq!(summary.no_data, 1);
        assert_eq!(summary.valuation_backfilled, 1);
    }
}

async fn post_session_review_scheduler(selection_v2_enabled: bool) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut state: Option<review_batch::ReviewScheduleState> = None;
    // BR-236 Fix B (2026-08-12): (估值日, 快照 evidence_sha256) — 快照变化即重算
    let mut valuation_state: Option<(chrono::NaiveDate, String)> = None;
    let mut ai_analysis_date: Option<chrono::NaiveDate> = None;
    // 2026-08-31: 每日复盘窗口内补推一次历史欠账 (calendar 日去重)。
    let mut backfill_date: Option<chrono::NaiveDate> = None;
    // Observation collection has its own bounded cursor; a candidate's
    // unavailable data cannot abort holdings valuation or review dispatch.
    let mut outcome_refresh_day: Option<chrono::NaiveDate> = None;
    let mut outcome_refresh_cursor: Option<String> = None;
    let mut outcome_refresh_scanned = false;

    log::info!("[复盘调度][BR-139] started threshold=19:00 interval=60s");

    loop {
        interval.tick().await;
        let now = chrono::Local::now();
        if selection_v2_enabled {
            let outcome_gateway = stock_analysis::data_gateway::OutcomeDailyBarsGateway;
            match stock_analysis::selection::outcome_v2::OutcomeSettlementOwner::new()
                .settle_tick(now.fixed_offset(), 200, &outcome_gateway)
                .await
            {
                Ok(summary)
                    if summary.recovered_non_outcome > 0
                        || summary.recovered > 0
                        || summary.settled_due > 0
                        || summary.live_owned_skips > 0
                        || summary.superseded > 0 =>
                {
                    for observation in &summary.observations {
                        log::info!(
                            "[selection-v2][BR-178] settlement observation disposition={} logical_subject_key={} verified_due_snapshot_hash={} reason_code={}",
                            observation.disposition.as_str(),
                            observation.logical_subject_key,
                            observation.verified_due_snapshot_hash,
                            observation.reason_code
                        );
                    }
                    log::info!(
                        "[selection-v2][BR-176][BR-178] recovery/due tick recovered_non_outcome={} recovered_outcome={} settled_due={} live_owned={} superseded={}",
                        summary.recovered_non_outcome,
                        summary.recovered,
                        summary.settled_due,
                        summary.live_owned_skips,
                        summary.superseded
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    log::warn!(
                        "[selection-v2][BR-178] recovery/due tick failed closed; retry remains eligible: code={} detail={}",
                        error.code,
                        error.detail
                    );
                }
            }
        }

        if !post_session_review_window_open(
            now.naive_local(),
            stock_analysis::calendar::is_trading_day(now.date_naive()),
        ) {
            continue;
        }

        if outcome_refresh_day != Some(now.date_naive()) {
            outcome_refresh_day = Some(now.date_naive());
            outcome_refresh_cursor = None;
            outcome_refresh_scanned = false;
        }
        if !outcome_refresh_scanned {
            use stock_analysis::monitor::outcome_data::{
                refresh_outcome_data_page, OutcomeDataScope,
            };
            match prediction::completed_session_as_of_at(now.fixed_offset()) {
                Ok(through) => match refresh_outcome_data_page(
                    stock_analysis::database::DatabaseManager::get(),
                    through,
                    OutcomeDataScope::RecentSessions,
                    outcome_refresh_cursor.as_deref(),
                    10,
                )
                .await
                {
                    Ok(page) => {
                        // Exhaustion only ends this daily collection pass;
                        // deferred authority/errors remain explicitly unresolved.
                        outcome_refresh_scanned = page.requested_instruments == 0;
                        if let Some(code) = &page.next_code {
                            outcome_refresh_cursor = Some(code.clone());
                        }
                        if page.requested_instruments > 0 {
                            log::info!("[outcome-data] daily collection pass: {page:?}");
                        }
                    }
                    Err(error) => log::warn!(
                        "[outcome-data] collection failed; same cursor retry eligible: {error}"
                    ),
                },
                Err(error) => log::warn!("[outcome-data] completed session unavailable: {error}"),
            }
        }

        if closing_valuation_runtime::eligible_after_close(now.fixed_offset()) {
            // BR-236 Fix B: 估值基准随快照重算 — 快照 evidence_sha256 变化（新快照
            // 导入）→ 重跑当日估值。幂等 insert（内容哈希 run_id），快照变了 →
            // run_id 变 → 新行；latest view 按 price_date DESC, id DESC → 新行胜出
            // (database/closing_valuation.rs:104/145-153)。失败不更新 state → 下
            // tick 重试（现状语义）。竞态：本 tick 取的 sha 与 run 内部实际快照差
            // 一个 tick，幂等 + 下 tick 自愈。
            let snapshot_sha =
                match stock_analysis::database::user_position_snapshot::latest_user_position_snapshot()
                {
                    Ok(Some(s)) => s.evidence_sha256,
                    Ok(None) => {
                        log::debug!("[BR-147] no user position snapshot — valuation uses derived positions");
                        String::new()
                    }
                    Err(error) => {
                        log::warn!("[BR-147] snapshot lookup failed ({error}); retrying next tick");
                        String::new()
                    }
                };
            let due_for_date = valuation_state.as_ref().map(|(d, _)| *d) != Some(now.date_naive())
                || valuation_state
                    .as_ref()
                    .map(|(_, sha)| sha != &snapshot_sha)
                    .unwrap_or(false);
            if due_for_date {
                match closing_valuation_runtime::run_closing_valuation_once(now.date_naive()).await
                {
                    Ok(receipt) => {
                        log::info!(
                            "[BR-147] closing valuation persisted: run_id={} inserted={} snapshot_sha={}",
                            receipt.run_id,
                            receipt.inserted,
                            snapshot_sha
                        );
                        valuation_state = Some((now.date_naive(), snapshot_sha));
                        refresh_closing_valuation_note();
                    }
                    Err(error) => log::error!("[BR-147] closing valuation failed: {error}"),
                }
            }
        }

        // BR-192: the legacy multi-round AI result has no immutable model-run,
        // provider-batch, or canonical decision identity. Mark the daily
        // occurrence handled without entering model/quote acquisition or a
        // counted ReviewSignal sink.
        if valuation_state.as_ref().map(|(d, _)| *d) == Some(now.date_naive())
            && ai_analysis_date != Some(now.date_naive())
        {
            ai_analysis_date = Some(now.date_naive());
            log::warn!(
                "[复盘调度][AI][BR-192] capability_unavailable=review_signal_counted_binding_unavailable; \
                 skipped before model and quote acquisition date={}",
                now.date_naive()
            );
        }

        if state.as_ref().map(review_batch::ReviewScheduleState::date) != Some(now.date_naive()) {
            state = Some(review_batch::ReviewScheduleState::for_date(
                now.date_naive(),
            ));
        }
        // 2026-08-31: 复盘欠账补推 (每日一次)。detached — 不阻塞当日复盘;
        // 幂等性由 durable claim 保证 (补推完成落 Delivered, 下轮跳过)。
        if backfill_date != Some(now.date_naive()) {
            backfill_date = Some(now.date_naive());
            let backfill = tokio::spawn(run_review_backfill());
            // 仅记录 JoinHandle 丢弃 (失败已在函数内逐任务 log, 不重复处理)
            drop(backfill);
        }
        let schedule = state
            .as_mut()
            .expect("review state initialized for current date");
        if let Err(error) = apply_durable_review_hydrations(schedule) {
            log::error!(
                "[复盘调度][BR-140][BR-192] durable task hydration failed; no review task admitted: {error}"
            );
            continue;
        }
        let due = state
            .as_ref()
            .expect("review state initialized for current date")
            .due_tasks(now.naive_local());
        if due.is_empty() {
            continue;
        }

        match attempt_post_session_review(&due).await {
            Ok(batch) => {
                let delivered = batch.delivered_count();
                let schedule = state
                    .as_mut()
                    .expect("review state initialized for current date");
                let mut next_schedule = schedule.clone();
                let durable_tasks = match apply_durable_review_hydrations(&mut next_schedule) {
                    Ok(tasks) => tasks,
                    Err(error) => {
                        log::error!(
                            "[复盘调度][BR-140][BR-192] durable task hydration failed; schedule state not committed: {error}"
                        );
                        continue;
                    }
                };
                let legacy_batch = batch.without_tasks(&durable_tasks);
                let transitions = next_schedule.apply(&legacy_batch, now.naive_local());
                if !transitions.is_empty() {
                    if let Err(error) = review_batch::append_task_transition_audit(
                        transitions,
                        now.date_naive(),
                    ) {
                        log::error!(
                            "[复盘调度][BR-110][BR-140] outcome audit failed; schedule state not committed: {error}"
                        );
                        continue;
                    }
                }
                *schedule = next_schedule;
                log::info!(
                    "[复盘调度][BR-139][BR-140] attempt complete date={} delivered={} unfinished={}",
                    now.date_naive(),
                    delivered,
                    schedule.has_unfinished_tasks()
                );
            }
            Err(error) => log::error!(
                "[复盘调度][BR-139][BR-140] attempt failed before task outcomes; retry remains eligible: {}",
                error
            ),
        }
    }
}

fn spawn_post_session_review_scheduler(selection_v2_enabled: bool) -> tokio::task::JoinHandle<()> {
    tokio::spawn(post_session_review_scheduler(selection_v2_enabled))
}

/// v70: isolated non-counted smoke plus explicit counted capability boundaries.

///   步骤: 1) seed isolated chain/trade facts

///         2) run TEST_CODE-only review smoke

///         3) exercise non-counted intraday/news renderers

///         4) 不依赖时间窗口，只使用 TEST_CODE 隔离测试夹具

///   用途: 验证隔离、审计与非计数推送，不伪造 counted delivery evidence.

#[derive(Clone, Debug, PartialEq, Eq)]
struct TemplateTestSummary {
    manifest_version: &'static str,
    manifest_sha256: String,
    news_capability_generation: u64,
    news_capability_sha256: String,
    family_active_total: usize,
    family_disabled_total: usize,
    family_retired_total: usize,
    family_total: usize,
    push_kind_active_total: usize,
    push_kind_disabled_total: usize,
    push_kind_retired_total: usize,
    push_kind_total: usize,
    rendered_family_total: usize,
    governance_smoke_attempted: usize,
    governance_smoke_passed: usize,
    live_acceptance_opted_in: bool,
    target_authority_status: &'static str,
    target_identity_sha256: Option<String>,
    target_allowlist_sha256: Option<String>,
    external_process_attempted: usize,
    batches_attempted: usize,
    batches_pushed: usize,
    families_pushed: usize,
    receipt_audit_appended: usize,
    explicit_dry_run_family_total: usize,
    failed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TemplateTestBatch {
    template_ids: Vec<&'static str>,
    text: String,
}

fn build_template_test_batches(
    catalog: &[push_templates::TestTemplatePreview],
    max_chars: usize,
) -> Result<Vec<TemplateTestBatch>, String> {
    const HEADER_RESERVE_CHARS: usize = 96;
    const SEPARATOR: &str = "\n\n────\n\n";

    if catalog.is_empty() {
        return Err("BR-196 template batch input is empty".to_string());
    }
    if max_chars <= HEADER_RESERVE_CHARS {
        return Err(format!(
            "BR-196 template batch max_chars too small: {max_chars}"
        ));
    }

    let payload_limit = max_chars - HEADER_RESERVE_CHARS;
    let mut pending_ids = Vec::new();
    let mut pending_cards = Vec::new();
    let mut pending_chars = 0usize;
    let mut raw_batches: Vec<(Vec<&'static str>, String)> = Vec::new();

    for preview in catalog {
        let card = format!("【{}】\n{}", preview.template_id, preview.text.trim());
        let card_chars = card.chars().count();
        if card_chars > payload_limit {
            return Err(format!(
                "BR-196 template {} exceeds batch payload limit: chars={} limit={}",
                preview.template_id, card_chars, payload_limit
            ));
        }
        let separator_chars = if pending_cards.is_empty() {
            0
        } else {
            SEPARATOR.chars().count()
        };
        if !pending_cards.is_empty() && pending_chars + separator_chars + card_chars > payload_limit
        {
            raw_batches.push((pending_ids, pending_cards.join(SEPARATOR)));
            pending_ids = Vec::new();
            pending_cards = Vec::new();
            pending_chars = 0;
        }
        if !pending_cards.is_empty() {
            pending_chars += SEPARATOR.chars().count();
        }
        pending_chars += card_chars;
        pending_ids.push(preview.template_id);
        pending_cards.push(card);
    }
    if !pending_cards.is_empty() {
        raw_batches.push((pending_ids, pending_cards.join(SEPARATOR)));
    }

    let batch_total = raw_batches.len();
    let mut batches = Vec::with_capacity(batch_total);
    for (index, (template_ids, body)) in raw_batches.into_iter().enumerate() {
        let text = format!(
            "[TEST_CODE 模板验收]\n批次 {}/{} | 模板数 {}\n\n{}",
            index + 1,
            batch_total,
            template_ids.len(),
            body
        );
        let actual_chars = text.chars().count();
        if actual_chars > max_chars {
            return Err(format!(
                "BR-196 rendered batch {} exceeds transport limit: chars={} limit={}",
                index + 1,
                actual_chars,
                max_chars
            ));
        }
        batches.push(TemplateTestBatch { template_ids, text });
    }
    Ok(batches)
}

impl TemplateTestSummary {
    fn validate(self) -> Result<(), String> {
        // BR-236 同步: R-13 补录 manifest family (br196_test_delivery) 后
        // active 54→55 (未激活 news) / 56→57 (激活), total 70→71;
        // WatchlistTracking PushKind 入 ALL_PUSH_KINDS 后 kind total 60→61。
        // BR-135 (2026-08-22) 退休外部 reminder 家族: 未激活
        // (56,13,3,72)/(52,11,0,63), 激活 news 后 (58,11,3,72)/(54,9,0,63)
        // (2026-08-22 实测运行时 manifest 与 br196 单元 default 快照一致)。
        // 2026-09-20: SnapshotStale (MU-snapshot-stale) 全 7 触点 →
        // 未激活 (57,13,3,73)/(53,11,0,64), 激活 news (59,11,3,73)/
        // (55,9,0,64)。
        // 2026-09-22: NewsAI 分析卡 (U-04-news-ai-analysis) 全 7 触点 →
        // 未激活 (59,13,3,75)/(55,11,0,66), 激活 news (61,11,3,75)/
        // (57,9,0,66)。
        let activated_news = self.family_disabled_total == 11;
        let expected_family = if activated_news {
            (61, 11, 3, 75)
        } else {
            (59, 13, 3, 75)
        };
        let expected_kind = if activated_news {
            (57, 9, 0, 66)
        } else {
            (55, 11, 0, 66)
        };
        let lifecycle_complete = self.manifest_version == br196_test_delivery::MANIFEST_VERSION
            && self.manifest_sha256.len() == 64
            && self.news_capability_generation > 0
            && self.news_capability_sha256.len() == 64
            && (
                self.family_active_total,
                self.family_disabled_total,
                self.family_retired_total,
                self.family_total,
            ) == expected_family
            && (
                self.push_kind_active_total,
                self.push_kind_disabled_total,
                self.push_kind_retired_total,
                self.push_kind_total,
            ) == expected_kind;
        let governance_smoke_count = br196_test_delivery::governance_smoke_identity_count();
        let render_and_smoke_complete = self.rendered_family_total == self.family_active_total
            && self.governance_smoke_attempted == governance_smoke_count
            && self.governance_smoke_passed == governance_smoke_count;
        let explicit_dry_run = self.explicit_dry_run_family_total > 0;
        let disposition_complete = if explicit_dry_run {
            !self.live_acceptance_opted_in
                && self.target_authority_status == "not_constructed_explicit_dry_run"
                && self.target_identity_sha256.is_none()
                && self.target_allowlist_sha256.is_none()
                && self.external_process_attempted == 0
                && self.batches_attempted == 0
                && self.batches_pushed == 0
                && self.families_pushed == 0
                && self.receipt_audit_appended == 0
                && self.explicit_dry_run_family_total == self.family_active_total
                && self.failed == 0
        } else {
            self.live_acceptance_opted_in
                && self.target_authority_status == "authorized_non_production"
                && self
                    .target_identity_sha256
                    .as_ref()
                    .is_some_and(|hash| hash.len() == 64)
                && self
                    .target_allowlist_sha256
                    .as_ref()
                    .is_some_and(|hash| hash.len() == 64)
                && self.external_process_attempted == self.batches_attempted
                && self.batches_attempted > 0
                && self.batches_pushed == self.batches_attempted
                && self.families_pushed == self.family_active_total
                && self.receipt_audit_appended == self.batches_pushed
                && self.failed == 0
        };
        if lifecycle_complete && render_and_smoke_complete && disposition_complete {
            return Ok(());
        }
        Err(format!(
            "BR-196 template acceptance incomplete: family=A{}/D{}/R{}/T{} kind=A{}/D{}/R{}/T{} \
             rendered={} smoke={}/{} opted_in={} target_status={} external_process_attempted={} \
             batches_attempted={} batches_pushed={} families_pushed={} receipt_audit_appended={} \
             explicit_dry_run_family_total={} failed={}",
            self.family_active_total,
            self.family_disabled_total,
            self.family_retired_total,
            self.family_total,
            self.push_kind_active_total,
            self.push_kind_disabled_total,
            self.push_kind_retired_total,
            self.push_kind_total,
            self.rendered_family_total,
            self.governance_smoke_passed,
            self.governance_smoke_attempted,
            self.live_acceptance_opted_in,
            self.target_authority_status,
            self.external_process_attempted,
            self.batches_attempted,
            self.batches_pushed,
            self.families_pushed,
            self.receipt_audit_appended,
            self.explicit_dry_run_family_total,
            self.failed
        ))
    }
}

async fn e2e_all_templates_run(
    explicit_dry_run: bool,
    news_capability: &br196_test_delivery::NewsFlashProcessCapabilitySnapshot,
) -> Result<(), String> {
    let now = chrono::Local::now();
    let review_date = stock_analysis::calendar::latest_completed_trading_day_at(now.naive_local());
    let today_str = review_date.format("%Y-%m-%d").to_string();
    let hhmm = now.format("%H:%M").to_string();

    if stock_analysis::risk::env_guard::current_env()
        != stock_analysis::risk::env_guard::TradingEnv::Test
    {
        return Err("BR-196 template acceptance requires Test environment".to_string());
    }
    log::info!("[BR-196] V2 acceptance start — isolated TEST_CODE invocation");

    let manifest = br196_test_delivery::build_validated_manifest(news_capability)?;

    const TEST_TEMPLATE_BATCH_MAX_CHARS: usize = 3_500;
    let catalog = br196_test_delivery::build_active_catalog(&today_str, &hhmm, &manifest)?;
    let batches = build_template_test_batches(&catalog, TEST_TEMPLATE_BATCH_MAX_CHARS)?;

    let banner_e2e = push_templates::BannerCtx {
        account_mode: push_templates::AccountMode::Normal,
        total_pos: Some(0),
        today_pnl: Some(0.0),
        account_metrics_complete: true,
        account_fact: None,
        data_mode: push_templates::DataMode::Full,
        data_missing_note: None,
    };
    store_banner(banner_e2e.clone(), health_cmd::EvaluationUpdate::Synthetic)
        .map_err(|error| format!("BR-196 TEST_CODE governance banner commit failed: {error}"))?;
    let smoke_context = br196_test_delivery::GovernanceSmokeContext::for_review_date(review_date)?;
    let mut smoke = push_e2e_14x_templates(&today_str, &hhmm, &smoke_context).await?;
    smoke.extend(push_e2e_news_modules(&hhmm, &banner_e2e, &smoke_context).await?);
    br196_test_delivery::validate_governance_smoke(&smoke)?;

    let live_acceptance_opted_in = br196_transport::live_acceptance_opted_in();
    if explicit_dry_run {
        log::info!(
            "[BR-196] explicit dry-run path: bypass live acceptance gate (authorized={live_acceptance_opted_in})"
        );
    } else if !live_acceptance_opted_in {
        return Err(
            "BR-196 live_acceptance_not_opted_in: target_resolution=0 external_process_attempted=0 receipt_audit_appended=0; \
             use `monitor --test --push-dry-run` for the isolated audit path, \
             or set BR196_LIVE_FEISHU_ACCEPTANCE=1 to opt into real live acceptance delivery"
                .to_string(),
        );
    }

    let live_report = if explicit_dry_run {
        // Dedicated dry-run: batches are fully rendered and bounded above;
        // no generic sink, push-log, target resolver, process or receipt audit
        // is constructed in this branch.
        log::info!(
            "[BR-196] explicit dry-run families={} batches={} external_process_attempted=0 receipt_audit_appended=0",
            catalog.len(),
            batches.len()
        );
        None
    } else {
        let test_code = match durable_delivery_runtime::current_runtime_namespace()? {
            durable_delivery_runtime::RuntimeNamespace::Test { test_code } => test_code,
            durable_delivery_runtime::RuntimeNamespace::Production => {
                return Err("BR-196 rejected production runtime namespace".to_string());
            }
        };
        let transport_batches = batches
            .iter()
            .enumerate()
            .map(|(index, batch)| br196_transport::BR196TransportBatch {
                ordinal: index + 1,
                template_ids: batch.template_ids.as_slice(),
                text: &batch.text,
            })
            .collect::<Vec<_>>();
        Some(br196_transport::deliver_live_batches(
            &test_code,
            &transport_batches,
            news_capability,
        )?)
    };

    let summary = TemplateTestSummary {
        manifest_version: br196_test_delivery::MANIFEST_VERSION,
        manifest_sha256: manifest.manifest_sha256.clone(),
        news_capability_generation: manifest.news_capability_generation,
        news_capability_sha256: manifest.news_capability_sha256.clone(),
        family_active_total: manifest.family_counts.active,
        family_disabled_total: manifest.family_counts.disabled,
        family_retired_total: manifest.family_counts.retired,
        family_total: manifest.family_counts.total,
        push_kind_active_total: manifest.push_kind_counts.active,
        push_kind_disabled_total: manifest.push_kind_counts.disabled,
        push_kind_retired_total: manifest.push_kind_counts.retired,
        push_kind_total: manifest.push_kind_counts.total,
        rendered_family_total: catalog.len(),
        governance_smoke_attempted: smoke.len(),
        governance_smoke_passed: smoke
            .iter()
            .filter(|item| item.outcome == notify::PushOutcome::Pushed)
            .count(),
        live_acceptance_opted_in: live_report.is_some(),
        target_authority_status: if live_report.is_some() {
            "authorized_non_production"
        } else {
            "not_constructed_explicit_dry_run"
        },
        target_identity_sha256: live_report
            .as_ref()
            .map(|report| report.target_identity_sha256.clone()),
        target_allowlist_sha256: live_report
            .as_ref()
            .map(|report| report.target_allowlist_sha256.clone()),
        external_process_attempted: live_report
            .as_ref()
            .map_or(0, |report| report.external_process_attempted),
        batches_attempted: live_report
            .as_ref()
            .map_or(0, |report| report.batches_attempted),
        batches_pushed: live_report
            .as_ref()
            .map_or(0, |report| report.batches_pushed),
        families_pushed: live_report
            .as_ref()
            .map_or(0, |report| report.families_pushed),
        receipt_audit_appended: live_report
            .as_ref()
            .map_or(0, |report| report.receipt_audit_appended),
        explicit_dry_run_family_total: if explicit_dry_run { catalog.len() } else { 0 },
        failed: 0,
    };
    log::info!(
        "[BR-196] template_test_summary manifest_version={} manifest_sha256={} \
         news_capability_generation={} news_capability_sha256={} \
         family=A{}/D{}/R{}/T{} kind=A{}/D{}/R{}/T{} rendered={} smoke={}/{} \
         live_opt_in={} target_status={} target_identity_sha256={} target_allowlist_sha256={} \
         external_process_attempted={} batches_attempted={} batches_pushed={} families_pushed={} \
         receipt_audit_appended={} explicit_dry_run_family_total={} failed={}",
        summary.manifest_version,
        summary.manifest_sha256,
        summary.news_capability_generation,
        summary.news_capability_sha256,
        summary.family_active_total,
        summary.family_disabled_total,
        summary.family_retired_total,
        summary.family_total,
        summary.push_kind_active_total,
        summary.push_kind_disabled_total,
        summary.push_kind_retired_total,
        summary.push_kind_total,
        summary.rendered_family_total,
        summary.governance_smoke_passed,
        summary.governance_smoke_attempted,
        summary.live_acceptance_opted_in,
        summary.target_authority_status,
        summary.target_identity_sha256.as_deref().unwrap_or("none"),
        summary.target_allowlist_sha256.as_deref().unwrap_or("none"),
        summary.external_process_attempted,
        summary.batches_attempted,
        summary.batches_pushed,
        summary.families_pushed,
        summary.receipt_audit_appended,
        summary.explicit_dry_run_family_total,
        summary.failed
    );
    summary.validate()?;
    log::info!(
        "[v70] E2E 完成 — catalog_total={} mode={} audit_namespace=data/test/TEST_CODE*",
        catalog.len(),
        if explicit_dry_run {
            "complete-dry-run"
        } else {
            "validated-feishu-receipts"
        }
    );
    Ok(())
}

#[cfg(test)]
mod tests_br196_monitor_test_acceptance {
    use super::*;

    fn complete_dry_summary() -> TemplateTestSummary {
        TemplateTestSummary {
            manifest_version: br196_test_delivery::MANIFEST_VERSION,
            manifest_sha256: "a".repeat(64),
            news_capability_generation: 1,
            news_capability_sha256: "b".repeat(64),
            // BR-135 (2026-08-22) 退休外部 reminder 家族，PushKind 闭集不变。
            // 2026-09-20: SnapshotStale (MU-snapshot-stale) 全 7 触点 +1。
            // 2026-09-22: NewsAI 分析卡 (U-04-news-ai-analysis) 全 7 触点 +1。
            family_active_total: 59,
            family_disabled_total: 13,
            family_retired_total: 3,
            family_total: 75,
            push_kind_active_total: 55,
            push_kind_disabled_total: 11,
            push_kind_retired_total: 0,
            push_kind_total: 66,
            rendered_family_total: 59,
            governance_smoke_attempted: br196_test_delivery::governance_smoke_identity_count(),
            governance_smoke_passed: br196_test_delivery::governance_smoke_identity_count(),
            live_acceptance_opted_in: false,
            target_authority_status: "not_constructed_explicit_dry_run",
            target_identity_sha256: None,
            target_allowlist_sha256: None,
            external_process_attempted: 0,
            batches_attempted: 0,
            batches_pushed: 0,
            families_pushed: 0,
            receipt_audit_appended: 0,
            explicit_dry_run_family_total: 59,
            failed: 0,
        }
    }

    #[test]
    fn br196_default_test_requires_complete_real_delivery() {
        let summary = TemplateTestSummary {
            live_acceptance_opted_in: true,
            target_authority_status: "authorized_non_production",
            target_identity_sha256: Some("c".repeat(64)),
            target_allowlist_sha256: Some("d".repeat(64)),
            external_process_attempted: 4,
            batches_attempted: 4,
            batches_pushed: 3,
            families_pushed: 30,
            receipt_audit_appended: 3,
            explicit_dry_run_family_total: 0,
            failed: 1,
            ..complete_dry_summary()
        };

        let error = summary
            .validate()
            .expect_err("partial Feishu delivery must fail --test");
        assert!(error.contains("batches_attempted=4 batches_pushed=3"));
        assert!(error.contains("families_pushed=30"));
    }

    #[test]
    fn br196_explicit_dry_run_requires_the_same_complete_catalog() {
        let complete = complete_dry_summary();
        assert_eq!(complete.clone().validate(), Ok(()));

        let incomplete = TemplateTestSummary {
            rendered_family_total: 35,
            ..complete
        };
        assert!(incomplete.validate().is_err());
    }

    #[test]
    fn br196_renderer_catalog_is_closed_unique_and_nonempty() {
        let catalog = push_templates::build_test_template_catalog("2026-07-31", "10:30")
            .expect("complete TEST_CODE renderer catalog");
        assert_eq!(catalog.len(), 59);
        let ids = catalog
            .iter()
            .map(|preview| preview.template_id)
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(ids.len(), catalog.len());
        assert!(catalog
            .iter()
            .all(|preview| !preview.text.trim().is_empty()));
    }

    #[test]
    fn br196_catalog_contains_private_inline_and_normalized_shapes_not_retired_shapes() {
        let catalog = push_templates::build_test_template_catalog("2026-07-31", "10:30")
            .expect("complete TEST_CODE renderer catalog");
        let ids = catalog
            .iter()
            .map(|preview| preview.template_id)
            .collect::<std::collections::HashSet<_>>();
        for mandatory in [
            "R-08-public-event-calendar",
            "L-01-limit-boards-first",
            "L-02-limit-boards-second",
            "L-03-limit-boards-third-plus",
            "S-01-announcement",
            "S-02-policy-hit",
            "S-03-earnings-beat",
            "S-04-earnings-miss",
            "S-05-analyst-upgrade",
            "S-06-market-action-alert",
            // 2026-09-22: NewsAI 分析卡接入 counted 准入层 — 全 7 触点新增
            // 家族必须在验收目录里可渲染 (否则 BR-196 Active 家族缺 preview
            // 会让 --test 启动即拒)。
            "U-04-news-ai-analysis",
        ] {
            assert!(ids.contains(mandatory), "missing {mandatory}");
        }
        assert!(!ids.contains("R-04-review-lhb-legacy"));
        assert!(!ids.contains("R-08-event-calendar"));
    }

    #[test]
    fn br196_batches_partition_the_closed_catalog_once_in_stable_order() {
        let catalog = push_templates::build_test_template_catalog("2026-07-31", "10:30")
            .expect("complete TEST_CODE renderer catalog");
        let batches = build_template_test_batches(&catalog, 3_500)
            .expect("bounded complete template batches");
        assert!(batches.len() > 1);
        let flattened = batches
            .iter()
            .flat_map(|batch| batch.template_ids.iter().copied())
            .collect::<Vec<_>>();
        let expected = catalog
            .iter()
            .map(|preview| preview.template_id)
            .collect::<Vec<_>>();
        assert_eq!(flattened, expected);
        assert!(batches.iter().all(|batch| {
            batch.text.contains("[TEST_CODE 模板验收]") && batch.text.chars().count() <= 3_500
        }));
    }

    #[test]
    fn br196_batching_rejects_empty_and_oversized_catalogs() {
        assert!(build_template_test_batches(&[], 3_500).is_err());
        let oversized = vec![push_templates::TestTemplatePreview {
            template_id: "TEST_CODE-oversized",
            text: "测".repeat(3_500),
        }];
        let error = build_template_test_batches(&oversized, 3_500)
            .expect_err("single oversized card must fail closed");
        assert!(error.contains("exceeds batch payload limit"));
    }
}

/// v70: 推新闻模块 (D-01 / I-02) — isolated test fixture

///   news_monitor_loop 真实路径需公告源；这里直接走 TEST_CODE dispatcher fixture

///   公告测试数据: 3 主题 + 2 票 (覆盖 D-01 + I-02)

async fn push_e2e_news_modules(
    hhmm: &str,
    banner: &push_templates::BannerCtx,
    smoke_context: &br196_test_delivery::GovernanceSmokeContext,
) -> Result<Vec<br196_test_delivery::GovernanceSmokeDisposition>, String> {
    use push_templates as pt;

    // D-01 新闻驱动个股 (isolated test fixture)

    let d01 = pt::render_news_to_idea(
        banner,
        pt::NewsToIdeaParams {
            hhmm,

            headline: "TEST_CODE_NEWS_1 净利润 +45% 超预期",

            theme: Some("AI 算力"),

            stage: pt::NewsStage::Starting,

            name: "深南电路",

            code: "TEST_CODE_NEWS_1",

            reasons: vec!["PCB 涨价 12%", "算力国产替代加速"],

            action: Some(pt::NewsAction::BuyDip),
        },
    );

    log::info!("[v70] D-01 推 ({} 字)", d01.chars().count());

    // 2026-09-20: D-01 升级 counted durable delivery (MU-d01)。TEST_CODE
    // fixture 不能替代不可变 binding 或权威 typed receipt (P-01/R-03/I-02
    // 同规则), 保留渲染 smoke, 治理路径跳过出声。
    log::warn!(
        "[v70][BR-196][BR-192] capability_unavailable=news_to_idea_counted_binding_unavailable; \
         skipped before governance smoke dispatch"
    );
    push_templates::log_dispatcher_attempt(
        "D-01",
        false,
        0,
        "news_to_idea_counted_binding_unavailable",
    );

    // I-02 新闻催化映射 (isolated fixture)

    let i02 = pt::render_news_catalyst(
        banner,
        pt::NewsCatalystParams {
            hhmm,

            headline: "DeepSeek V4 发布, AI 算力国产替代加速",

            theme: Some("AI 算力"),

            stocks: vec![
                (
                    "深南电路",
                    "TEST_CODE_NEWS_1",
                    Some(10.0),
                    "PCB 龙头, Q1 业绩超预期",
                ),
                (
                    "沪电股份",
                    "TEST_CODE_NEWS_2",
                    Some(9.5),
                    "800G 交换机 PCB 受益",
                ),
            ],
        },
    );

    log::info!("[v70] I-02 推 ({} 字)", i02.chars().count());

    // 2026-09-20: I-02 升级 counted durable delivery (MU-news-catalyst)。TEST_CODE
    // fixture 不能替代不可变 binding 或权威 typed receipt (P-01/R-03 同规则),
    // 保留渲染 smoke, 治理路径跳过出声。
    log::warn!(
        "[v70][BR-196][BR-192] capability_unavailable=news_catalyst_counted_binding_unavailable; \
         skipped before governance smoke dispatch"
    );
    push_templates::log_dispatcher_attempt(
        "I-02",
        false,
        0,
        "news_catalyst_counted_binding_unavailable",
    );

    // 2026-09-20: D-01 移出 governance smoke (2 → 1, T-11 独存于
    // push_e2e_auction 块) — 本块不再产出 disposition。
    Ok(vec![])
}

/// v70: 推所有盘中 14.x 模板 (isolated test fixtures)

async fn push_e2e_14x_templates(
    date: &str,
    hhmm: &str,
    smoke_context: &br196_test_delivery::GovernanceSmokeContext,
) -> Result<Vec<br196_test_delivery::GovernanceSmokeDisposition>, String> {
    use push_templates as pt;

    // P-01 盘前新闻热点 (isolated test fixtures)

    let p01 = pt::render_preopen_news_hot(pt::PreopenNewsHotParams {
        hhmm,

        theme_1: Some("PCB 涨价"),

        theme_2: Some("算力国产替代"),

        theme_3: Some("固态电池量产"),

        news_pairs: vec![
            ("TEST_CODE_P01_1 净利润 +45%", "AI 算力"),
            ("TEST_CODE_P01_2 订单回暖", "锂电池"),
        ],

        watch_stocks: vec![
            (
                "深南电路".to_string(),
                "TEST_CODE_P01_1".to_string(),
                "PCB 量价齐升".to_string(),
            ),
            (
                "天孚通信".to_string(),
                "TEST_CODE_P01_2".to_string(),
                "光模块订单回暖".to_string(),
            ),
        ],
    });

    log::info!("[v70] P-01 渲染 smoke ({} 字)", p01.chars().count());

    // BR-241: P-01 is counted durable delivery. A TEST_CODE fixture cannot
    // replace its immutable binding or authoritative typed receipt.
    log::warn!(
        "[v70][BR-196][BR-241] capability_unavailable=preopen_news_hot_counted_binding_unavailable; \
         skipped before governance smoke dispatch"
    );
    push_templates::log_dispatcher_attempt(
        "P-01",
        false,
        0,
        "preopen_news_hot_counted_binding_unavailable",
    );

    // P-02 竞价热点量能 (isolated fixture)

    let p02 = format!(

        "🌅 竞价热点量能（{}）\n深南电路(TEST_CODE_P02_1) 高开+1.2% | 量比3.5 | 竞价额1.2亿\n结论: 强承接\n辅助建议, 非下单指令",

        hhmm

    );

    log::info!("[v70] P-02 推 ({} 字)", p02.chars().count());

    // 2026-09-20: T-11 升级 counted durable delivery (MU-auction-volume)。
    // TEST_CODE fixture 不能替代不可变 binding (P-01/R-03/I-02/D-01 同规
    // 则), 保留渲染 smoke, 治理路径跳过出声 — smoke 清单至此清零。
    log::warn!(
        "[v70][BR-196][BR-192] capability_unavailable=auction_volume_counted_binding_unavailable; \
         skipped before governance smoke dispatch"
    );
    push_templates::log_dispatcher_attempt(
        "P-02",
        false,
        0,
        "auction_volume_counted_binding_unavailable",
    );

    // R-03 涨停产业链 (chain_daily 5 概念, TEST_CODE 数据)

    let r03 = pt::render_industry_chain(
        date,
        &[
            pt::ChainLine {
                chain: "PCB",
                limit_up_n: 3,
                first_n: 1,
                consec_n: 3,

                heat_stage: "高潮",
                leader_name: "深南电路",
                leader_code: "TEST_CODE_R03_1",
                leader_boards: 3,

                followers: "沪电股份, 兴森科技",
                watch_point: Some("放量后回踩关注"),
            },
            pt::ChainLine {
                chain: "算力",
                limit_up_n: 2,
                first_n: 1,
                consec_n: 2,

                heat_stage: "主升",
                leader_name: "科大讯飞",
                leader_code: "TEST_CODE_R03_2",
                leader_boards: 2,

                followers: "全志科技",
                watch_point: Some("板块趋势延续"),
            },
        ],
        None,
        None,
    );

    log::info!("[v70] R-03 渲染 smoke ({} 字)", r03.chars().count());

    // BR-192 (2026-08-12): R-03 升级 counted — TEST_CODE fixture 不能替代不可变
    // binding (与 R-04/R-05 同规则), 保留渲染 smoke, 治理路径跳过出声。
    log::warn!(
        "[v70][BR-051][BR-192] capability_unavailable=review_industry_chain_counted_binding_unavailable; \
         skipped before TEST_CODE fixture assembly"
    );
    push_templates::log_dispatcher_attempt(
        "R-03",
        false,
        0,
        "review_industry_chain_counted_binding_unavailable",
    );
    log::warn!(
        "[v70][BR-051][BR-192] capability_unavailable=review_lhb_counted_binding_unavailable; \
         skipped before TEST_CODE fixture assembly"
    );
    push_templates::log_dispatcher_attempt(
        "R-04",
        false,
        0,
        "review_lhb_counted_binding_unavailable",
    );
    log::warn!(
        "[v70][BR-051][BR-192] capability_unavailable=review_signal_counted_binding_unavailable; \
         skipped before TEST_CODE fixture assembly"
    );
    push_templates::log_dispatcher_attempt(
        "R-05",
        false,
        0,
        "review_signal_counted_binding_unavailable",
    );

    // A-10 题材催化复盘 (TEST_CODE chain_daily)

    let a10 = pt::render_catalyst_review(pt::CatalystReviewParams {
        date,
        theme: "PCB",

        score: Some(8.5),
        score_basis: None,
        persistent: pt::PersistentLevel::High,

        member_count: 3,
        continuous_count: 3,

        leading_names: vec!["深南电路", "沪电股份"],
        leading_codes: vec!["002916", "002463"],

        other_names: vec!["兴森科技"],
        other_codes: vec!["002436"],
        watch_point: Some("放量后回踩关注"),
    });

    log::info!("[v70] A-10 渲染 smoke ({} 字)", a10.chars().count());

    // BR-192 (2026-08-12): A-10 升级 counted — TEST_CODE fixture 不能替代不可变
    // binding (与 R-04/R-05 同规则), 保留渲染 smoke, 治理路径跳过出声。
    log::warn!(
        "[v70][BR-051][BR-192] capability_unavailable=review_catalyst_counted_binding_unavailable; \
         skipped before TEST_CODE fixture assembly"
    );
    push_templates::log_dispatcher_attempt(
        "A-10",
        false,
        0,
        "review_catalyst_counted_binding_unavailable",
    );

    log::info!("[v70] e2e 14x 模板跑完");
    // 2026-09-20: T-11 移出 governance smoke (1 → 0) — 本块不再产出
    // disposition, smoke 清单清零。
    Ok(vec![])
}

/// 窗口：盘前08:00-09:30、盘中09:30-15:00、盘后15:00-22:00。

fn validate_announcement_watch_codes(
    registered_watch_codes: &std::collections::HashSet<String>,
) -> Result<std::collections::HashSet<String>, String> {
    if registered_watch_codes
        .iter()
        .any(|code| code.trim().is_empty())
    {
        return Err("BR-138 公告受众代码为空".to_string());
    }
    Ok(registered_watch_codes.clone())
}

fn collect_announcement_watch_codes(
    watchlist: Result<Vec<stock_analysis::portfolio::Position>, String>,
) -> Result<std::collections::HashSet<String>, String> {
    let codes = watchlist?
        .into_iter()
        .map(|position| position.code)
        .collect();
    validate_announcement_watch_codes(&codes)
}

type AnnouncementWatchLoadTask =
    tokio::task::JoinHandle<Result<Vec<stock_analysis::portfolio::Position>, String>>;

async fn poll_announcement_watch_load(
    task: &mut Option<AnnouncementWatchLoadTask>,
) -> Result<Vec<stock_analysis::portfolio::Position>, String> {
    let Some(handle) = task.take() else {
        return Err("BR-138 explicit watch load was not started".to_string());
    };
    if !handle.is_finished() {
        *task = Some(handle);
        return Err("BR-138 explicit watch load is still in progress".to_string());
    }
    handle
        .await
        .map_err(|error| format!("BR-138 explicit watch background task failed: {error}"))?
}

type ConceptIndexRefreshBatch = (
    std::collections::HashSet<String>,
    std::collections::HashMap<String, Vec<String>>,
);
type ConceptIndexRefreshTask = tokio::task::JoinHandle<Result<ConceptIndexRefreshBatch, String>>;

async fn poll_concept_index_refresh(
    task: &mut Option<ConceptIndexRefreshTask>,
) -> Option<Result<ConceptIndexRefreshBatch, String>> {
    if !task.as_ref()?.is_finished() {
        return None;
    }
    let handle = task.take()?;
    Some(
        handle
            .await
            .map_err(|error| format!("BR-188 concept index background task failed: {error}"))
            .and_then(|result| result),
    )
}

fn merge_news_monitor_codes(
    holding_codes: Result<std::collections::HashSet<String>, String>,
    watch_codes: Option<&std::collections::HashSet<String>>,
) -> Result<std::collections::HashSet<String>, String> {
    let mut codes = holding_codes?;
    if let Some(watch_codes) = watch_codes {
        codes.extend(watch_codes.iter().cloned());
    }
    Ok(codes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnnouncementWatchReadiness {
    Pending,
    Failed,
    Ready,
}

fn announcement_watch_readiness(
    watchlist: &Result<Vec<stock_analysis::portfolio::Position>, String>,
) -> AnnouncementWatchReadiness {
    match watchlist {
        Ok(_) => AnnouncementWatchReadiness::Ready,
        Err(error) if error.contains("still in progress") => AnnouncementWatchReadiness::Pending,
        Err(_) => AnnouncementWatchReadiness::Failed,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
enum NewsOuterTickPhase {
    CriticalFlash = 0,
    HoldingEarnings = 1,
    L2 = 2,
    Announcement = 3,
    Reset = 4,
    Flush = 5,
    Banner = 6,
    Sleep = 7,
}

impl NewsOuterTickPhase {
    const ALL: [Self; 8] = [
        Self::CriticalFlash,
        Self::HoldingEarnings,
        Self::L2,
        Self::Announcement,
        Self::Reset,
        Self::Flush,
        Self::Banner,
        Self::Sleep,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::CriticalFlash => "critical_flash",
            Self::HoldingEarnings => "holding_earnings",
            Self::L2 => "l2",
            Self::Announcement => "announcement",
            Self::Reset => "reset",
            Self::Flush => "flush",
            Self::Banner => "banner",
            Self::Sleep => "sleep",
        }
    }
}

#[derive(Debug)]
struct NewsOuterTickCoordinator {
    watch_readiness: AnnouncementWatchReadiness,
    entered: [u8; NewsOuterTickPhase::ALL.len()],
}

impl NewsOuterTickCoordinator {
    fn new(watch_readiness: AnnouncementWatchReadiness) -> Self {
        Self {
            watch_readiness,
            entered: [0; NewsOuterTickPhase::ALL.len()],
        }
    }

    fn set_watch_readiness(&mut self, watch_readiness: AnnouncementWatchReadiness) {
        self.watch_readiness = watch_readiness;
    }

    fn enter(&mut self, phase: NewsOuterTickPhase) -> bool {
        let enabled = phase != NewsOuterTickPhase::Announcement
            || self.watch_readiness == AnnouncementWatchReadiness::Ready;
        if enabled {
            self.entered[phase as usize] = self.entered[phase as usize].saturating_add(1);
        }
        enabled
    }

    fn entered_count(&self, phase: NewsOuterTickPhase) -> u8 {
        self.entered[phase as usize]
    }

    fn finish(&self) -> Result<(), String> {
        for phase in NewsOuterTickPhase::ALL {
            let expected = if phase == NewsOuterTickPhase::Announcement
                && self.watch_readiness != AnnouncementWatchReadiness::Ready
            {
                0
            } else {
                1
            };
            let actual = self.entered_count(phase);
            if actual != expected {
                return Err(format!(
                    "BR-138 outer tick phase {} entered {} times, expected {} for watch {:?}",
                    phase.label(),
                    actual,
                    expected,
                    self.watch_readiness
                ));
            }
        }
        Ok(())
    }
}

/// BR-152: earnings/analyst enrichment belongs to the existing post-close
/// review pipeline (v18/v19); the intraday news loop must not call these slow
/// providers. It may only consume data already persisted by that pipeline.
fn post_close_analysis_window_open(now: chrono::NaiveDateTime) -> bool {
    now.time() >= chrono::NaiveTime::from_hms_opt(15, 0, 0).expect("valid post-close time")
}

fn load_announcement_audience_codes(
    registered_watch_codes: &std::collections::HashSet<String>,
) -> (std::collections::HashSet<String>, Option<String>) {
    // BR-226: 券商未接入时, 用户每日确认的持仓快照
    // (append-only + 不可变 snapshot_id + evidence_sha256 + 用户确认时间)
    // 作为持仓受众证据, 24 小时新鲜度 (用户每日提供)。不满足条件时
    // 回退到自选受众并显式声明 (BR-138 保持 fail-closed)。
    use stock_analysis::database::user_position_snapshot::latest_user_position_snapshot;
    let snapshot = match latest_user_position_snapshot() {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => {
            return (
                registered_watch_codes.clone(),
                Some(
                    "BR-226 user position snapshot not provided; excluded from announcement audience"
                        .to_string(),
                ),
            );
        }
        Err(error) => {
            return (
                registered_watch_codes.clone(),
                Some(format!(
                    "BR-226 user position snapshot read failed: {error}; excluded from announcement audience"
                )),
            );
        }
    };
    let snapshot_local = snapshot.effective_at.with_timezone(&chrono::Local);
    let age_hours = chrono::Local::now()
        .signed_duration_since(snapshot_local)
        .num_hours();
    if age_hours > 24 {
        return (
            registered_watch_codes.clone(),
            Some(format!(
                "BR-226 user position snapshot stale (effective_at {}, {age_hours}h ago); excluded from announcement audience",
                snapshot.effective_at
            )),
        );
    }
    if snapshot.confirm_empty {
        return (
            registered_watch_codes.clone(),
            Some(
                "BR-226 user position snapshot confirms empty; excluded from announcement audience"
                    .to_string(),
            ),
        );
    }
    let mut audience: std::collections::HashSet<String> = snapshot
        .items
        .iter()
        .map(|item| item.code.clone())
        .collect();
    audience.extend(registered_watch_codes.iter().cloned());
    log::info!(
        "[NewsMonitor][BR-226] 用户确认持仓快照作为持仓受众: {} 只持仓 + {} 只自选 (snapshot_id={}, effective_at={})",
        snapshot.items.len(),
        registered_watch_codes.len(),
        snapshot.snapshot_id,
        snapshot.effective_at
    );
    (audience, None)
}

#[cfg(test)]
fn isolate_announcement_position_failure(
    audience: Result<std::collections::HashSet<String>, String>,
    registered_watch_codes: &std::collections::HashSet<String>,
) -> (std::collections::HashSet<String>, Option<String>) {
    match audience {
        Ok(audience) => (audience, None),
        Err(error) => (registered_watch_codes.clone(), Some(error)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnnouncementAlertAction {
    NormalizedDownstream,
    Suppress,
}

fn announcement_alert_action(
    input_index: usize,
    route: &v17_sources::AnnouncementSourceRouteReport,
) -> AnnouncementAlertAction {
    match route.disposition_for_input(input_index) {
        Some(v17_sources::AnnouncementDisposition::Pushed) => {
            AnnouncementAlertAction::NormalizedDownstream
        }
        Some(
            v17_sources::AnnouncementDisposition::FilteredClassification
            | v17_sources::AnnouncementDisposition::FilteredLifecycle
            | v17_sources::AnnouncementDisposition::FilteredAudience
            | v17_sources::AnnouncementDisposition::FilteredDuplicate
            | v17_sources::AnnouncementDisposition::Failed,
        ) => AnnouncementAlertAction::Suppress,
        None => {
            log::error!(
                "[公告][BR-137][BR-138] provider input missing normalized disposition: index={input_index}"
            );
            AnnouncementAlertAction::Suppress
        }
    }
}

async fn initialize_news_monitor<T, F>(initialize: F) -> T
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    tokio::task::spawn_blocking(initialize)
        .await
        .expect("NewsMonitor initialization worker panicked")
}

#[cfg(test)]
mod news_monitor_startup_tests {
    use super::initialize_news_monitor;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocked_news_startup_steps_do_not_delay_data_mode_tick() {
        for blocked_step in 0..4 {
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let (tick_tx, tick_rx) = tokio::sync::oneshot::channel();

            let main_loops = tokio::spawn(async move {
                tokio::join!(
                    initialize_news_monitor(move || {
                        let mut entered_tx = Some(entered_tx);
                        // Model audience read, metadata, news dedup, and signal state.
                        for step in 0..4 {
                            if step == blocked_step {
                                let _ = entered_tx.take().unwrap().send(());
                                release_rx.recv().expect("release blocked startup step");
                            }
                        }
                    }),
                    async {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        let _ = tick_tx.send(());
                    }
                );
            });

            tokio::time::timeout(std::time::Duration::from_secs(1), entered_rx)
                .await
                .expect("news startup step must start")
                .expect("news startup step signal");
            let tick = tokio::time::timeout(std::time::Duration::from_secs(1), tick_rx).await;
            release_tx.send(()).expect("release news startup step");
            tick.expect("data mode tick must run while news startup waits")
                .expect("data mode tick signal");
            tokio::time::timeout(std::time::Duration::from_secs(1), main_loops)
                .await
                .expect("main loops must finish")
                .expect("main loops task must succeed");
        }
    }
}

async fn news_monitor_loop(selection_v2_enabled: bool) {
    use stock_analysis::monitor::detector::AlertEvent;

    use stock_analysis::monitor::news_monitor::NewsMonitor;

    use stock_analysis::monitor::signal_state::SignalStateMachine;

    let poll_secs: u64 = std::env::var("NEWS_POLL_INTERVAL")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(120);

    log::info!("[NewsMonitor] 启动（独立窗口，不随价格扫描器静默）");
    let (critical_completion_tx, mut critical_completion_rx) =
        stock_analysis::monitor::news_ai::critical_news_completion_channel();
    // Startup reads metadata and SQLite, including dedup and signal restoration.
    // Keep the ordered blocking work off the joined DataMode timer task.
    let (mut nm, mut sm, news_ai_producer) = initialize_news_monitor(move || {
        // BR-226: 启动时声明持仓受众证据状态 (用户确认快照 vs 券商批次)
        match stock_analysis::database::user_position_snapshot::latest_user_position_snapshot() {
            Ok(Some(snapshot)) => {
                let age_hours = chrono::Local::now()
                    .signed_duration_since(snapshot.effective_at.with_timezone(&chrono::Local))
                    .num_hours();
                if age_hours <= 24 {
                    log::info!(
                        "[NewsMonitor][BR-226] 持仓受众证据: 用户确认快照 ({} 只, effective_at {}, {}h 内)",
                        snapshot.items.len(),
                        snapshot.effective_at,
                        age_hours
                    );
                } else {
                    log::warn!(
                        "[NewsMonitor][BR-226] 持仓受众证据过期: 快照 effective_at {} 已 {age_hours}h; 持仓身份排除, 自选受众继续",
                        snapshot.effective_at
                    );
                }
            }
            Ok(None) => log::warn!(
                "[NewsMonitor][BR-226] 持仓受众证据缺失: 未提供用户持仓快照; 持仓身份排除, 自选受众继续"
            ),
            Err(error) => log::warn!(
                "[NewsMonitor][BR-226] 持仓受众证据读取失败: {error}; 持仓身份排除, 自选受众继续"
            ),
        }

        let mut nm = NewsMonitor::new();
        nm.restore_dedup();

        let news_ai_producer = news_ai_shadow::NewsAiProducer::from_runtime()
            .with_critical_completion(critical_completion_tx);
        news_ai_producer.log_startup_banner();
        log::info!("[NewsAI][BR244] designated N01 purpose shares existing call budget; new audited score and full authority required");
        news_ai_producer.schedule_tick(
            selection_v2_enabled,
            stock_analysis::calendar::current_session(),
            None,
        );

        let mut sm = SignalStateMachine::default();
        sm.restore_state();
        (nm, sm, news_ai_producer)
    })
    .await;

    let mut last_concept_refresh = std::time::Instant::now();

    let mut last_flush = std::time::Instant::now();

    // v17.7 Task 7: AnalystStateStore for per-(code, broker) rating tracking
    let analyst_store =
        stock_analysis::news::aggregator::analyst_state::AnalystStateStore::new(10_000);

    // v17.7 Task 7: Last poll timestamps for earnings and analyst data (per code)
    let last_poll_earnings: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    > = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let last_poll_analyst: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    > = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));

    let mut announcement_watch_load: Option<AnnouncementWatchLoadTask> = None;
    let mut concept_index_refresh: Option<ConceptIndexRefreshTask> = None;

    // BR-244: one process-local owner preserves event/window dedup across all
    // news ticks. It carries no selection-ingress capability.
    let news_flash_gate =
        crate::news_aggregator_init::NewsFlashGate::new(chrono::Local::now().date_naive());
    // Retain the four raw-feed breaker slots across every resident news tick.
    // Source recovery here does not claim coverage of other gateway callers.
    let raw_news_sources =
        stock_analysis::news::aggregator::raw_v2::GlobalNewsSourceRegistry::new();
    let mut news_flash_gate = initialize_news_monitor(move || {
        let mut news_flash_gate = news_flash_gate;
        log::info!("[NewsFlash][BR244] raw SourceOnly path cannot mint scored N01; completion receiver registered, awaiting fresh model receipt, immutable score readback and delivery authority; configured model availability is reported by NewsAI new_analysis");
        let news_flash_startup_date = chrono::Local::now().date_naive();
        match stock_analysis::event::reconcile_news_flash_business_date(news_flash_startup_date) {
            Ok(snapshot) => {
                if let Err(error) = news_flash_gate.recover(&snapshot) {
                    log::error!(
                        "[GlobalNews][BR-244] startup NewsFlash authority recovery failed: {error:?}"
                    );
                }
            }
            Err(error) => {
                log::error!(
                    "[GlobalNews][BR-244] startup NewsFlash authority unavailable; sink disabled until recovery: {error}"
                );
            }
        }
        news_flash_gate
    })
    .await;

    loop {
        let monitor_config = stock_analysis::config::get_monitor_config();
        if !NewsMonitor::should_run() {
            publish_raw_news_source_recovery(&raw_news_sources);
            news_ai_producer.schedule_tick(
                selection_v2_enabled,
                stock_analysis::calendar::current_session(),
                None,
            );
            wait_for_critical_completions(
                &mut critical_completion_rx,
                &mut news_flash_gate,
                tokio::time::Instant::now() + tokio::time::Duration::from_secs(60),
                monitor_config.news_critical_score_threshold,
                monitor_config.news_max_critical_per_day,
            )
            .await;
            continue;
        }

        let mut outer_tick = NewsOuterTickCoordinator::new(AnnouncementWatchReadiness::Pending);
        let mut news_ai_batches = None;

        if announcement_watch_load.is_none() {
            announcement_watch_load = Some(tokio::task::spawn_blocking(
                stock_analysis::portfolio::get_watchlist,
            ));
        }

        // BR-244: public SourceOnly NewsFlash may consume the same-tick opaque
        // raw batch without minting a BR-174 selection receipt. Candidate and
        // selection consumers remain independently gated below.
        if outer_tick.enter(NewsOuterTickPhase::CriticalFlash) {
            let authority_date = chrono::Local::now().date_naive();
            let authority_preflight =
                match news_authority_recovery::reconcile_news_flash_business_date(authority_date)
                    .await
                {
                    Ok(snapshot) => Some(snapshot),
                    Err(error) => {
                        log::error!(
                        "[GlobalNews][BR-244] tick NewsFlash authority unavailable; provider and sink skipped: {error}"
                    );
                        None
                    }
                };
            let mut flash_events = Vec::new();
            let mut raw_batch = None;
            let mut failure_audit_ready = authority_preflight.is_some();
            if authority_preflight.is_some() {
                match stock_analysis::news::aggregator::raw_v2::fetch_raw_global_news_batch(
                    &raw_news_sources,
                    20,
                )
                .await
                {
                    Ok(batch) => {
                        match stock_analysis::news::aggregator::raw_v2::
                            refresh_news_health_from_raw_batch(&batch)
                        {
                            Ok(refresh) => log::info!("[GlobalNews][NewsHealth] refresh={refresh:?} scope=content_freshness_only"),
                            Err(error) => {
                                log::warn!("[GlobalNews][NewsHealth] freshness not recorded: {error}");
                            }
                        }
                        let projection =
                            stock_analysis::news::aggregator::raw_v2::project_news_flash_events(
                                &batch,
                            );
                        for failure in projection.failures() {
                            let error = failure.audit_message();
                            log::warn!(
                                "[GlobalNews][BR-244] NewsFlash source unavailable: {error}"
                            );
                            if let Err(audit_error) =
                                crate::news_aggregator_init::audit_news_flash_source_failure(
                                    failure,
                                )
                            {
                                failure_audit_ready = false;
                                log::error!(
                                    "[GlobalNews][BR-244] immutable failure audit unavailable; public sink fails closed: {audit_error}"
                                );
                            }
                        }
                        let (events, _) = projection.into_parts();
                        flash_events = events;
                        raw_batch = Some(batch);
                    }
                    Err(error) => {
                        let error = format!("BR-244 raw_batch_acquisition_failed:{error}");
                        log::warn!("[GlobalNews][BR-244] {error}");
                        if let Err(audit_error) =
                            crate::news_aggregator_init::audit_news_flash_batch_failure(
                                &error,
                                chrono::Utc::now(),
                            )
                        {
                            failure_audit_ready = false;
                            log::error!(
                                "[GlobalNews][BR-244] immutable batch-failure audit unavailable: {audit_error}"
                            );
                        }
                    }
                }
            }
            publish_raw_news_source_recovery(&raw_news_sources);

            // BR-244: projection and every immutable failure audit complete
            // before the snapshot that may authorize reservation. The earlier
            // read is provider preflight only and is never reused for reserve.
            let reserve_authority_date = chrono::Local::now().date_naive();
            let fresh_authority = match news_authority_recovery::reconcile_news_flash_business_date(
                reserve_authority_date,
            )
            .await
            {
                Ok(snapshot) => Some(snapshot),
                Err(error) => {
                    failure_audit_ready = false;
                    log::error!(
                            "[GlobalNews][BR-244] fresh pre-reserve authority unavailable; sink skipped: {error}"
                        );
                    None
                }
            };
            // Recovery may wait on a worker or cross a window/date boundary.
            // Reservation uses the clock after that immutable read completes.
            let reserve_now = chrono::Local::now();
            let reservations = if failure_audit_ready {
                match fresh_authority.as_ref() {
                    Some(snapshot) => match news_flash_gate.reserve_from_authority(
                        snapshot,
                        &flash_events,
                        reserve_now,
                        monitor_config.news_critical_score_threshold,
                        monitor_config.news_max_critical_per_day,
                    ) {
                        Ok(reservations) => reservations,
                        Err(error) => {
                            log::error!(
                                "[GlobalNews][BR-244] authority-bound reservation failed closed: {error:?}"
                            );
                            Vec::new()
                        }
                    },
                    None => Vec::new(),
                }
            } else {
                Vec::new()
            };
            let (critical_pushed, aggregate_pushed) = if failure_audit_ready {
                crate::news_aggregator_init::push_flash_reservations(
                    &mut news_flash_gate,
                    reservations,
                )
                .await
            } else {
                for reservation in reservations {
                    if let Err(error) = news_flash_gate.settle(
                        reservation,
                        crate::news_aggregator_init::FlashSettlement::RolledBack {
                            reason: "required immutable source-failure audit unavailable"
                                .to_owned(),
                        },
                    ) {
                        log::error!(
                            "[GlobalNews][BR-244] fail-closed reservation rollback failed: {error:?}"
                        );
                    }
                }
                (0, 0)
            };
            if critical_pushed > 0 || aggregate_pushed > 0 {
                log::info!(
                    "[GlobalNews][BR-244] accepted critical={} aggregate={}",
                    critical_pushed,
                    aggregate_pushed
                );
            }

            // BR-244: public SourceOnly reserve/dispatch/settle is complete
            // before BR-172 selection ingress, NewsAI and candidate/LLM work.
            if let Some(batch) = raw_batch {
                let session = stock_analysis::calendar::current_session();
                let admitted: Vec<stock_analysis::news::aggregator::AdmittedGlobalNewsBatch> =
                    batch
                        .attempts()
                        .iter()
                        .filter_map(|attempt| {
                            let terminal = attempt.terminal();
                            let records = terminal.records()?;
                            let evidence = terminal.evidence()?;
                            Some(
                            stock_analysis::news::aggregator::AdmittedGlobalNewsBatch::from_parts(
                                records.to_vec(),
                                evidence.clone(),
                            ),
                        )
                        })
                        .collect();
                news_ai_batches = Some(admitted);
                if selection_v2_enabled && (session.is_trading() || session.is_auction()) {
                    let titles: Vec<String> = batch
                        .attempts()
                        .iter()
                        .flat_map(|attempt| {
                            attempt
                                .terminal()
                                .records()
                                .map(|records| records.iter().map(|record| record.title.clone()))
                                .into_iter()
                                .flatten()
                        })
                        .collect();
                    let (recorded, skipped) =
                        crate::news_aggregator_init::candidate_ingest_from_news(&titles).await;
                    log::info!(
                        "[GlobalNews][BR-183] Track A tick records={} recorded={} skipped={}",
                        titles.len(),
                        recorded,
                        skipped
                    );
                } else {
                    log::debug!(
                        "[GlobalNews][BR-174][BR-183] selection consumers skipped: enabled={} session={:?}",
                        selection_v2_enabled,
                        session
                    );
                }
            }
        }

        // Preserve the original N02 CriticalFlash phase before handling queued
        // N01 scores. Never await an unfinished model or drain to exhaustion.
        drain_ready_critical_completions(
            &mut critical_completion_rx,
            &mut news_flash_gate,
            monitor_config.news_critical_score_threshold,
            monitor_config.news_max_critical_per_day,
        )
        .await;

        // One owner always recovers durable work, with optional same-tick live
        // analysis. Missing batches/activation/market windows never hide recovery.
        news_ai_producer.schedule_tick(
            selection_v2_enabled,
            stock_analysis::calendar::current_session(),
            news_ai_batches.as_deref(),
        );

        // BR-138: policy and critical flash have completed before watch
        // readiness is inspected. An unfinished task is retained for the next
        // tick and never awaited here.
        let watchlist = poll_announcement_watch_load(&mut announcement_watch_load).await;
        outer_tick.set_watch_readiness(announcement_watch_readiness(&watchlist));
        if let Ok(positions) = &watchlist {
            for position in positions {
                nm.linker_mut()
                    .register_position(&position.code, &position.name);
            }
        }
        let registered_watch_codes = collect_announcement_watch_codes(watchlist);
        if let Err(error) = &registered_watch_codes {
            if error.contains("still in progress") {
                log::info!("[NewsMonitor][BR-138] 自选池后台加载中；本轮公告受众暂不包含自选增量");
            } else {
                log::error!(
                    "[NewsMonitor][BR-138] 自选池加载失败，本轮隔离公告受众/自选增量: {error}"
                );
            }
        }

        let holding_codes = stock_analysis::portfolio::get_positions().map(|positions| {
            positions
                .into_iter()
                .map(|position| position.code)
                .collect::<std::collections::HashSet<_>>()
        });
        let our_codes =
            match merge_news_monitor_codes(holding_codes, registered_watch_codes.as_ref().ok()) {
                Ok(codes) => {
                    log::info!("[NewsMonitor] L2/财报标的池: {} 只", codes.len());
                    Some(codes)
                }
                Err(error) => {
                    log::error!("[NewsMonitor] 持仓标的加载失败，本轮 L2/财报子链路隔离: {error}");
                    None
                }
            };

        // v17.7 Task 7 / BR-152: poll earnings and analyst upgrades only in
        // the existing post-close analysis window; never make provider calls
        // during the market session.
        if outer_tick.enter(NewsOuterTickPhase::HoldingEarnings)
            && post_close_analysis_window_open(chrono::Local::now().naive_local())
        {
            if let Some(our_codes) = &our_codes {
                let earnings_cfg = stock_analysis::config::get_monitor_config()
                    .v17_7_earnings
                    .clone();
                let poll_secs = earnings_cfg.poll_interval_secs;
                // Convert from config::EarningsConfig to classifier::EarningsConfig
                let classifier_cfg = stock_analysis::news::aggregator::classifier::EarningsConfig {
                    metric: earnings_cfg.metric,
                    beat_threshold_pct: earnings_cfg.beat_threshold_pct,
                    miss_threshold_pct: earnings_cfg.miss_threshold_pct,
                    poll_interval_secs: earnings_cfg.poll_interval_secs,
                };
                let report = v17_sources::poll_earnings_and_analyst(
                    our_codes,
                    &classifier_cfg,
                    &analyst_store,
                    std::sync::Arc::clone(&last_poll_earnings),
                    std::sync::Arc::clone(&last_poll_analyst),
                    poll_secs,
                    poll_secs,
                )
                .await;
                if report.attempted > 0 {
                    log::info!(
                        "[v17.7] earnings/analyst poll: attempted={} classified={} pushed={} skipped={} failed={}",
                        report.attempted,
                        report.classified,
                        report.pushed,
                        report.skipped,
                        report.failed
                    );
                }
            }
        }

        // A slow complete-batch refresh stays owned across ticks, so the next
        // NewsFlash reservation can still run inside its five-minute window.
        if outer_tick.enter(NewsOuterTickPhase::L2) {
            match poll_concept_index_refresh(&mut concept_index_refresh).await {
                Some(Ok((codes, index))) if our_codes.as_ref() == Some(&codes) => {
                    nm.linker_mut().replace_concept_index(index);
                    log::info!(
                        "[NewsMonitor][BR-188] L2 概念索引已更新（{}个板块关联）",
                        nm.linker_ref().concept_count()
                    );
                }
                Some(Ok(_)) => {
                    log::warn!("[NewsMonitor][BR-188] L2 概念索引受众已变化，本轮保留上一份索引")
                }
                Some(Err(error)) => log::error!(
                    "[NewsMonitor][BR-188] L2 概念索引完整批次拒绝，本轮保留上一份索引: {}",
                    error
                ),
                None => {}
            }

            if concept_index_refresh.is_none() && last_concept_refresh.elapsed().as_secs() >= 300 {
                last_concept_refresh = std::time::Instant::now();
                if let Some(our_codes) = &our_codes {
                    let codes = our_codes.clone();
                    concept_index_refresh = Some(tokio::task::spawn_blocking(move || {
                        stock_analysis::monitor::news_monitor::refresh_concept_index_blocking(
                            &codes,
                        )
                        .map(|index| (codes, index))
                    }));
                } else {
                    log::warn!("[NewsMonitor] L2 概念索引刷新跳过（标的来源不可用）");
                }

                // Keep the account banner on the existing refresh cadence.
                evaluate_account_mode_hook(false).await;
            }
        }

        let mut pushed: Vec<AlertEvent> = Vec::new();

        // BR-138/BR-168: 公告失败只隔离公告子链路。采集只能走
        // EventCalendarGateway；关键词仅在完整批次接纳后执行。
        let announcements = if outer_tick.enter(NewsOuterTickPhase::Announcement) {
            match stock_analysis::config::get_announce_keywords() {
                Some(keywords) => {
                    let query_date = chrono::Local::now().date_naive();
                    match stock_analysis::data_gateway::EventCalendarGateway::new()
                        // 断点 B (2026-08-06): 公告分页覆盖不足。
                        // probe 实证: cninfo 当日 936 条 (30 页), 排序倒序(最新优先),
                        // limit=300 = max_pages=10 上限 = 覆盖 11:44→00:00 全天时段。
                        // 原 limit=100 只取前 100 条, 受众公告命中率低 (08-06 实证
                        // 100 条里 0 条命中持仓/自选 39 只)。300 条 ×3 覆盖。
                        // 彻底修复 (上游 max_pages 放开 + 全量拉取) 见断点 B-2。
                        .market_announcements(query_date, 300)
                        .await
                    {
                        Ok(batch) => {
                            log::info!(
                                "[NewsMonitor][BR-159][BR-168] admitted announcement batch: {batch}"
                            );
                            match stock_analysis::announcement::project_event_calendar_batch(
                                batch, &keywords,
                            ) {
                                Ok(projected) => Some(projected),
                                Err(error) => {
                                    log::error!(
                                        "[NewsMonitor][BR-168] 公告批次投影失败，本轮公告隔离: {error}"
                                    );
                                    None
                                }
                            }
                        }
                        Err(error) => {
                            log::error!(
                                "[NewsMonitor][BR-138][BR-168] 公告 Gateway 获取失败，本轮公告隔离: {error}"
                            );
                            None
                        }
                    }
                }
                None => {
                    log::error!("[NewsMonitor][BR-138][BR-168] 公告关键词快照未加载，本轮公告隔离");
                    None
                }
            }
        } else {
            None
        };

        if let Some((announcement_batch, registered_watch_codes)) =
            announcements.zip(registered_watch_codes.as_ref().ok())
        {
            let anns = &announcement_batch.announcements;
            let (announcement_audience_codes, position_audience_error) =
                load_announcement_audience_codes(registered_watch_codes);
            if let Some(error) = position_audience_error {
                log::warn!(
                    "[NewsMonitor][BR-138] {error}; 不可验证持仓身份已排除，独立自选受众继续"
                );
            }

            // 异步预解析：公告 API 缺失 code 时，只使用统一身份合同。
            let mut resolved_codes: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for ann in anns {
                if ann.code.is_empty() && !ann.name.is_empty() {
                    if let Some(code) = nm.linker_ref().lookup_code_by_name(&ann.name) {
                        resolved_codes.insert(ann.name.clone(), code.to_string());
                    } else {
                        match stock_analysis::monitor::news_monitor::resolve_code_by_name(&ann.name)
                            .await
                        {
                            Ok(Some(code)) => {
                                log::info!("[NewsMonitor] 反查 {} → {}", ann.name, code);
                                resolved_codes.insert(ann.name.clone(), code);
                            }
                            Ok(None) => {}
                            Err(error) => log::warn!(
                                "[NewsMonitor][BR-164] 公告名称反查不可用，证券身份保持缺失 name={:?}: {error}",
                                ann.name
                            ),
                        }
                    }
                }
            }

            let events = nm.process_announcements_indexed(anns, &resolved_codes);

            // BR-112/BR-137: successfully classified announcements have exactly one
            // governed owner. Every normalized outcome remains explicit; legacy is
            // retained only for classification failures, never as an outcome fallback.
            let announcement_route = v17_sources::route_announcement_batch(
                &announcement_batch,
                &announcement_audience_codes,
            )
            .await;
            let disposition_counts = announcement_route.disposition_counts();
            log::info!(
                "[公告][BR-137][BR-138] attempted={} classified={} pushed={} skipped={} failed={} audience={} disposition_pushed={} disposition_classification={} disposition_lifecycle={} disposition_audience={} disposition_failed={}",
                announcement_route.source.attempted,
                announcement_route.source.classified,
                announcement_route.source.pushed,
                announcement_route.source.skipped,
                announcement_route.source.failed,
                announcement_audience_codes.len(),
                disposition_counts.pushed,
                disposition_counts.filtered_classification,
                disposition_counts.filtered_lifecycle,
                disposition_counts.filtered_audience,
                disposition_counts.failed
            );

            for (input_index, event) in events {
                if let Some(alert) = sm.process(event) {
                    match announcement_alert_action(input_index, &announcement_route) {
                        AnnouncementAlertAction::NormalizedDownstream => pushed.push(alert),
                        AnnouncementAlertAction::Suppress => log::debug!(
                            "[公告][BR-137][BR-138] legacy and downstream push suppressed: normalized disposition is not Pushed"
                        ),
                    }
                }
            }
        }

        // ═══════════════════════════════════════════════════════════════

        // v29 + v60: D-01 新闻驱动个股推送 (事件驱动)

        //   - 触发: pushed 不空 (有重要公告/事件) 时, 每轮 news_monitor_loop 调一次

        //   - v60 F9: 加 AlertLevel::Important 过滤 (NewsRanker line 2830 已有)

        //     - 低优先级 Info 事件不再触发 D-01 1h memo slot

        //   - 去重: dispatcher memo 1h/票 + push_governor 20min 冷却 (v12 §14.5)

        //   - 数据源: 已接纳的统一新闻/公告候选事实

        //   - 静默: 候选台空时短路返回, log

        // ═══════════════════════════════════════════════════════════════

        let has_important: bool = pushed
            .iter()
            .any(|ev| ev.level >= stock_analysis::monitor::detector::AlertLevel::Important);

        if has_important {
            use push_templates::dispatch_news_to_idea_daily;

            // v41: 读共享 banner (替换写死)

            if let Some(banner) = current_banner_for("D-01 news-to-idea") {
                let now_ts = chrono::Local::now();
                let hhmm = now_ts.format("%H:%M").to_string();
                if !dispatch_news_to_idea_daily(&hhmm, &banner).await {
                    log::error!("[D-01][BR-091] dispatcher did not confirm delivery");
                }
            }
        }

        // ═══════════════════════════════════════════════════════════════

        // v33 + v60: I-02 新闻催化映射 (事件驱动, 同 D-01 时机)

        //   - 触发: pushed 不空 (有重要公告) 时, 调一次

        //   - v60 F9: 加 AlertLevel::Important 过滤

        //   - 数据源: load_news_catalyst_snapshot_real (公告 + 板块聚类)

        //   - 模板: render_news_catalyst (带 banner)

        //   - 静默: 公告空时短路

        //   - 与 D-01 互补: D-01 推个股, I-02 推板块

        // ═══════════════════════════════════════════════════════════════

        if has_important {
            use push_templates::dispatch_news_catalyst_daily;

            // v41: 读共享 banner

            if let Some(banner) = current_banner_for("I-02 news catalyst") {
                let now_ts = chrono::Local::now();
                let hhmm = now_ts.format("%H:%M").to_string();
                if !dispatch_news_catalyst_daily(&hhmm, &banner).await {
                    log::error!("[I-02][BR-091] dispatcher did not confirm delivery");
                }
            }
        }

        // 每日重置

        let today = chrono::Local::now().format("%Y%m%d").to_string();

        if outer_tick.enter(NewsOuterTickPhase::Reset) {
            use std::sync::Mutex;

            static LAST_DATE: Mutex<Option<String>> = Mutex::new(None);

            let mut last = LAST_DATE.lock().unwrap();

            if last.as_deref() != Some(&today) {
                sm.daily_reset();

                *last = Some(today);
            }
        }

        // v5: 每 5 分钟刷盘

        let flush_scheduled = outer_tick.enter(NewsOuterTickPhase::Flush);
        let banner_scheduled = outer_tick.enter(NewsOuterTickPhase::Banner);
        if flush_scheduled && last_flush.elapsed().as_secs() >= 300 {
            last_flush = std::time::Instant::now();

            nm.flush_dedup();

            sm.flush_state();

            // v41: 周期刷新 banner (AccountMode + DataMode 评估 → 写 LATEST_BANNER)

            if banner_scheduled {
                evaluate_account_mode_hook(false).await;
            }
        }

        if outer_tick.enter(NewsOuterTickPhase::Sleep) {
            if let Err(error) = outer_tick.finish() {
                log::error!("[NewsMonitor][BR-138] outer tick contract failed: {error}");
            }
            let sleep_deadline =
                tokio::time::Instant::now() + tokio::time::Duration::from_secs(poll_secs);
            wait_for_critical_completions(
                &mut critical_completion_rx,
                &mut news_flash_gate,
                sleep_deadline,
                monitor_config.news_critical_score_threshold,
                monitor_config.news_max_critical_per_day,
            )
            .await;
        }
    }
}

async fn drain_ready_critical_completions(
    receiver: &mut stock_analysis::monitor::news_ai::CriticalCompletionReceiver,
    gate: &mut crate::news_aggregator_init::NewsFlashGate,
    threshold: u8,
    max_per_day: u32,
) {
    let mut ready = Vec::new();
    for _ in 0..5 {
        let Some(score) = receiver.try_receive() else {
            break;
        };
        ready.push(score);
    }
    // 同一轮到达的多条高分快讯按权威强度降序处理；否则完成顺序会让
    // 85 先于 88 入队。跨轮次仍按到达时间，实时告警不等待未来分数。
    ready.sort_by_key(|score| std::cmp::Reverse(score.strength()));
    for score in ready {
        reserve_completed_critical_news(gate, score, threshold, max_per_day).await;
    }
}
async fn wait_for_critical_completions(
    receiver: &mut stock_analysis::monitor::news_ai::CriticalCompletionReceiver,
    gate: &mut crate::news_aggregator_init::NewsFlashGate,
    deadline: tokio::time::Instant,
    threshold: u8,
    max_per_day: u32,
) {
    loop {
        match receiver.receive_until(deadline).await {
            stock_analysis::monitor::news_ai::CriticalCompletionWait::Score(score) => {
                reserve_completed_critical_news(gate, score, threshold, max_per_day).await;
            }
            stock_analysis::monitor::news_ai::CriticalCompletionWait::Deadline => break,
            stock_analysis::monitor::news_ai::CriticalCompletionWait::Closed => {
                tokio::time::sleep_until(deadline).await;
                break;
            }
        }
    }
}

async fn reserve_completed_critical_news(
    gate: &mut crate::news_aggregator_init::NewsFlashGate,
    score: stock_analysis::monitor::news_ai::AuditedNewsCritical,
    threshold: u8,
    max_per_day: u32,
) {
    let now = chrono::Local::now();
    if matches!(
        stock_analysis::event::runtime_delivery_audit_health(),
        stock_analysis::event::AuditHealth::Degraded { .. }
    ) {
        log::error!("[NewsFlash][BR244] score completion refused: delivery audit degraded");
        return;
    }
    let authority =
        match stock_analysis::event::reconcile_news_flash_business_date(now.date_naive()) {
            Ok(value) => value,
            Err(error) => {
                log::error!("[NewsFlash][BR244] critical authority unavailable: {error}");
                return;
            }
        };
    let now = chrono::Local::now();
    let reservations = match score {
        stock_analysis::monitor::news_ai::AuditedNewsCritical::Equity(value) => {
            gate.reserve_critical_from_authority(&authority, value, now, threshold, max_per_day)
        }
        stock_analysis::monitor::news_ai::AuditedNewsCritical::Global(value) => gate
            .reserve_global_critical_from_authority(&authority, value, now, threshold, max_per_day),
    };
    match reservations {
        Ok(reservations) => {
            crate::news_aggregator_init::push_flash_reservations(gate, reservations).await;
        }
        Err(error) => log::error!("[NewsFlash][BR244] critical completion refused: {error}"),
    }
}

// BR-151 / BR-153 T0 START
struct PreparedT0Advice {
    code: String,
    text: String,
    binding: durable_delivery_runtime::CountedDeliveryBinding,
}

/// PaperSell 生产 gate — 已解除 (2026-09-01):
/// v19 review (2026-08-12) 曾因无批次账本暂停投递 (混合摊薄成本 + MIN(ts) T+1 →
/// 收益率 >100% / 当日即卖 / 60s 内卖)。FIFO 批次账本已重建并接线
/// (paper_lot_ledger.rs, 2026-08-23 de283aa..73174c1; paper_sell.rs:207
/// rebuild_paper_positions), 模块测试 11/11 + 11/11 全绿, 默认放行。
/// 逃生口: `PAPER_SELL_DISABLED=1` 显式禁用 (启动 banner 一次 + 跳过 warn 节流)。
fn paper_sell_paused(phase: &str) -> bool {
    if std::env::var("PAPER_SELL_DISABLED")
        .map(|value| value == "1")
        .unwrap_or(false)
    {
        static BANNER: std::sync::Once = std::sync::Once::new();
        BANNER.call_once(|| {
            log::warn!("[paper_sell] disabled=manual; 虚拟盘卖出投递暂停 (PAPER_SELL_DISABLED=1)");
        });
        static LAST_WARN_SECS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let last = LAST_WARN_SECS.load(std::sync::atomic::Ordering::Relaxed);
        if now_secs.saturating_sub(last) >= 1800 {
            LAST_WARN_SECS.store(now_secs, std::sync::atomic::Ordering::Relaxed);
            log::warn!("[paper_sell] {phase} disabled=manual; 跳过虚拟盘卖出扫描");
        }
        return true;
    }
    false
}

async fn prepare_t0_messages() -> Result<Vec<PreparedT0Advice>, String> {
    use stock_analysis::decision::t0_advisor::{
        evaluate_structured, T0PlanDecision, T0PlanDecisionBindingV1, T0Position,
        T0PositionSnapshotBindingV1,
    };

    let snapshot =
        stock_analysis::database::user_position_snapshot::latest_user_position_snapshot()?;
    let Some(snapshot) = snapshot else {
        log::warn!("[做T-持仓][BR-153] skipped reason=user_snapshot_missing");
        return Ok(Vec::new());
    };
    let snapshot_id = snapshot.snapshot_id.clone();
    let snapshot_binding = T0PositionSnapshotBindingV1::new(
        snapshot_id.clone(),
        snapshot.evidence_sha256,
        snapshot.effective_at,
        snapshot.confirmed_at,
    )?;
    let positions = snapshot
        .items
        .into_iter()
        .map(|item| T0Position {
            code: item.code,
            name: item.name,
            total_quantity: item.quantity,
            cost_price: item.cost_price,
            snapshot: snapshot_binding.clone(),
        })
        .collect::<Vec<_>>();
    if positions.is_empty() {
        // v15.x 规则 4: 静默路径必须出声。快照存在但无持仓项 = 做T 无标的,
        // warn 让运营知道「快照导入成功但无内容」而非神秘无声。
        log::warn!(
            "[做T-持仓][BR-153] skipped reason=positions_empty snapshot_id={snapshot_id} (快照存在但无持仓项)"
        );
        return Ok(Vec::new());
    }
    let codes = positions
        .iter()
        .map(|position| position.code.clone())
        .collect::<Vec<_>>();
    let batch =
        blocking_market_data::run_blocking_market_data("BR-153 remote T0 evidence", move || {
            stock_analysis::data_gateway::grpc_source::bridge_for("T0Evidence")
                .and_then(|bridge| bridge.t0_evidence_batch(&codes))
                .map_err(|error| error.to_string())
        })
        .await?;

    log::info!(
        "[做T-持仓][BR-153] batch={} source_at={} observed_at={} records={} rejected={}",
        batch.batch_id.get(..12).unwrap_or(batch.batch_id.as_str()),
        batch.source_at,
        batch.observed_at,
        batch.records.len(),
        batch.rejections.len()
    );
    for rejection in &batch.rejections {
        log::warn!(
            "[做T-持仓][BR-153] code={} isolated reason_code={} retryable={} detail={}",
            rejection.code,
            rejection.reason_code,
            rejection.retryable,
            rejection.detail
        );
    }

    // 2026-08-21 用户指令「拿不到时间先跳过, 标注时间不可信」: 桥组装延迟致
    // source_at 超 5s 门时批次带 time_untrustworthy=true, 必须出声标注, 禁止静默放行。
    if batch.time_untrustworthy {
        log::warn!(
            "[做T-持仓][BR-153][时间不可信] batch={} source_at={} observed_at={} \
             records={} — 推送内容带「时间不可信」标注, 仅供参考",
            batch.batch_id.get(..12).unwrap_or(batch.batch_id.as_str()),
            batch.source_at,
            batch.observed_at,
            batch.records.len(),
        );
    }

    let by_code = positions
        .iter()
        .map(|position| (position.code.as_str(), position))
        .collect::<std::collections::HashMap<_, _>>();
    let banner = current_banner_for("做T-持仓 BR-153")
        .ok_or_else(|| "BR-153 evaluated banner unavailable".to_string())?;
    let mut messages = Vec::new();
    for evidence in &batch.records {
        let Some(position) = by_code.get(evidence.code.as_str()) else {
            return Err(format!(
                "BR-153 source returned non-position code={}",
                evidence.code
            ));
        };
        match evaluate_structured(position, evidence) {
            T0PlanDecision::Advice(plan) => {
                let decision_binding = T0PlanDecisionBindingV1::new(position, evidence, &plan)?;
                let text = push_templates::render_t0_advice(
                    &banner,
                    push_templates::T0AdviceParams::from(&plan),
                );
                // 2026-08-21 用户指令「拿不到时间先跳过, 标注时间不可信」:
                // 批次 age 门被放宽 (time_untrustworthy=true) 时, 推送正文必须带标注, 出声不可静默。
                let text = if batch.time_untrustworthy {
                    format!("[⚠️时间不可信] 上游数据超 5s 新鲜度门(桥组装延迟), 仅供参考\n{text}")
                } else {
                    text
                };
                let decision_id = decision_binding.decision_id()?;
                let source_binding_canonical = decision_binding.canonical_bytes()?;
                let delivery_subject_hash = decision_binding.delivery_subject_hash()?;
                let business_date = evidence
                    .observed_at
                    .with_timezone(&chrono::Local)
                    .date_naive();
                let binding = durable_delivery_runtime::CountedDeliveryBinding::new(
                    business_date,
                    decision_id,
                    source_binding_canonical,
                    durable_delivery_runtime::CountedDeliveryScope::Ticket {
                        instrument: decision_binding.instrument().clone(),
                    },
                    delivery_subject_hash,
                    durable_delivery_runtime::CountedDeliveryOrigin::Provider {
                        observed_at: Some(evidence.observed_at),
                        as_of: Some(business_date),
                        ordered_batch_ids: vec![decision_binding.evidence_batch_id().to_owned()],
                    },
                    None,
                    true,
                )?;
                messages.push(PreparedT0Advice {
                    code: plan.code,
                    text,
                    binding,
                });
            }
            T0PlanDecision::Forbidden(value) => log::info!(
                "[做T-持仓][BR-153] code={} forbidden reason_code={} reason={}",
                value.code,
                value.reason_code,
                value.reason
            ),
            T0PlanDecision::Rejected(value) => log::debug!(
                "[做T-持仓][BR-153] code={} no_plan reason_code={} reason={}",
                value.code,
                value.reason_code,
                value.reason
            ),
        }
    }
    Ok(messages)
}

fn t0_delivery_outcomes_confirmed(outcomes: &[notify::PushOutcome]) -> bool {
    outcomes.iter().all(|outcome| {
        matches!(
            outcome,
            notify::PushOutcome::Pushed | notify::PushOutcome::Deduped
        )
    })
}
// BR-153 T0 END

// ═══════════════════════════════════════════════════════════════
// BR-192 收尾 (2026-08-07): T-03 持仓操作建议 counted 接线。
// 原 dispatch_holding_plan_daily_result 恒 capability_unavailable
// (holding_plan_counted_binding_unavailable)。真实实现:
//   数据源: BR-226 用户确认快照 (cost/quantity) + 统一行情
//          (market_data::fetch_realtime_quote_batch 精确请求快照代码)。
//   判定规则 (v12 §14.1 简化, 与 I-04 注释一致): 现价相对成本 >+5% 减仓,
//          <-3% 加仓, 否则持有观望。
//   binding: source bytes 保留同轮快照与原始行情批次来源; occurrence =
//          holding-plan:{date}:{code}, scope=Ticket, origin=InternalDurable。
//          原 exact owner 优先恢复, 来源变化不授予重发资格。
//          holding_plan_daily 只读为 LegacyUnknown; 检查时钟不表示完成。
//          唯一完成观察是原 physical Accepted 且本地审计已排空。
// ═══════════════════════════════════════════════════════════════

struct PreparedHoldingPlan {
    code: String,
    text: String,
    binding: durable_delivery_runtime::CountedDeliveryBinding,
}

// ═══════════════════════════════════════════════════════════════
// 2026-08-07 审计接入: T-12 尾盘提示 (CloseCall) counted 接线。
// 原 render_close_call 模板存在但生产零调度。数据源与 T-03 同
// (快照 cost + 统一行情), 判定: 现价相对成本 ≤-3% → 尾盘跳水提示
// (只推跳水, 正常票不推减少噪音)。binding: occurrence =
// close-call:{date}:{code}, origin=InternalDurable。
// ═══════════════════════════════════════════════════════════════

struct PreparedCloseCall {
    code: String,
    text: String,
    binding: durable_delivery_runtime::CountedDeliveryBinding,
}

async fn prepare_close_call_messages(
    banner: &push_templates::BannerCtx,
) -> Result<Vec<PreparedCloseCall>, String> {
    use sha2::{Digest, Sha256};
    use stock_analysis::database::user_position_snapshot::latest_user_position_snapshot;
    use stock_analysis::market_domain::{AssetClass, Exchange, InstrumentId};

    let snapshot = latest_user_position_snapshot()
        .map_err(|error| format!("持仓快照读取失败: {error}"))?
        .ok_or_else(|| "无用户确认持仓快照 (BR-226)".to_string())?;
    if snapshot.confirm_empty || snapshot.items.is_empty() {
        return Ok(Vec::new());
    }
    let quotes = market_data::fetch_position_quotes()
        .map_err(|error| format!("持仓行情批次拒绝: {error}"))?;
    let quote_map: std::collections::HashMap<String, &stock_analysis::market_data::TopStock> =
        quotes.iter().map(|q| (q.code.clone(), q)).collect();

    let business_date = chrono::Local::now().date_naive();
    let hhmm = chrono::Local::now().format("%H:%M").to_string();
    let mut out = Vec::new();
    for item in &snapshot.items {
        let Some(quote) = quote_map.get(&item.code) else {
            continue;
        };
        if item.cost_price <= 0.0 {
            continue;
        }
        let pnl_pct = (quote.price / item.cost_price - 1.0) * 100.0;
        if pnl_pct > -3.0 {
            continue; // 非跳水不推
        }
        let holding = push_templates::CloseCallHolding {
            name: &item.name,
            state: "尾盘跳水-建议处理",
        };
        let text = push_templates::render_close_call(banner, &hhmm, Some(&holding), None);
        let canonical = serde_json::json!({
            "code": item.code,
            "price": quote.price,
            "cost": item.cost_price,
            "pnl_pct": pnl_pct,
            "observed_at": chrono::Local::now().to_rfc3339(),
        });
        let canonical_bytes = canonical.to_string().into_bytes();
        let subject_hash = hex::encode(Sha256::digest(&canonical_bytes));
        let exchange = if item.code.starts_with('6') {
            Exchange::Shanghai
        } else {
            Exchange::Shenzhen
        };
        let instrument = InstrumentId::new(exchange, item.code.clone(), AssetClass::Equity)
            .map_err(|error| format!("instrument 构造失败 code={}: {error}", item.code))?;
        let binding = durable_delivery_runtime::CountedDeliveryBinding::new(
            business_date,
            format!("close-call:{business_date}:{}", item.code),
            canonical_bytes,
            durable_delivery_runtime::CountedDeliveryScope::Ticket { instrument },
            subject_hash,
            durable_delivery_runtime::CountedDeliveryOrigin::InternalDurable,
            None,
            true,
        )
        .map_err(|error| format!("counted binding 构造失败 code={}: {error}", item.code))?;
        out.push(PreparedCloseCall {
            code: item.code.clone(),
            text,
            binding,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests_br153_t0_delivery {
    use super::{notify::PushOutcome, t0_delivery_outcomes_confirmed};

    #[test]
    fn completed_empty_or_confirmed_delivery_batch_advances_timer() {
        assert!(t0_delivery_outcomes_confirmed(&[]));
        assert!(t0_delivery_outcomes_confirmed(&[
            PushOutcome::Pushed,
            PushOutcome::Deduped,
        ]));
    }

    #[test]
    fn denied_or_sink_error_delivery_batch_does_not_advance_timer() {
        assert!(!t0_delivery_outcomes_confirmed(&[PushOutcome::Denied(
            "TEST_CODE governance".to_string(),
        )]));
        assert!(!t0_delivery_outcomes_confirmed(&[
            PushOutcome::Pushed,
            PushOutcome::SinkError("TEST_CODE sink".to_string()),
        ]));
    }
}

#[cfg(test)]
mod tests_br211_paper_exit_containment {
    #[test]
    fn br211_monitor_loop_has_one_containment_banner_and_no_legacy_entry_call() {
        let source = include_str!("main.rs");
        let monitor_loop = source
            .rsplit_once("async fn monitor_loop(paper_scans: &PaperScanSession)")
            .map(|(_, body)| body)
            .expect("monitor loop declaration")
            .split("fn render_board_flow_market_view(")
            .next()
            .expect("monitor loop body");

        assert!(!monitor_loop.contains("paper_engine::run_once("));
        assert_eq!(
            monitor_loop
                .matches("legacy provider/order calls=0")
                .count(),
            1
        );
    }
}

/// 亿元换算: 上游 MoneyFlows 的 main_net 单位为元。
const YUAN_PER_YI: f64 = 1e8;

/// 盘中用独立的 Minute1 观测。逐票保留原始审计批次，不把日级数据改成实时。
async fn fetch_flow_overlay(codes: Vec<String>) -> std::collections::HashMap<String, f64> {
    use futures::{stream, StreamExt};
    use stock_analysis::data_gateway::MarketCapabilitiesGateway;
    use stock_analysis::monitor::data_mode::{mark_capability_success, Capability};

    let mut overlay = std::collections::HashMap::new();
    if codes.is_empty() {
        return overlay;
    }
    let gateway = MarketCapabilitiesGateway::new();
    if std::env::var_os("GRPC_MARKET_CLIENT_BUNDLE").is_some_and(|path| !path.is_empty()) {
        // 共享期限，不让资金面故障拖住后续严格的持仓报价刷新。
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut pending = stream::iter(codes.clone())
            .map(|code| async move {
                MarketCapabilitiesGateway::new()
                    .minute_money_flow(&code)
                    .await
            })
            .buffer_unordered(3);
        loop {
            match tokio::time::timeout_at(deadline, pending.next()).await {
                Ok(Some(Ok(batch))) => {
                    for point in batch.records() {
                        overlay.insert(point.code.clone(), point.main_net / YUAN_PER_YI);
                    }
                }
                Ok(Some(Err(error))) => log::warn!(
                    "[盘中监控] Minute1 资金流不可用 reason={}",
                    error.reason_code()
                ),
                Ok(None) => break,
                Err(_) => {
                    log::warn!("[盘中监控] Minute1 资金流超过本轮 5 秒期限");
                    break;
                }
            }
        }
    } else {
        match gateway.money_flows(&codes).await {
            Ok(batch) => {
                let now = chrono::Utc::now();
                for point in batch.records() {
                    if codes.contains(&point.code)
                        && point.source_at <= point.observed_at
                        && point.observed_at <= now
                        && now - point.source_at <= chrono::Duration::minutes(2)
                    {
                        overlay.insert(point.code.clone(), point.main_net / YUAN_PER_YI);
                    }
                }
            }
            Err(error) => log::warn!("[盘中监控] 本地资金流不可用: {error}"),
        }
    }
    if overlay.len() == codes.len() {
        if let Err(error) = mark_capability_success(Capability::MoneyFlow) {
            log::warn!("[盘中监控] 资金流健康状态写入失败: {error}");
        }
    } else {
        log::warn!(
            "[盘中监控] 资金流覆盖 {}/{}，缺失项跳过资金信号",
            overlay.len(),
            codes.len()
        );
    }
    overlay
}

/// MoneyFlows overlay 优先，其次 TopStock 的真实值；双缺失保持 None。
fn overlay_net_yi(
    overlay: &std::collections::HashMap<String, f64>,
    s: &stock_analysis::market_data::TopStock,
) -> Option<f64> {
    overlay.get(&s.code).copied().or(s.main_net_yi)
}

async fn load_scanner_targets<T, F>(load: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    // The synchronous watchlist path joins its metadata thread. Keep that
    // wait off the future shared by the news and DataMode loops.
    tokio::task::spawn_blocking(load)
        .await
        .map_err(|_| "Scanner 标的加载线程异常".to_string())?
}

#[cfg(test)]
mod scanner_target_loading_tests {
    use super::load_scanner_targets;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_scanner_target_load_does_not_block_other_joined_loops() {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (tick_tx, tick_rx) = tokio::sync::oneshot::channel();
        let loops = tokio::spawn(async move {
            tokio::join!(
                biased;
                load_scanner_targets(move || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Err::<(), _>("TEST_CODE_metadata_unavailable".to_string())
                }),
                async move { tick_tx.send(()).unwrap(); }
            )
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), entered_rx)
            .await
            .unwrap()
            .unwrap();
        let tick = tokio::time::timeout(std::time::Duration::from_secs(1), tick_rx).await;
        // Always release and join the test worker, including the failing predecessor.
        release_tx.send(()).unwrap();
        let (targets, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), loops)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(targets, Err("TEST_CODE_metadata_unavailable".to_string()));
        tick.expect("other joined loops must progress while targets are blocked")
            .unwrap();
    }

    #[tokio::test]
    async fn scanner_target_load_keeps_source_failure_and_reports_worker_panic() {
        assert_eq!(
            load_scanner_targets(|| Err::<(), _>("TEST_CODE_source_failure".to_string())).await,
            Err("TEST_CODE_source_failure".to_string())
        );
        let error = load_scanner_targets(|| -> Result<(), String> {
            panic!("TEST_CODE_target_worker_panic")
        })
        .await
        .unwrap_err();
        assert!(error.contains("Scanner 标的加载线程异常"));
    }
}

async fn monitor_loop(paper_scans: &PaperScanSession) {
    // 全天候循环：非交易日等待，交易日自动进入扫描

    // BR-211: legacy paper_engine::run_once lacks the BR-201 committed
    // Admission and BR-205 source-backed price-limit state. Keep it out of the
    // recurring production loop and make the unavailable capability visible
    // once per process instead of retrying provider/order work every tick.
    log::warn!(
        "[paper_engine][BR-201][BR-205][BR-211] 四铁律虚拟盘退出已关闭: guarded owner/source-backed price limits unavailable; legacy provider/order calls=0"
    );

    // v16.3 legacy 4 模块说明；BR-211 已把 paper_engine 退出链从生产循环隔离。
    // - IntradayMonitor::tick  盘中: 每 30s 扫推送票池 + 4 步过滤 + 调 paper_trade::simulate
    // - evening_review       盘后: 15:30 整盘 Momentum 整盘扫 (Fix 5: 不限 1h 时间窗)
    // - paper_engine         disabled：在 BR-201/BR-205 受控 owner 可用前不读账本、不取价、不下单
    let intraday_loop = async {
        use chrono::Timelike;
        use stock_analysis::decision::intraday_monitor::{evening_review, IntradayMonitor};
        let monitor = IntradayMonitor;
        let mut last_paper_refresh = None;
        loop {
            // Existing Unit recovery/finalization is independent of market,
            // provider and Quiet/Halted source scheduling. Fresh acquisition
            // is checked only after actual saved readers by the P05 owner.
            if let Err(e) = push_templates::dispatch_auction_candidate_unit_tick(true).await {
                log::warn!("[P05 Unit] saved/current tick blocked: {e}");
            }
            // Recover the durable source-consumption seam even when market
            // data or account metrics cannot authorize another paper attempt.
            if let Err(error) =
                stock_analysis::decision::intraday_monitor::recover_saved_candidate_buys()
            {
                log::warn!("[intraday_monitor] saved paper candidate recovery blocked: {error}");
            }
            let mut banner = current_banner_for("v16.3 paper decision");
            if std::env::var_os(stock_analysis::trading::paper_ledger_runtime::BINDING_ENV)
                .is_some()
                && paper_refresh_due(
                    &mut last_paper_refresh,
                    chrono::Utc::now(),
                    banner.as_ref().is_some_and(|b| b.account_metrics_complete),
                )
            {
                if let Err(error) = refresh_banner_state().await {
                    log::warn!("[PaperLedger-account] session refresh failed: {error}");
                }
                banner = current_banner_for("paper session refresh");
            }
            let risk_context = banner.and_then(|banner| {
                match push_templates::paper_risk_context_from_banner(&banner) {
                    Ok(context) => Some(context),
                    Err(error) if std::env::var_os(stock_analysis::trading::paper_ledger_runtime::BINDING_ENV).is_some() => {
                        log::warn!("[PaperLedger-account] paper risk context unavailable: {error}");
                        None
                    }
                    Err(error) => match push_templates::snapshot_paper_risk_context_from_banner(&banner) {
                        Ok(context) => {
                            log::info!("[BR-151] SnapshotPaper 使用用户确认持仓进入虚拟盘引擎");
                            Some(context)
                        }
                        Err(snapshot_error) => {
                            log::error!(
                                "[v16.3][BR-134] paper risk context unavailable: {}; SnapshotPaper unavailable: {}",
                                error, snapshot_error
                            );
                            None
                        }
                    },
                }
            });
            if let Some(risk_context) = risk_context {
                match monitor.tick(risk_context) {
                    Ok(n) if n > 0 => {
                        log::info!("[v16.3] intraday_monitor tick: 消费 {} 条", n)
                    }
                    Ok(_) => log::debug!("[v16.3] intraday_monitor tick: 0 候选"),
                    Err(e) => log::warn!("[v16.3] intraday_monitor tick 失败: {}", e),
                }
                flush_paper_buy_notices().await;
                // BR-234: 虚拟仓卖出闭环 — 四大铁律 30s tick 评估
                // (paper_sell 内部含交易时段守卫/T+1 锁仓/当日一票一卖幂等)
                // v19 review (2026-08-12): 账本实质错误 — 成本为全部历史买入混合摊薄
                // (Σamt/Σqty), T+1 用 MIN(ts) 最早买入日, 无批次账本; 生产 100 笔虚拟
                // 卖出含 3 笔收益率 >100% (最高 +22751% 为买价记录错误), 11 笔当日
                // 买入即卖, 7 笔买入后 60s 内卖出。暂停投递直到批次账本重建。
                if !paper_sell_paused("盘中") {
                    match paper_scans
                        .scan(PaperScanPhase::Intraday, risk_context)
                        .await
                    {
                        Ok(sold) if !sold.is_empty() => {
                            for result in &sold {
                                if paper_scans.is_cancelled() {
                                    log_completed_paper_sales(&sold);
                                    break;
                                }
                                let outcome = push_templates::dispatch_paper_sell_counted(
                                    chrono::Local::now().date_naive(),
                                    &result.name,
                                    &result.code,
                                    result.quantity,
                                    result.price,
                                    result.return_rate_pct,
                                    &result.reason,
                                )
                                .await;
                                if !outcome.is_pushed() {
                                    log::warn!(
                                        "[paper_sell] {} 推送未投递: {:?}",
                                        result.code,
                                        outcome
                                    );
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            log_completed_paper_sales(&e.sold);
                            log::warn!("[paper_sell] 盘中扫描失败: {}", e);
                        }
                    }
                }
            }
            // 任务#3: 每日 15:10 快照过期检查（收盘后用户应上传当日快照）
            let now = chrono::Local::now();
            // A paper close is independent of the real-account holding
            // valuation. Retry incomplete coverage; the ledger's date key
            // and CAS make a completed close stable across process restarts.
            if std::env::var_os(stock_analysis::trading::paper_ledger_runtime::BINDING_ENV)
                .is_some()
                && calendar::is_trading_day(now.date_naive())
                && now.time()
                    >= chrono::NaiveTime::from_hms_opt(15, 35, 0).expect("valid paper close window")
            {
                static PAPER_CLOSE_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                    std::sync::Mutex::new(None);
                let today = now.date_naive();
                let already = *PAPER_CLOSE_LAST
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    == Some(today);
                if !already {
                    match tokio::task::spawn_blocking(move || {
                        stock_analysis::trading::paper_ledger_runtime::settle_closing_valuation(
                            today,
                        )
                    })
                    .await
                    {
                        Ok(Ok(receipt)) => {
                            *PAPER_CLOSE_LAST
                                .lock()
                                .unwrap_or_else(|error| error.into_inner()) = Some(today);
                            log::info!("[PaperLedger-account] paper close confirmed date={today} inserted={}", receipt.is_some());
                        }
                        Ok(Err(error)) => log::warn!(
                            "[PaperLedger-account] paper close unavailable date={today}: {error}"
                        ),
                        Err(error) => log::warn!(
                            "[PaperLedger-account] paper close worker failed date={today}: {error}"
                        ),
                    }
                }
            }
            match attribution_epoch_runtime::shanghai_attribution_epoch_time(chrono::Utc::now()) {
                Ok(attribution_epoch_now)
                    if attribution_epoch_runtime::attribution_epoch_window_open(
                        &attribution_epoch_now,
                    ) =>
                {
                    match attribution_epoch_runtime::run_attribution_epoch_tick(
                        stock_analysis::database::DatabaseManager::get(),
                        attribution_epoch_now,
                    ) {
                        attribution_epoch_runtime::AttributionEpochTickOutcome::Activated(
                            receipt,
                        ) => {
                            log::info!(
                                "[attribution-epoch] activated epoch_id={}",
                                receipt.epoch_id
                            );
                        }
                        attribution_epoch_runtime::AttributionEpochTickOutcome::Verified(
                            receipt,
                        ) => {
                            log::debug!(
                                "[attribution-epoch] verified epoch_id={}",
                                receipt.epoch_id
                            );
                        }
                        attribution_epoch_runtime::AttributionEpochTickOutcome::Unavailable {
                            code,
                            retryable,
                        } => {
                            log::warn!(
                                "[attribution-epoch] unavailable code={code} retryable={retryable}"
                            );
                        }
                        attribution_epoch_runtime::AttributionEpochTickOutcome::FailedIntegrity {
                            code,
                        } => {
                            log::error!("[attribution-epoch] failed_integrity code={code}");
                        }
                        attribution_epoch_runtime::AttributionEpochTickOutcome::OutsideWindow => {}
                    }
                }
                Ok(_) => {}
                Err(code) => log::error!("[attribution-epoch] failed_integrity code={code}"),
            }
            if now.hour() == 15 && (10..=13).contains(&now.minute()) {
                check_snapshot_staleness_and_notify().await;
            }
            // 15:30 整盘扫 (R5) — evening_review 内部有当日防重入 (review fix Issue #7)
            // R5 盘后整盘扫（evening_review）依赖 BR-134 完整指标，而该指标要等
            // 当日收盘 Mark（实际 21:30 后）。原挂在 15:30 单分钟，每天必然缺上下文
            // （2026-11-18 15:30:16 实据）。改为 15:35 起轮询；evening_review 自带
            // 当日防重入（EVENING_LAST_RUN），成功一次后本块只剩极轻的早退。
            if now.time() >= chrono::NaiveTime::from_hms_opt(15, 35, 0).unwrap() {
                let today = now.date_naive();
                // 2026-11-19 实测：≥15:35 轮询时，banner 可能仍带着上一交易日的
                // 完整估值（11-18 Mark），导致 R5 用隔日账户事实空跑并置防重入。
                // 要求 account_fact.effective_at 的日期等于今天才执行。
                let context_is_today = current_banner_for("evening_review")
                    .and_then(|banner| {
                        banner
                            .account_fact
                            .as_ref()
                            .map(|fact| fact.effective_at.date_naive() == today)
                    })
                    .unwrap_or(false);
                match risk_context {
                    Some(risk_context) if context_is_today => {
                        if let Err(e) = evening_review(today, risk_context) {
                            log::warn!("[evening_review] 失败: {}", e);
                        }
                        flush_paper_buy_notices().await;
                    }
                    _ => log::debug!(
                        "[evening_review][BR-134] 等待当日收盘估值就绪 date={today}"
                    ),
                }
            }
            // BR-234: 盘后卖出评估必须晚于当日收盘 Mark。原实现挂在 15:30 单分钟，
            // 早于自身依赖的 15:35 收盘估值（实际还依赖日线落库，常在 21:30 之后），
            // 每天必然错过（2026-11-18 15:30:16 实据）。改为 15:35 起轮询：
            // 收盘 Mark 与 BR-134 指标都就绪才扫，扫成功（含零触发）才记当日完成。
            // 2026-11-19 审查：盘后以收盘价成交的卖单，会在执行层 `fresh()` 的
            // 300s 报价时效门被拒（quote observed_at 固定 15:00，真实扫描最早 21:30）。
            // 在“盘后决策 → 下一交易时段按可成交价执行”的待执行意图合同落地前，
            // 盘后卖出默认关闭，避免把“全部失败”误记为“无触发已完成”；
            // 盘中扫描仍正常执行卖出。需要临时启用时显式 PAPER_POST_CLOSE_SELL=1。
            let post_close_sell_enabled = std::env::var("PAPER_POST_CLOSE_SELL")
                .map(|value| value == "1")
                .unwrap_or(false);
            if post_close_sell_enabled
                && std::env::var_os(stock_analysis::trading::paper_ledger_runtime::BINDING_ENV)
                    .is_some()
                && calendar::is_trading_day(now.date_naive())
                && now.time() >= chrono::NaiveTime::from_hms_opt(15, 35, 0).unwrap()
            {
                static POST_CLOSE_SELL_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                    std::sync::Mutex::new(None);
                let today = now.date_naive();
                let already = *POST_CLOSE_SELL_LAST
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    == Some(today);
                if !already && !paper_sell_paused("盘后") {
                    let context =
                        current_banner_for("paper post-close sell").and_then(|banner| {
                            push_templates::paper_risk_context_from_banner(&banner).ok()
                        });
                    match context {
                        Some(risk_context) => {
                            match paper_scans
                                .scan(PaperScanPhase::PostClose, risk_context)
                                .await
                            {
                                Ok(sold) => {
                                    *POST_CLOSE_SELL_LAST
                                        .lock()
                                        .unwrap_or_else(|error| error.into_inner()) =
                                        Some(today);
                                    if sold.is_empty() {
                                        log::info!(
                                            "[paper_sell] 盘后扫描完成 date={today} 无触发"
                                        );
                                    }
                                    for result in &sold {
                                        if paper_scans.is_cancelled() {
                                            log_completed_paper_sales(&sold);
                                            break;
                                        }
                                        let outcome =
                                            push_templates::dispatch_paper_sell_counted(
                                                chrono::Local::now().date_naive(),
                                                &result.name,
                                                &result.code,
                                                result.quantity,
                                                result.price,
                                                result.return_rate_pct,
                                                &result.reason,
                                            )
                                            .await;
                                        if !outcome.is_pushed() {
                                            log::warn!(
                                                "[paper_sell] {} 推送未投递: {:?}",
                                                result.code,
                                                outcome
                                            );
                                        }
                                    }
                                }
                                Err(e) => {
                                    log_completed_paper_sales(&e.sold);
                                    let not_ready = e.detail.contains("lacks exact price_date")
                                        || e.detail.contains("missing mark")
                                        || e.detail.contains("missing in closing quotes");
                                    if not_ready {
                                        log::debug!(
                                            "[paper_sell] 盘后等待收盘 Mark 就绪 date={today}: {}",
                                            e
                                        );
                                    } else {
                                        log::warn!(
                                            "[paper_sell] 盘后扫描失败 date={today}: {}",
                                            e
                                        );
                                    }
                                }
                            }
                        }
                        None => log::debug!(
                            "[paper_sell] 盘后等待 BR-134 完整指标 date={today}"
                        ),
                    }
                }
            }
            // 2026-08-07 用户决策: 新闻收集 + AI 链分析每日推送 (盘后)。
            // 15:30-15:34 窗口: 当日涨停池 + 当日快讯 → LLM 产业链报告 → 推送。
            // 与 15:10 断点 A 落库 (chain_daily, 不推送) 互补: 15:10 只写库,
            // 15:30 出报告推用户。发送前写持久 attempt；状态不明须人工裁定。
            let chain_now = chrono::Local::now().naive_local();
            let chain_today = chain_now.date();
            if calendar::is_trading_day(chain_today)
                && ChainPhase::Postclose.starts_in_window(chain_today, chain_now)
            {
                let today = chain_today;
                match run_scheduled_chain_analysis(
                    &ChainScheduleStore::production(),
                    ChainPhase::Postclose,
                    today,
                )
                .await
                {
                    Ok(ChainScheduleOutcome::WeakAccepted) => log::info!(
                        "[产业链][盘后15:30] 新闻+AI 链分析完成，飞书弱接受 (date={})",
                        today
                    ),
                    Ok(ChainScheduleOutcome::AlreadyClosed) => {}
                    Ok(ChainScheduleOutcome::NeedsReview) => log::warn!(
                        "[产业链][盘后15:30] 发送状态不明，停止自动重发，需人工核对 (date={})",
                        today
                    ),
                    Err(error) => {
                        log::error!("[产业链][盘后15:30] 链分析未完成，请核对发送状态: {error}");
                    }
                }
            }
            if calendar::is_trading_day(chain_today) {
                match ChainScheduleStore::production().record_missed_window(
                    ChainPhase::Postclose,
                    chain_today,
                    chrono::Local::now().fixed_offset(),
                ) {
                    Ok(Some(miss)) => log::warn!(
                        "[产业链][盘后15:30] 发送窗口已错过且无渠道弱接受，停止自动补发 date={} detected_at={} latest_attempt={:?} latest_state={:?}",
                        chain_today, miss.detected_at, miss.latest_attempt_no, miss.latest_state
                    ),
                    Ok(None) => {},
                    Err(error) => log::error!(
                        "[产业链][盘后15:30] 错过窗口记录失败 date={}: {error}", chain_today
                    ),
                }
            }
            // 2026-10-15 用户决策 B: 每日选股/候选清单 → 飞书。
            // 2026-10-16 修: 原窗口 9:16-9:30 走 RealtimeQuotes (竞价期间
            // source_at=absent → no_verified_batch 结构性失败, 放宽 5 秒门无效)。
            // 改走 op 61 CurrentAuctionObservations stage=Final (用户指出的竞价
            // 数据入口): 竞价结束 9:25 后终态批次稳定可得 (probe 实测 ADMITTED),
            // 窗口顺延至 9:25-9:35; chain_daily 仍为昨日落库的最新主线。
            // static 日期去重; 失败保留重试资格 (下一 tick 重试, 窗口内)。
            if calendar::is_trading_day(chain_today)
                && chain_now.time()
                    >= chrono::NaiveTime::from_hms_opt(9, 25, 0)
                        .expect("valid daily candidate window")
                && chain_now.time()
                    < chrono::NaiveTime::from_hms_opt(9, 35, 0)
                        .expect("valid daily candidate window")
            {
                static DAILY_CANDIDATE_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                    std::sync::Mutex::new(None);
                let already = DAILY_CANDIDATE_LAST
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .map(|d| d == chain_today)
                    .unwrap_or(false);
                if !already {
                    match push_templates::dispatch_daily_candidate_board_to_feishu().await {
                        Ok(true) => {
                            *DAILY_CANDIDATE_LAST.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(chain_today);
                            log::info!("[每日候选] 候选清单已推送 date={chain_today}");
                        }
                        Ok(false) => log::warn!(
                            "[每日候选] 候选清单未推送 (空表或投递失败), 保留重试 date={chain_today}"
                        ),
                        Err(error) => log::warn!(
                            "[每日候选] 候选台装配失败, 保留重试 date={chain_today}: {error}"
                        ),
                    }
                }
            }
            // Compare policies after the legacy send and missed-window paths.
            let postclose_shadow_at =
                chrono::Utc::now().with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap());
            let postclose_shadow_now = postclose_shadow_at.naive_local();
            if postclose_shadow_now.time() >= chrono::NaiveTime::from_hms_opt(15, 29, 0).unwrap()
                && postclose_shadow_now.time() < chrono::NaiveTime::from_hms_opt(15, 36, 0).unwrap()
            {
                match observe_chain_post_close_shadow(
                    &ChainScheduleStore::production(),
                    postclose_shadow_at.clone(),
                    calendar::is_trading_day(postclose_shadow_now.date()),
                ) {
                    Ok(shadow) => log::info!(
                        "[chain-postclose-shadow] date={} observed_at={} old_occurrence={} new_occurrence={:?} old_status={:?} new_status={} new_reason={} old_window_open={} new_window_open={} old_due={} new_due={} old_miss_due={} new_miss_due={} old_miss_recorded={} old_closed={} new_closed={} diff={} foundation_persisted=false",
                        shadow.calendar_date,
                        shadow.observed_at,
                        shadow.legacy_occurrence_key,
                        shadow.foundation_occurrence_id,
                        shadow.legacy_status,
                        shadow.foundation_status,
                        shadow.foundation_reason,
                        shadow.legacy_window_open,
                        shadow.foundation_window_open,
                        shadow.legacy_due,
                        shadow.foundation_due,
                        shadow.legacy_miss_due,
                        shadow.foundation_miss_due,
                        shadow.legacy_miss_recorded,
                        shadow.legacy_closed,
                        shadow.foundation_closed,
                        shadow.has_decision_diff(),
                    ),
                    Err(error) => log::warn!(
                        "[chain-postclose-shadow] read-only comparison unavailable date={} observed_at={}: {error:#}",
                        postclose_shadow_now.date(),
                        postclose_shadow_at,
                    ),
                }
            }
            // Fix 4 (review): PerformanceEngine 15:05 cron 接入 (写 paper_performance_snapshot)
            // 用 OnceLock<NaiveDate> 防当日重复, 失败可重试
            // v17.4 §5.2 (BR-083): 13:00 午盘虚拟仓快照 (AC38) — 当日一次, 13:00-13:05 首个 tick 触发
            if now.hour() == 13 && now.minute() < 5 {
                static NOON_SNAP_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                    std::sync::Mutex::new(None);
                let today = now.date_naive();
                let already = NOON_SNAP_LAST
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .map(|d| d == today)
                    .unwrap_or(false);
                if !already {
                    let date_str = today.format("%Y-%m-%d").to_string();
                    let outcome = push_templates::dispatch_paper_review_noon(&date_str).await;
                    log::info!(
                        "[v17.4 §5.2] 13:00 虚拟仓午盘快照: status={} outcome={:?}",
                        outcome.status_label(),
                        outcome
                    );
                    if noon_paper_review_is_complete(&outcome) {
                        *NOON_SNAP_LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(today);
                    }
                }
            }
            if now.hour() == 15 && now.minute() == 5 {
                use stock_analysis::performance::PerformanceEngine;
                static PERF_LAST_RUN: std::sync::Mutex<Option<chrono::NaiveDate>> =
                    std::sync::Mutex::new(None);
                let today = now.date_naive();
                let already_run = PERF_LAST_RUN
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .map(|d| d == today)
                    .unwrap_or(false);
                if !already_run {
                    if let Ok(snap) = PerformanceEngine::daily_settlement() {
                        let win_rate = snap
                            .win_rate
                            .map(|value| format!("{value:.2}"))
                            .unwrap_or_else(|| "暂无".to_string());
                        let sharpe = snap
                            .sharpe_ratio
                            .map(|value| format!("{value:.2}"))
                            .unwrap_or_else(|| "暂无".to_string());
                        log::info!(
                            "[v16.4] PerformanceEngine 15:05 跑完: total_pnl={} win_rate={} sharpe={}",
                            snap.total_pnl,
                            win_rate,
                            sharpe
                        );
                        *PERF_LAST_RUN.lock().unwrap_or_else(|e| e.into_inner()) = Some(today);
                    } else {
                        log::warn!(
                            "[v16.4] PerformanceEngine.daily_settlement 失败 (允许 30s 后重试)"
                        );
                    }
                }
            }
            // 2026-12-11: 周五收盘虚拟盘周报。必须等 15:35 的 paper close 结算出
            // 当日收盘权益后再读；15:40 后全天可重试，成功才写归档 marker。
            if (now.hour() > 15 || (now.hour() == 15 && now.minute() >= 40))
                && chrono::Datelike::weekday(&now) == chrono::Weekday::Fri
                && calendar::is_trading_day(now.date_naive())
            {
                let date_text = now.date_naive().format("%Y-%m-%d").to_string();
                let archive = std::path::Path::new("data/perf_log")
                    .join(format!("{date_text}_paper_weekly.txt"));
                if !archive.exists() {
                    if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                        match stock_analysis::monitor::weekly_paper_report::render(&db, &date_text) {
                            Ok(text) => {
                                if crate::notify::push_wechat(&text).await {
                                    if let Some(parent) = archive.parent() {
                                        let _ = std::fs::create_dir_all(parent);
                                    }
                                    match std::fs::write(&archive, &text) {
                                        Ok(()) => log::info!(
                                            "[虚拟盘周报] {date_text} 已推送并归档 {} 字",
                                            text.chars().count()
                                        ),
                                        Err(error) => log::warn!(
                                            "[虚拟盘周报] 推送成功但归档失败（可能重推）: {error}"
                                        ),
                                    }
                                } else {
                                    log::warn!("[虚拟盘周报] 推送失败，当日剩余时间重试");
                                }
                            }
                            Err(error) => log::warn!(
                                "[虚拟盘周报] 生成失败 date={date_text}: {error}"
                            ),
                        }
                    }
                }
            }
            // Attribution Research Loop (2026-08-20 spec §4.6): 15:05 归因闭环。
            // 与 PerformanceEngine 同点运行, 当日一次, 失败出声。
            // 重试窗口 15:05-15:20: 失败后每个 tick 重试直到成功 (2026-08-22 实测
            // 15:05 失败后 minute==5 条件永不再真 → 当天归因永久缺失的 bug)。
            // 计算前只读检查当日 durable claim，避免重启后重算已投递或状态不明的报告。
            // 首次无 claim 时，先冻结不可逆 DB 准备边界，再冻结精确摘要和报告 revision。
            // 仅冻结成功且再次确认无 claim 时，才可重试通知准备失败。
            if now.hour() == 15 && (5..=20).contains(&now.minute()) {
                use stock_analysis::performance::attribution::{
                    compute_epoch_daily, compute_epoch_window, persist_epoch_daily,
                    AttributionEpochRuntimeError,
                };
                use stock_analysis::performance::report::{
                    native_daily_observation_is_permitted, render_effective_daily_details,
                    render_full_markdown_with_details, render_native_daily_account_observation,
                    render_summary_with_details,
                };
                static ATTRIBUTION_LAST_RUN: std::sync::Mutex<Option<chrono::NaiveDate>> =
                    std::sync::Mutex::new(None);
                let today = now.date_naive();
                let already_run = ATTRIBUTION_LAST_RUN
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .map(|d| d == today)
                    .unwrap_or(false);
                let should_prepare = if already_run {
                    false
                } else {
                    let occurrence_identity = format!("attribution-daily:{today}");
                    match classify_attribution_daily_preflight(
                        crate::durable_delivery_runtime::inspect_business_date_once_claim(
                            today,
                            stock_analysis::durable_delivery::PushKind::AttributionDaily,
                            stock_analysis::durable_delivery::DeliverySubKind::None,
                            "GLOBAL",
                            &occurrence_identity,
                        )
                        .await,
                    ) {
                        AttributionDailyPreflight::Prepare => true,
                        AttributionDailyPreflight::ExistingClaim {
                            decision_identity,
                            state,
                        } => {
                            log::info!(
                                "[attribution] 当日 durable claim 已存在，跳过重算/重复准备: decision={decision_identity} state={state:?}"
                            );
                            *ATTRIBUTION_LAST_RUN
                                .lock()
                                .unwrap_or_else(|error| error.into_inner()) = Some(today);
                            false
                        }
                        AttributionDailyPreflight::Unavailable(error) => {
                            log::error!(
                                "[attribution] durable claim 只读检查失败，跳过本 tick: {error}"
                            );
                            false
                        }
                    }
                };
                if should_prepare {
                    use crate::attribution_daily_intent::{
                        AttributionDailyIntentStore, FreezeError, PreparedAttributionDaily,
                    };
                    let store =
                        AttributionDailyIntentStore::new(std::path::Path::new("data/attribution"));
                    type AttributionPreparation =
                        Result<PreparedAttributionDaily, FreezeError<AttributionEpochRuntimeError>>;
                    match store.load_or_freeze(today, |store| -> AttributionPreparation {
                        let database = stock_analysis::database::DatabaseManager::get();
                        if std::env::var_os(
                            stock_analysis::trading::paper_ledger_runtime::BINDING_ENV,
                        )
                        .is_some()
                        {
                            let map_effective =
                                |detail: String| AttributionEpochRuntimeError::Unavailable {
                                    reason_code: "effective_attribution_unavailable",
                                    retryable: false,
                                    detail,
                                };
                            let binding =
                                stock_analysis::trading::paper_ledger_runtime::active_binding()
                                    .map_err(map_effective)
                                    .map_err(FreezeError::Prepare)?;
                            store
                                .reserve_before_commit(today)
                                .map_err(FreezeError::Storage)?;
                            let invoked_at = chrono::Utc::now().with_timezone(
                                &chrono::FixedOffset::east_opt(8 * 3600).unwrap(),
                            );
                            let effective = stock_analysis::performance::attribution_replay::commit_effective_window(
                                database, binding.clone(), today, 30, invoked_at,
                            );
                            let (summary, md) = match effective {
                                Ok((prepared, _receipt)) => render_effective_daily_details(
                                    database, prepared.report(), invoked_at,
                                ).map_err(map_effective).map_err(FreezeError::Prepare)?,
                                Err(error) if native_daily_observation_is_permitted(&error) => {
                                    // A known missing strategy-sample join does not invalidate
                                    // the separately verified native account. Freeze only an
                                    // explicit account observation; never claim strategy success,
                                    // mutate the old epoch or substitute old-account losses.
                                    render_native_daily_account_observation(
                                        database, &binding, today, invoked_at,
                                    ).map_err(map_effective).map_err(FreezeError::Prepare)?
                                }
                                Err(error) => {
                                    use stock_analysis::performance::attribution_replay::ReplayErrorClass;
                                    let error = match error.class() {
                                        ReplayErrorClass::FailedIntegrity => AttributionEpochRuntimeError::FailedIntegrity {
                                            reason_code: error.code(), detail: error.to_string(),
                                        },
                                        ReplayErrorClass::Unavailable | ReplayErrorClass::Storage => AttributionEpochRuntimeError::Unavailable {
                                            reason_code: error.code(), retryable: error.retryable(), detail: error.to_string(),
                                        },
                                    };
                                    return Err(FreezeError::Prepare(error));
                                }
                            };
                            let report_revision_path =
                                stock_analysis::performance::report::persist_report_revision(
                                    std::path::Path::new("data/attribution"),
                                    today,
                                    md.as_bytes(),
                                )
                            .map_err(map_effective)
                            .map_err(FreezeError::Prepare)?;
                            return Ok(PreparedAttributionDaily {
                                summary,
                                report_revision_path,
                            });
                        }
                        // 收盘后 RealtimeQuotes 五秒新鲜度门必挂 (BR-217/218,
                        // 9/1+9/2 归因两次实锤) → 改用 HistoricalDailyBars 收盘价
                        // (tdx-smart, 与 attribution_backfill 工具同源, 无新鲜度门);
                        // bar 缺失返回 Err → 在尚无不可逆写入时允许窗口内重试。
                        let prices = market_data::fetch_attribution_close_prices(today)
                            .map_err(|detail| AttributionEpochRuntimeError::Unavailable {
                                reason_code: "attribution_market_prices_unavailable",
                                retryable: true,
                                detail,
                            })
                            .map_err(FreezeError::Prepare)?;
                        let daily = compute_epoch_daily(database, today, &prices)
                            .map_err(FreezeError::Prepare)?;
                        let window = compute_epoch_window(database, today, 30, &prices)
                            .map_err(FreezeError::Prepare)?;
                        store
                            .reserve_before_commit(today)
                            .map_err(FreezeError::Storage)?;
                        persist_epoch_daily(database, &daily).map_err(FreezeError::Prepare)?;
                        let md = render_full_markdown_with_details(
                            daily.daily(), window.window(), daily.details(),
                        );
                        let report_revision_path =
                            stock_analysis::performance::report::persist_report_revision(
                                std::path::Path::new("data/attribution"),
                                today,
                                md.as_bytes(),
                            )
                        .map_err(|error| {
                            AttributionEpochRuntimeError::Unavailable {
                                reason_code: "attribution_report_storage_unavailable",
                                retryable: true,
                                detail: format!("write attribution md: {error}"),
                            }
                        })
                        .map_err(FreezeError::Prepare)?;
                        Ok(PreparedAttributionDaily {
                            summary: render_summary_with_details(
                                daily.daily(), window.window(), daily.details(),
                            ),
                            report_revision_path,
                        })
                    }) {
                        Ok(frozen) => {
                            let text = frozen.summary();
                            log::info!(
                                "[attribution] 使用冻结报告准备: revision={} summary_bytes={}",
                                frozen.report_revision_file(),
                                text.len(),
                            );
                            let attempt_ordinal = match store.reserve_dispatch_attempt(today, &frozen) {
                                Ok(ordinal) => Some(ordinal),
                                Err(error) => {
                                    log::error!("[attribution] 持久发送尝试记录失败，封日待核对: {error}");
                                    *ATTRIBUTION_LAST_RUN
                                        .lock()
                                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(today);
                                    None
                                }
                            };
                            if let Some(attempt_ordinal) = attempt_ordinal {
                            // 继续使用原 counted 物理投递 owner。sink 失败由 durable
                            // claim 对账；Unknown 留待人工裁定。无 claim 的前置失败仅
                            // 复用本次冻结的摘要，绝不重新计算行情或改写报告 revision。
                            let outcome =
                                match push_templates::build_attribution_daily_counted_binding(
                                    today, text,
                                )
                                .and_then(|binding| {
                                    crate::presentation_registry::acquire_token(
                                        "A-12-attribution-daily",
                                        PushKind::AttributionDaily,
                                        "attribution_daily_dispatcher",
                                        "render_attribution_daily",
                                    )
                                    .map(|token| (token, binding))
                                }) {
                                    Ok((token, binding)) => {
                                        crate::notify::push_counted_with_binding(
                                            token, text, None, binding,
                                        )
                                        .await
                                    }
                                    Err(reason) => {
                                        log::error!("[attribution][BR-192][BR-196] counted 准备失败: {reason}");
                                        crate::notify::PushOutcome::Denied(reason)
                                    }
                                };
                            log::info!("[attribution] 15:05 归因推送完成: {:?}", outcome);
                            let occurrence_identity = format!("attribution-daily:{today}");
                            let postflight = classify_attribution_daily_preflight(
                                crate::durable_delivery_runtime::inspect_business_date_once_claim(
                                    today,
                                    stock_analysis::durable_delivery::PushKind::AttributionDaily,
                                    stock_analysis::durable_delivery::DeliverySubKind::None,
                                    "GLOBAL",
                                    &occurrence_identity,
                                )
                                .await,
                            );
                            let may_retry =
                                attribution_daily_may_retry_frozen(&outcome, &postflight);
                            match postflight {
                                AttributionDailyPreflight::Prepare if may_retry => {
                                    // prepare() persists the exact claim before any sink call.
                                    // No claim after this failure proves there was no physical
                                    // attempt; persist authorization before another tick may
                                    // reuse the frozen summary, including after a restart.
                                    match store.authorize_no_claim_retry(
                                        today,
                                        &frozen,
                                        attempt_ordinal,
                                    ) {
                                        Ok(()) => log::warn!(
                                            "[attribution] 无 durable claim/物理尝试，已持久授权下个 tick 复用冻结摘要"
                                        ),
                                        Err(error) => {
                                            log::error!(
                                                "[attribution] 无 claim 重试授权落盘失败，封日待核对: {error}"
                                            );
                                            *ATTRIBUTION_LAST_RUN
                                                .lock()
                                                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(today);
                                        }
                                    }
                                }
                                AttributionDailyPreflight::Prepare => {
                                    log::error!(
                                        "[attribution] 推送结果与缺失 durable claim 不一致，封日待核对"
                                    );
                                    *ATTRIBUTION_LAST_RUN
                                        .lock()
                                        .unwrap_or_else(|error| error.into_inner()) = Some(today);
                                }
                                AttributionDailyPreflight::ExistingClaim {
                                    decision_identity,
                                    state,
                                } => {
                                    log::info!(
                                        "[attribution] durable claim 已接管后续处理: decision={decision_identity} state={state:?}"
                                    );
                                    *ATTRIBUTION_LAST_RUN
                                        .lock()
                                        .unwrap_or_else(|error| error.into_inner()) = Some(today);
                                }
                                AttributionDailyPreflight::Unavailable(error) => {
                                    log::error!(
                                        "[attribution] 推送后 claim 检查失败，封日待核对: {error}"
                                    );
                                    *ATTRIBUTION_LAST_RUN
                                        .lock()
                                        .unwrap_or_else(|error| error.into_inner()) = Some(today);
                                }
                            }
                            }
                        }
                        Err(FreezeError::Prepare(AttributionEpochRuntimeError::Unavailable {
                            reason_code,
                            retryable,
                            detail,
                        })) => {
                            log::warn!(
                                "[attribution] 15:05 归因 unavailable code={reason_code} retryable={retryable} (仅未进入持久准备边界可重试): {detail}"
                            );
                        }
                        Err(FreezeError::Prepare(AttributionEpochRuntimeError::FailedIntegrity {
                            reason_code,
                            detail,
                        })) => {
                            log::error!(
                                "[attribution] 15:05 归因 failed_integrity code={reason_code} (后续由持久准备标记决定是否可重试): {detail}"
                            );
                        }
                        Err(FreezeError::Storage(error)) => {
                            log::error!("[attribution] 冻结报告准备失败，封日待核对: {error}");
                            *ATTRIBUTION_LAST_RUN
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(today);
                        }
                    }
                }
            }
            // G5b 只在阻塞线程扫描已有 journal。扫描未完成或失败时，
            // 当前 tick 继续运行其他 monitor 工作，但不建立新 LLM attempt。
            static G5B_ARCHIVE_RECOVERY: std::sync::Mutex<G5bArchiveRecoveryState> =
                std::sync::Mutex::new(G5bArchiveRecoveryState::new());
            let recovery_now = now.naive_local();
            let finished_recovery = {
                let mut state = G5B_ARCHIVE_RECOVERY
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.task.as_ref().is_some_and(|task| task.is_finished()) {
                    state.task.take()
                } else {
                    None
                }
            };
            if let Some(task) = finished_recovery {
                match task.await {
                    Ok(Ok(G5bRecoveryTaskOutput::Discovered(dates))) => {
                        let count = dates.len();
                        G5B_ARCHIVE_RECOVERY
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .discovered_dates(dates);
                        log::info!("[g5b] 已发现 {count} 个历史归档日期; 每批最多恢复 {G5B_RECOVERY_BATCH_DATES} 日");
                    }
                    Ok(Ok(G5bRecoveryTaskOutput::Recovered(report))) => {
                        let mut state = G5B_ARCHIVE_RECOVERY
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        state.finish_batch(&report, recovery_now);
                        let remaining = state.remaining_dates.len();
                        if report.failures.is_empty() {
                            log::info!(
                                "[g5b] 已有结果归档批次: 新增 {}, 已存在 {}, attempt-only {}, 待处理日期 {} (不自动 counted)",
                                report.appended,
                                report.already_present,
                                report.completion_unproven,
                                remaining
                            );
                        } else {
                            let examples = report
                                .failures
                                .iter()
                                .take(3)
                                .map(|(date, error)| format!("{date}: {error}"))
                                .collect::<Vec<_>>()
                                .join("; ");
                            log::error!(
                                "[g5b] 已有结果归档部分失败: 新增 {}, 失败日期 {} (五分钟后仅重试失败日期; 不自动 counted): {}",
                                report.appended,
                                report.failures.len(),
                                examples
                            );
                        }
                    }
                    Ok(Err(error)) => {
                        G5B_ARCHIVE_RECOVERY
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .fail(recovery_now);
                        log::error!("[g5b] 已有结果归档扫描失败, 五分钟后重试; 不开始新 LLM attempt: {error}");
                    }
                    Err(error) => {
                        G5B_ARCHIVE_RECOVERY
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .fail(recovery_now);
                        log::error!("[g5b] 已有结果归档线程失败, 五分钟后重试; 不开始新 LLM attempt: {error}");
                    }
                }
            }
            let recovery_ready = {
                let mut state = G5B_ARCHIVE_RECOVERY
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.retry_due(recovery_now) {
                    state.last_attempt = Some(recovery_now);
                    state.pending = false;
                    state.task = Some(if state.discovered {
                        let dates = state.take_batch();
                        tokio::task::spawn_blocking(move || {
                            stock_analysis::monitor::attribution_deep::DeepAttributionJournal::production()
                                .recover_frozen_archives_for_dates(dates)
                                .map(G5bRecoveryTaskOutput::Recovered)
                        })
                    } else {
                        tokio::task::spawn_blocking(move || {
                            stock_analysis::monitor::attribution_deep::DeepAttributionJournal::production()
                                .existing_recovery_dates(recovery_now)
                                .map(G5bRecoveryTaskOutput::Discovered)
                        })
                    });
                }
                state.fresh_allowed()
            };
            // G5b v2 current-day work follows historical archive observation.
            // Fresh model attempts retain the 15:05–15:20 window. Stored exact
            // handoff recovery is independent of provider availability/time.
            let fresh_window = recovery_ready && g5b_should_analyze(now.naive_local(), 1);
            match g5b_v2::run_tick(now.date_naive(), fresh_window).await {
                Ok(true) => {
                    g5b_no_provider_backoff().await;
                    continue;
                }
                Ok(false) => {}
                Err(error) => log::error!(
                    "[g5b] v2 local evidence unavailable, this tick fail closed: {error}"
                ),
            }
            // BR-226: 持仓快照 24h 新鲜度 — 收盘后主动预警。
            // 快照 effective_at 超过 6h (即非今日导入) → 次日 9:20 竞价时必过期
            // (age > 24h), 公告受众将静默降级。2026-08-06 实证: 08-05 15:02 快照
            // 08-07 9:20 时 42h 过期。预警让用户在过期前完成导入 (数据仍由用户
            // 每日提供, 此处仅出声提醒, 不改变 BR-226 fail-closed 语义)。
            if now.hour() == 15 && now.minute() == 5 {
                use stock_analysis::database::user_position_snapshot::latest_user_position_snapshot;
                static SNAP_REMIND_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                    std::sync::Mutex::new(None);
                let today = now.date_naive();
                let already_reminded = SNAP_REMIND_LAST
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .map(|d| d == today)
                    .unwrap_or(false);
                if !already_reminded {
                    let reminder = match latest_user_position_snapshot() {
                        Ok(Some(snapshot)) if !snapshot.confirm_empty => {
                            let age_hours = chrono::Local::now()
                                .signed_duration_since(
                                    snapshot.effective_at.with_timezone(&chrono::Local),
                                )
                                .num_minutes() as f64
                                / 60.0;
                            (age_hours > 6.0).then(|| {
                                format!(
                                    "⚠️ 持仓快照 24h 新鲜度预警: effective_at={} 已 {:.0}h。\n请导入今日收盘后快照 (import_user_position_snapshot)，否则明日 09:20 竞价时公告受众将降级 (BR-226)。",
                                    snapshot.effective_at, age_hours
                                )
                            })
                        }
                        Ok(Some(_)) => None, // confirm_empty = 用户确认空仓, 合法状态
                        Ok(None) => Some(
                            "⚠️ 持仓快照从未导入 (BR-226): 公告受众当前无持仓证据，请运行 import_user_position_snapshot"
                                .to_string(),
                        ),
                        Err(error) => Some(format!(
                            "⚠️ 持仓快照读取失败 (BR-226): {error}"
                        )),
                    };
                    if let Some(text) = reminder {
                        log::warn!("[BR-226] {text}");
                        // 2026-09-20: I-01 升级 counted 持久投递 (MU-intraday-market)。
                        // 旧注释 "推送失败不重试 (次日再检)" 语义保真: binding
                        // retry_authorized=false, sink 失败只留审计不补发 (内容含
                        // age_hours, 补发即过时); 次日快照仍过期则再检。
                        let outcome = match push_templates::build_intraday_counted_binding(
                            today,
                            push_templates::IntradayProducer::SnapshotReminder,
                            &text,
                        )
                        .and_then(|binding| {
                            crate::presentation_registry::acquire_token(
                                "I-01-intraday-market",
                                PushKind::IntradayMarket,
                                "intraday_market_dispatcher",
                                "render_intraday_market",
                            )
                            .map(|token| (token, binding))
                        }) {
                            Ok((token, binding)) => {
                                crate::notify::push_counted_with_binding(
                                    token, &text, None, binding,
                                )
                                .await
                            }
                            Err(reason) => {
                                log::error!("[BR-226][BR-196] counted 准备失败: {reason}");
                                crate::notify::PushOutcome::Denied(reason)
                            }
                        };
                        log::info!(
                            "[BR-226] 持仓快照预警推送: outcome={:?} pushed={}",
                            outcome,
                            outcome.is_pushed()
                        );
                    } else {
                        log::info!("[BR-226] 持仓快照今日已更新, 无需预警");
                    }
                    // 每日一次, 尽力而为; 推送失败不重试 (次日再检)
                    *SNAP_REMIND_LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(today);
                }
            }
            // 断点 A (2026-08-06): 产业链分析接线 — chain_daily 生产者。
            // 排查: pipeline::chain_analysis 生产路径零调用 → chain_daily 恒空
            // → I-03 盘中产业链恒 "chain_daily 无数据" 短路。盘后 15:10 跑一次
            // 涨停池 → 概念聚类 → 写 chain_daily (cluster_and_persist 不依赖 LLM,
            // llm_ok=false 时仅聚类降级, chain_daily 仍落库); 当日/次日 I-03
            // 即读到 MAX(date) 数据。失败保留重试资格 (v15.x 静默路径出声)。
            // 15:10-15:15 窗口 (原只 15:10 整分钟, 失败后无法重试 — 2026-08-06 实证)
            if now.hour() == 15 && now.minute() <= 15 {
                static CHAIN_LAST_RUN: std::sync::Mutex<Option<chrono::NaiveDate>> =
                    std::sync::Mutex::new(None);
                let today = now.date_naive();
                let already_run = CHAIN_LAST_RUN
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .map(|d| d == today)
                    .unwrap_or(false);
                if !already_run {
                    let observed_at = chrono::Local::now().naive_local();
                    let business_date =
                        stock_analysis::calendar::latest_completed_trading_day_at(observed_at);
                    let limit_ups: Option<Vec<stock_analysis::market_data::TopStock>> =
                        match tokio::task::spawn_blocking(move || {
                            let analyzer =
                                stock_analysis::market_analyzer::MarketAnalyzer::new(None)?;
                            analyzer.get_limit_up_stocks(business_date)
                        })
                        .await
                        {
                            Ok(Ok(stocks)) => Some(stocks),
                            Ok(Err(error)) => {
                                log::error!("[产业链][断点A] 涨停池批次失败: {error}");
                                None
                            }
                            Err(error) => {
                                log::error!("[产业链][断点A] 涨停池 worker 失败: {error}");
                                None
                            }
                        };
                    if let Some(limit_ups) = limit_ups {
                        let stock_count = limit_ups.len();
                        if stock_count == 0 {
                            log::warn!(
                                "[产业链][断点A] 涨停池为空, 跳过链分析 (chain_daily 保留旧数据)"
                            );
                        } else {
                            match stock_analysis::pipeline::chain_analysis::run_chain_analysis(
                                business_date,
                                limit_ups,
                                None,
                            )
                            .await
                            {
                                Ok(report) => {
                                    log::info!(
                                        "[产业链][断点A] 链分析完成: date={} stocks={} report_bytes={} (chain_daily 已写入, I-03 数据源就绪)",
                                        business_date,
                                        stock_count,
                                        report.len()
                                    );
                                    *CHAIN_LAST_RUN.lock().unwrap_or_else(|e| e.into_inner()) =
                                        Some(today);
                                }
                                Err(error) => {
                                    log::error!(
                                        "[产业链][断点A] 链分析失败, 保留重试资格: {error}"
                                    );
                                }
                            }
                        }
                    } else {
                        log::warn!("[产业链][断点A] 涨停池不可用, 保留重试资格");
                    }
                }
            }
            // BR-021 §5.10 / commit 08cca47 + caller wire: 8:30 盘前重置 cron.
            // 调一次 push_account_mode_change 触发 evaluate(), 内部 should_reset_at_8_30
            // (Frozen + 盘前窗口) → 强制 prev=None → evaluate 重判 → 落库 + 推 T-01.
            // 用 Mutex<Option<NaiveDate>> 防当日重复 (跟 15:05 / 15:30 同 pattern).
            // 2026-08-07 用户决策 (补偿原则): 错过 8:30 不放弃 — 外层条件放宽为
            // "本地时间 >= 8:30 且当日未跑"; 内层由 lib 的 should_reset_at_8_30
            // 限定在盘前窗口 [08:30:00, 09:15:00) 内, 因此 8:31-9:14:59 之间起来
            // 的进程仍能补做当日重置 (2026-10-14 修正: 原来内层是 1 分钟窗口,
            // 会把这份补偿抵消掉, 只要 08:30:00-08:30:59 那一分钟不在位就静默
            // 丢掉当日机会 — 见 src/risk/account_mode.rs 该函数文档)。
            // 09:15 (集合竞价) 之后不再补做: 盘中触发的 Frozen 必须粘滞到下一
            // 交易日盘前 (fail-closed), 不能当日被清。8:30 之前启动时仍需等到 8:30。
            // 仅约束: 当日一次 + 失败保留重试。
            if now.time() >= chrono::NaiveTime::from_hms_opt(8, 30, 0).unwrap() {
                static BR021_LAST_RUN: std::sync::Mutex<Option<chrono::NaiveDate>> =
                    std::sync::Mutex::new(None);
                let today = now.date_naive();
                let already_run = BR021_LAST_RUN
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .map(|d| d == today)
                    .unwrap_or(false);
                if !already_run {
                    log::info!(
                        "[BR-021][BR-108] 8:30 盘前重置 (含错过补偿) 触发真实 AccountMode 评估"
                    );
                    if evaluate_account_mode_hook(false).await {
                        *BR021_LAST_RUN.lock().unwrap_or_else(|e| e.into_inner()) = Some(today);
                    } else {
                        log::error!("[BR-021][BR-108] 8:30 评估失败，保留重试资格");
                    }
                }
            }
            // 2026-08-07 用户决策: 新闻收集 + AI 链分析每日推送 (盘前)。
            // 9:05-9:09 窗口: 财联社快讯 → LLM 产业链分析 (business_date=昨日
            // 涨停池 + 最新新闻背景) → 报告推送, 竞价参考。发送前失败可重试,
            // 发送状态不明时须人工裁定。注意 business_date 为昨日已完成
            // 交易日, 与 15:30 盘后 (当日) 各自独立报告文件。
            // 2026-08-07 补偿原则: 窗口放宽到 9:05-9:14 (9:15 后错过竞价参考
            // 意义, 且 9:10 预检/9:20 竞价紧随) — 9:09 后启动的 monitor 仍补做。
            let chain_now = chrono::Local::now().naive_local();
            let chain_today = chain_now.date();
            if calendar::is_trading_day(chain_today)
                && ChainPhase::Preopen.starts_in_window(chain_today, chain_now)
            {
                let today = chain_today;
                match run_scheduled_chain_analysis(
                    &ChainScheduleStore::production(),
                    ChainPhase::Preopen,
                    today,
                )
                .await
                {
                    Ok(ChainScheduleOutcome::WeakAccepted) => log::info!(
                        "[产业链][盘前9:05] 新闻+AI 链分析完成，飞书弱接受 (date={})",
                        today
                    ),
                    Ok(ChainScheduleOutcome::AlreadyClosed) => {}
                    Ok(ChainScheduleOutcome::NeedsReview) => log::warn!(
                        "[产业链][盘前9:05] 发送状态不明，停止自动重发，需人工核对 (date={})",
                        today
                    ),
                    Err(error) => {
                        log::error!("[产业链][盘前9:05] 链分析未完成，请核对发送状态: {error}");
                    }
                }
            }
            if calendar::is_trading_day(chain_today) {
                match ChainScheduleStore::production().record_missed_window(
                    ChainPhase::Preopen,
                    chain_today,
                    chrono::Local::now().fixed_offset(),
                ) {
                    Ok(Some(miss)) => log::warn!(
                        "[产业链][盘前9:05] 发送窗口已错过且无渠道弱接受，停止自动补发 date={} detected_at={} latest_attempt={:?} latest_state={:?}",
                        chain_today, miss.detected_at, miss.latest_attempt_no, miss.latest_state
                    ),
                    Ok(None) => {},
                    Err(error) => log::error!(
                        "[产业链][盘前9:05] 错过窗口记录失败 date={}: {error}", chain_today
                    ),
                }
            }
            // W14 shadow runs after the legacy send/miss path, so it cannot
            // delay the physical owner. Both policy projections use this one
            // observation, and the Foundation side never persists or sends.
            let chain_shadow_at = chrono::Local::now().fixed_offset();
            let chain_shadow_now = chain_shadow_at.naive_local();
            if chain_shadow_now.time() >= chrono::NaiveTime::from_hms_opt(9, 4, 0).unwrap()
                && chain_shadow_now.time() < chrono::NaiveTime::from_hms_opt(9, 16, 0).unwrap()
            {
                match observe_chain_preopen_shadow(
                    &ChainScheduleStore::production(),
                    chain_shadow_at.clone(),
                    calendar::is_trading_day(chain_shadow_now.date()),
                ) {
                    Ok(shadow) => log::info!(
                        "[chain-preopen-shadow] date={} observed_at={} old_occurrence={} new_occurrence={:?} old_status={:?} new_status={} new_reason={} old_window_open={} new_window_open={} old_due={} new_due={} old_miss_due={} new_miss_due={} old_miss_recorded={} old_closed={} new_closed={} diff={} foundation_persisted=false",
                        shadow.calendar_date,
                        shadow.observed_at,
                        shadow.legacy_occurrence_key,
                        shadow.foundation_occurrence_id,
                        shadow.legacy_status,
                        shadow.foundation_status,
                        shadow.foundation_reason,
                        shadow.legacy_window_open,
                        shadow.foundation_window_open,
                        shadow.legacy_due,
                        shadow.foundation_due,
                        shadow.legacy_miss_due,
                        shadow.foundation_miss_due,
                        shadow.legacy_miss_recorded,
                        shadow.legacy_closed,
                        shadow.foundation_closed,
                        shadow.has_decision_diff(),
                    ),
                    Err(error) => log::warn!(
                        "[chain-preopen-shadow] read-only comparison unavailable date={} observed_at={}: {error:#}",
                        chain_shadow_now.date(),
                        chain_shadow_at,
                    ),
                }
            }
            tokio::time::sleep(PAPER_DECISION_TICK).await;
        }
    };

    let market_loop = async {
        loop {
            if !calendar::today_is_trading_day() {
                tokio::time::sleep(tokio::time::Duration::from_secs(60)).await;

                continue;
            }

            while !is_market_active() {
                let session = calendar::session_label();

                if session.contains("休市") || session.contains("盘后") {
                    // 盘后必须立刻跳出等待循环：15:30-16:00 的十个盘后调度
                    // （板块榜/观察池/优先级/价格带/明日计划）全在 while 之后，
                    // 不 break 就永远执行不到。2026-10-19 定位。
                    if session.contains("盘后") {
                        break;
                    }

                    // 还在盘前等待窗口
                }

                log::info!("等待交易时段... 当前: {}", session);

                tokio::time::sleep(tokio::time::Duration::from_secs(30)).await;

                if !calendar::today_is_trading_day() {
                    break;
                }
            }

            if !calendar::today_is_trading_day() {
                continue;
            }

            // The market-active wait can span midnight. Resample inside the
            // local owner after that wait and before the first daily scanner.
            g5b_v2::initialize_before_input_writers().await;
            push_templates::initialize_p05_family_before_window().await;

            log::info!("进入交易时段，开始监控");

            let (_positions, targets) =
                match load_scanner_targets(|| TieredScanner::load_portfolio_targets()).await {
                    Ok(batch) => batch,
                    Err(error) => {
                        log::error!("[盘前] Scanner 标的批次加载失败，30 秒后重试: {}", error);
                        tokio::time::sleep(tokio::time::Duration::from_secs(30)).await;
                        continue;
                    }
                };

            log::warn!(
                "[盘前][BR-192] capability_unavailable=premarket_daily_report_counted_binding_unavailable; \
                 checklist skipped before T+1 projection"
            );

            let prediction_verification = prediction::verify_predictions().await;
            if let Err(error) = prediction_verification {
                log::warn!("[预测] 本轮未完成，继续盘前调度: {error}");
            }

            match prediction::hit_rate_summary_at(prediction::shanghai_now(), 7) {
                Ok(summary) => log::info!("[预测] {summary}"),
                Err(error) => {
                    log::warn!("[预测] 近7个已完成交易日已验证信号样本命中率不可用: {error}")
                }
            }

            // 构建实体过滤集合（只关注9只标的）

            let our_codes: std::collections::HashSet<String> =
                targets.iter().map(|t| t.code.clone()).collect();

            let scanner = TieredScanner::new(targets);

            let detector = Detector::new(DetectorConfig::default());

            let mut state_machine = SignalStateMachine::default();

            state_machine.restore_state();

            let mut signal_count = 0u32;

            let mut alert_count = 0u32;

            let poll_secs: u64 = std::env::var("MONITOR_HOLDING_INTERVAL")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(30);

            // Phase 1.1 量化标准：信号融合 + 风险叠加 + 状态驱动

            use stock_analysis::monitor::signal_fusion::{Signal, SignalFusion, SignalSource};

            let fusion = SignalFusion::default();

            // 三个独立计时器

            let mut last_market_view = std::time::Instant::now(); // b013 P1-10: 盘面+产业链独立计时器 (5分钟)

            let mut last_t0_scan = std::time::Instant::now(); // 持仓做 T 扫描（30秒）

            // BR-192: legacy HoldingEvent summary disabled before rendering;
            // T-03 holding-plan has its own independent durable evidence path.

            let mut last_industry_chain_intraday = std::time::Instant::now(); // v34: I-03 涨停扩散 (15 min)

            let mut holding_plan_schedule = holding_plan::HoldingPlanInspectionSchedule::new(
                chrono::Utc::now()
                    .with_timezone(
                        &chrono::FixedOffset::east_opt(8 * 60 * 60).expect("valid Shanghai offset"),
                    )
                    .date_naive(),
                std::time::Instant::now(),
            );

            let mut last_sector_top = std::time::Instant::now(); // 2026-08-07: I-09 板块 TOP (60 min)

            let mut last_sector_anomaly = std::time::Instant::now(); // 2026-08-07: I-09A 量价反向 (60 min)

            // v44: T-14 盘后固定价格申报 (15 min, 申报窗口 9:30-15:30)

            let mut last_post_fixed_order = std::time::Instant::now();

            // v45: T-15 盘后固定价格成交 (撮合 15:05-15:30, 5 min 周期)

            let mut last_post_fixed_fill = std::time::Instant::now();

            if !push_templates::trade_event_source_registered() {
                log::info!("[T-14/T-15] disabled=no_registered_trade_event_source");
            }

            // v46: T-16 ST 涨跌幅变更 (开盘 9:30 一次/票/日)

            let mut st_price_pushed = false;

            // v47: T-17 ETF 收盘集合竞价 (14:57-15:00 一次)

            let mut etf_closing_pushed = false;

            // 2026-08-07 审计接入: T-12 尾盘提示 (14:55-14:57 一次)

            let mut close_call_pushed = false;

            // 产业链扫描已移至 news_monitor_loop 的 8:00-22:00 窗口统一调度。

            let mut was_limit_up: std::collections::HashSet<String> =
                std::collections::HashSet::new();

            // 连板追踪：已推送过的标的不重复推送；board_level_cache 存 1=首板/2=二板/3+=三板

            let mut board_notified: std::collections::HashSet<String> =
                std::collections::HashSet::new();

            let mut board_level_cache: std::collections::HashMap<String, u8> =
                std::collections::HashMap::new();

            // 竞价量能扫描：9:20-9:25 每30秒推送一次全市场涨停量能榜

            let mut auction_vol_notified: std::collections::HashSet<String> =
                std::collections::HashSet::new();

            // 2026-10-16: P-02 当日是否已成功推送过（auction_vol_notified 只记票码
            // 且跨天累积, 不足以判定「今天推过没」）——9:25-9:30 的 live 兜底按 business
            // date 去重, live 已成功则不补推。
            let mut auction_vol_pushed_date: Option<chrono::NaiveDate> = None;

            // 优选候选虚拟仓位记录：从集合竞价推送的候选+开盘价记录

            let mut virtual_observation: Vec<(String, String, f64)> = Vec::new(); // (code, name, open_price)

            let mut virtual_snapshot_persisted = false;

            // P-03 and the 09:10 quote probe retain their legacy session-local
            // completion flag. BR-241 P-01 is owned by its independent durable
            // scheduler and never reads or writes this flag.
            let mut preopen_aux_pushed = false;

            let entry_mode = air_refuel_entry_mode();

            let monitor_cfg = stock_analysis::config::get_monitor_config();

            let confirm_shares = monitor_cfg.air_refuel.confirm_lots.saturating_mul(100);

            loop {
                let session = current_session();

                // Legacy P-03 / quote-probe owner. P-01 was removed from this
                // post-market-activation block because that placement made its
                // 09:00--09:15 condition structurally unreachable.
                if !preopen_aux_pushed && session == MarketSession::Closed {
                    let now_time = chrono::Local::now().time();

                    let preopen_start = chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap();

                    let preopen_end = chrono::NaiveTime::from_hms_opt(9, 15, 0).unwrap();

                    if now_time >= preopen_start && now_time < preopen_end {
                        // v39: P-03 候选触发 (同盘前窗口, 影子开关控制)

                        let hhmm = chrono::Local::now().format("%H:%M").to_string();

                        if let Some(banner) = current_banner_for("P-03 candidate trigger") {
                            let candidate_ok =
                                push_templates::dispatch_candidate_triggered_daily(&hhmm, &banner)
                                    .await;
                            if !candidate_ok {
                                log::error!("[P-03][BR-091] dispatcher did not confirm delivery");
                            }
                            preopen_aux_pushed = candidate_ok;
                        }

                        // 2026-08-06 实证: 9:15-9:25 DNS 全挂 + TDX 不可达 →
                        // A-02/P-05/涨停池全失败, 9:20 后才从日志发现。
                        // 开盘前对统一实时行情网关做一次健康探测 (与 A-02 同链路
                        // MarketDataGateway::realtime_quotes): 不可用 → 提前推送
                        // 预警, 9:20 竞价前就知道窗口风险。
                        // 瞬时故障的兜底是 9:20 BR-223 块 (成功才封口, 窗口内重试)。
                        // 2026-08-07 补偿原则: 窗口从 9:10-9:15 放宽到 9:10-9:20 —
                        // 9:15 后启动/错过旧窗口的 monitor 仍补做探测 (探测只需
                        // 数十秒, 9:20 竞价前完成即可; 9:20 后探测意义消失,
                        // 由 BR-223 窗口兜底)。
                        if now_time >= chrono::NaiveTime::from_hms_opt(9, 10, 0).unwrap()
                            && now_time < chrono::NaiveTime::from_hms_opt(9, 20, 0).unwrap()
                        {
                            static PREOPEN_PROBE_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                                std::sync::Mutex::new(None);
                            let probe_today = chrono::Local::now().date_naive();
                            let probe_done = PREOPEN_PROBE_LAST
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .map(|d| d == probe_today)
                                .unwrap_or(false);
                            if !probe_done {
                                // 基准代码: 深主板 + 沪主板 + 创业板
                                let probe_codes: Vec<String> = ["000001", "600000", "300750"]
                                    .iter()
                                    .map(|s| s.to_string())
                                    .collect();
                                let probe_result = tokio::task::spawn_blocking(move || {
                                    market_data::fetch_realtime_quotes(&probe_codes)
                                })
                                .await;
                                *PREOPEN_PROBE_LAST.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(probe_today);
                                match probe_result {
                                    Ok(Ok(quotes)) if !quotes.is_empty() => {
                                        log::info!(
                                            "[预检][行情源] 统一实时行情可用: records={} (000001/600000/300750)",
                                            quotes.len()
                                        );
                                    }
                                    Ok(Ok(_)) => {
                                        let text = "⚠️ 开盘前行情源预检失败: 统一实时行情返回空批次 (9:10)。\n若 9:20 竞价时行情未恢复, A-02 竞价优选/P-05 候选台将在窗口内重试。"
                                            .to_string();
                                        log::warn!("[预检][行情源] {text}");
                                        // 2026-09-20: I-01 升级 counted 持久投递
                                        // (MU-intraday-market)。窗口即弃语义保真:
                                        // retry_authorized=false (9:20 后补发无意义)。
                                        let outcome =
                                            match push_templates::build_intraday_counted_binding(
                                                probe_today,
                                                push_templates::IntradayProducer::PreopenProbe,
                                                &text,
                                            )
                                            .and_then(|binding| {
                                                crate::presentation_registry::acquire_token(
                                                    "I-01-intraday-market",
                                                    PushKind::IntradayMarket,
                                                    "intraday_market_dispatcher",
                                                    "render_intraday_market",
                                                )
                                                .map(|token| (token, binding))
                                            }) {
                                                Ok((token, binding)) => {
                                                    crate::notify::push_counted_with_binding(
                                                        token, &text, None, binding,
                                                    )
                                                    .await
                                                }
                                                Err(reason) => {
                                                    log::error!(
                                                    "[预检][行情源][BR-196] counted 准备失败: {reason}"
                                                );
                                                    crate::notify::PushOutcome::Denied(reason)
                                                }
                                            };
                                        log::info!(
                                            "[预检][行情源] 预警推送 pushed={}",
                                            outcome.is_pushed()
                                        );
                                    }
                                    Ok(Err(error)) => {
                                        let text = format!(
                                            "⚠️ 开盘前行情源预检失败 (9:10): {error}\n若 9:20 竞价时行情未恢复, A-02/P-05 将在窗口内重试。"
                                        );
                                        log::warn!("[预检][行情源] {text}");
                                        // 2026-09-20: I-01 升级 counted 持久投递
                                        // (MU-intraday-market)。窗口即弃语义保真:
                                        // retry_authorized=false (9:20 后补发无意义)。
                                        let outcome =
                                            match push_templates::build_intraday_counted_binding(
                                                probe_today,
                                                push_templates::IntradayProducer::PreopenProbe,
                                                &text,
                                            )
                                            .and_then(|binding| {
                                                crate::presentation_registry::acquire_token(
                                                    "I-01-intraday-market",
                                                    PushKind::IntradayMarket,
                                                    "intraday_market_dispatcher",
                                                    "render_intraday_market",
                                                )
                                                .map(|token| (token, binding))
                                            }) {
                                                Ok((token, binding)) => {
                                                    crate::notify::push_counted_with_binding(
                                                        token, &text, None, binding,
                                                    )
                                                    .await
                                                }
                                                Err(reason) => {
                                                    log::error!(
                                                    "[预检][行情源][BR-196] counted 准备失败: {reason}"
                                                );
                                                    crate::notify::PushOutcome::Denied(reason)
                                                }
                                            };
                                        log::info!(
                                            "[预检][行情源] 预警推送 pushed={}",
                                            outcome.is_pushed()
                                        );
                                    }
                                    Err(error) => {
                                        log::warn!("[预检][行情源] 探测任务失败: {error}");
                                    }
                                }
                            }
                        }
                    }
                }

                // ── 9:20-9:25 竞价高量能扫描（30秒一次）+ 盘后优选重推 ──

                if session == MarketSession::Auction {
                    let now_time = chrono::Local::now().time();

                    // 9:20 之前只做持仓告警，不推全市场量能（数据不稳定）

                    if now_time >= chrono::NaiveTime::from_hms_opt(9, 20, 0).unwrap() {
                        log::info!("[竞价] 9:20-9:25 量能扫描...");

                        let limit_pool_date = chrono::Local::now().date_naive();
                        let auction_hhmm = chrono::Local::now().format("%H:%M:%S").to_string();
                        let notified_at_tick_start = auction_vol_notified.clone();
                        // v37-op61: P-02 竞价量能榜改用 op 61（CurrentAuctionObservations）竞价观测。
                        // 竞价时段当日涨停池为空（涨停是盘中形成），票列表改用昨日涨停池，
                        // op 61 拿竞价量比。op 61 是 async，直接 await（不再 spawn_blocking 包 sync 涨停池）。
                        let auction_tick_data =
                            match push_templates::load_auction_volume_tick_from_auction_observations(
                                &auction_hhmm,
                                limit_pool_date,
                                &notified_at_tick_start,
                                // 按当前时间选 stage：09:25 前 Live（量比缺属正常），
                                // 09:25 起 Final（量比唯一可靠来源）。
                                stock_analysis::data_gateway::current_auction_observations::AuctionStage::for_now(),
                            )
                            .await
                            {
                                Ok(tick_data) => Some(tick_data),
                                Err(error) => {
                                    log::error!("[竞价] 竞价观测批次拒绝: {}", error);
                                    auction_input_alerts::volume_failure(chrono::Utc::now()).await;
                                    None
                                }
                            };

                        if let Some(tick) = auction_tick_data.as_ref() {
                            auction_input_alerts::volume_batch(tick, chrono::Utc::now()).await;
                        }

                        let limit_stocks = auction_tick_data
                            .as_ref()
                            .map(|tick| tick.limit_stocks.as_slice())
                            .unwrap_or_default();
                        let auction_snapshot =
                            auction_tick_data
                                .as_ref()
                                .and_then(|tick| match &tick.snapshot {
                                    Ok(snapshot) => Some(snapshot),
                                    Err(error) => {
                                        log::info!("[竞价][P-02] 本批次不发送: {}", error);
                                        None
                                    }
                                });

                        if let Some(snapshot) = auction_snapshot {
                            // v37: 升级到 v12 §14.1 P-02 模板。渲染、入池与通知游标
                            // 都消费本 tick 唯一一次涨停池采集所得的同一选中批次。
                            let banner = current_banner_for("P-02 auction volume");
                            if push_templates::dispatch_auction_volume_daily(
                                snapshot,
                                banner.as_ref(),
                                &mut auction_vol_notified,
                            )
                            .await
                            {
                                // 2026-10-16: 记当日已成功推送, 供 9:25-9:30 的 live
                                // 兜底按 business date 去重（已推则不补）。
                                auction_vol_pushed_date = Some(chrono::Local::now().date_naive());
                            }
                        }

                        // P05 shared Unit is recovered by the all-day loop.
                        // The old pair flag and empty-text pilot extraction had
                        // no candidate facts and grant no investment authority.

                        // This branch has a date-level pool observation, not
                        // a sealed realtime quote. P-02 does not grant price
                        // consumption authority to Detector/G5a/the journal.
                        log::info!(
                            "[竞价][Scanner] consumer_unavailable=scanner_realtime_quote_not_acquired date_pool_rows={}; 持仓价格检测暂停",
                            limit_stocks.len()
                        );

                        tokio::time::sleep(tokio::time::Duration::from_secs(30)).await;

                        continue;
                    } else {
                        // BR-100: P-04 只消费当日已持久化 paper_trades 完成态。
                        {
                            if !push_templates::dispatch_paper_trade_daily().await {
                                log::info!(
                                    "[P-04][BR-100] 当日没有可投递的严格 paper_trades 完成态"
                                );
                            }
                        }

                        // 9:15-9:20 等待即可

                        tokio::time::sleep(tokio::time::Duration::from_secs(30)).await;

                        continue;
                    }
                }

                // ── 2026-10-16: P-02 竞价榜 live 兜底（9:25-9:30 间隙）──
                // 竞价时段（9:20-9:25）op 61 stage=Live 若失败/无数据（当日实例:
                // invalid type: map 解析失败），用 stage=Final 的竞价终态补推一次
                // —— final 批次已实测稳定可得（probe: ADMITTED/records=1）。
                // 按 business date 去重：live 已成功推送则不补，避免重复。
                if session == MarketSession::Closed {
                    let now = chrono::Local::now().naive_local();
                    let fallback_date = now.date();
                    if let Some(action) = auction_selection::final_action(
                        now,
                        auction_vol_pushed_date,
                        &auction_selection::snapshot_path(fallback_date),
                    ) {
                        let observe_only = action == auction_selection::FinalAction::ObserveOnly;
                        let fallback_hhmm = now.format("%H:%M:%S").to_string();
                        log::info!(
                            "[竞价][P-02] 9:25-9:30 终态 date={fallback_date} observe_only={observe_only}"
                        );
                        match push_templates::load_auction_volume_tick_from_auction_observations(
                            &fallback_hhmm,
                            fallback_date,
                            &auction_vol_notified,
                            stock_analysis::data_gateway::current_auction_observations::AuctionStage::Final,
                        )
                        .await
                        {
                            // Live 已经投递时，终态只用于选股观察，不触发消息或入池。
                            Ok(_) if observe_only => {}
                            Ok(tick) => match tick.snapshot.as_ref() {
                                Ok(snapshot) => {
                                    let banner =
                                        current_banner_for("P-02 auction volume fallback");
                                    if push_templates::dispatch_auction_volume_daily(
                                        snapshot,
                                        banner.as_ref(),
                                        &mut auction_vol_notified,
                                    )
                                    .await
                                    {
                                        auction_vol_pushed_date = Some(fallback_date);
                                        log::info!(
                                            "[竞价][P-02] 9:25 兜底推送成功 (stage=Final)"
                                        );
                                    } else {
                                        log::warn!(
                                            "[竞价][P-02] 9:25 兜底推送未投递 (stage=Final)"
                                        );
                                    }
                                }
                                Err(error) => log::info!(
                                    "[竞价][P-02] 9:25 兜底本批次不发送: {error}"
                                ),
                            },
                            Err(error) => log::error!(
                                "[竞价][P-02] 9:25 兜底 final 批次拒绝: {error}"
                            ),
                        }
                    }
                }

                // ── 2026-10-16: 建议结果滚动回填 (盘后每日一次) ──
                // 读 advice_outcome_tracking 未回填行 → 以推送日 (business_date) 收盘
                // 为基准算 T+1/T+3/T+5 涨跌 + 观察窗 MFE/MAE → 写回表. T+N 尚未到期
                // 的行本轮跳过, 下轮再算 (滚动回填).
                // 口径: "假设执行"的建议质量, 不是用户真实收益 —— 见模块头注释.
                if session == MarketSession::AfterHours || session == MarketSession::Closed {
                    let advice_backfill_date = chrono::Local::now().date_naive();
                    let now_time = chrono::Local::now().time();
                    if calendar::is_trading_day(advice_backfill_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(15, 35, 0).unwrap()
                    {
                        static ADVICE_BACKFILL_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = ADVICE_BACKFILL_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_backfill_date)
                            .unwrap_or(false);
                        if !already {
                            match stock_analysis::database::DatabaseManager::try_get() {
                                Some(db) => {
                                    match stock_analysis::monitor::advice_outcome_backfill::backfill_advice_outcomes(
                                        &db,
                                        advice_backfill_date,
                                    ) {
                                        Ok(report) => {
                                            report.log();
                                            *ADVICE_BACKFILL_LAST
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner()) =
                                                Some(advice_backfill_date);
                                        }
                                        Err(error) => {
                                            log::warn!("[建议回填] 失败: {error}");
                                        }
                                    }
                                }
                                None => log::warn!("[建议回填] 数据库不可用, 本轮跳过"),
                            }
                        }
                    }
                }

                // ── 2026-10-16: 建议质量报告 (每周五盘后推送一次) ──
                // 自进化回路第③段: 读已回填结果 → performance_feedback::evaluate
                // → 渲染 → 推送. 约束: 仅审计输出, 不自动改规则 (§2.10).
                // 口径: "假设执行"的建议质量, 不是用户真实收益 (文本内已注明).
                if session == MarketSession::AfterHours || session == MarketSession::Closed {
                    let advice_report_date = chrono::Local::now().date_naive();
                    let now_time = chrono::Local::now().time();
                    let is_friday =
                        chrono::Datelike::weekday(&advice_report_date) == chrono::Weekday::Fri;
                    if calendar::is_trading_day(advice_report_date)
                        && is_friday
                        && now_time >= chrono::NaiveTime::from_hms_opt(15, 40, 0).unwrap()
                    {
                        static ADVICE_REPORT_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = ADVICE_REPORT_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false);
                        if !already {
                            match stock_analysis::database::DatabaseManager::try_get() {
                                Some(db) => {
                                    // 近 30 个自然日窗口 (覆盖 T+5 观察窗).
                                    let since = (advice_report_date - chrono::Duration::days(30))
                                        .format("%Y-%m-%d")
                                        .to_string();
                                    match stock_analysis::monitor::advice_feedback_report::build_advice_feedback_report(
                                        &db,
                                        &since,
                                        advice_report_date,
                                    ) {
                                        Ok(text) if !text.is_empty() => {
                                            if crate::notify::push_wechat(&text).await {
                                                log::info!("[建议质量] 周报告已推送");
                                                *ADVICE_REPORT_LAST
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner()) =
                                                    Some(advice_report_date);
                                            } else {
                                                log::warn!("[建议质量] 周报告推送失败, 下轮重试");
                                            }
                                        }
                                        Ok(_) => {
                                            log::info!("[建议质量] 窗口内无已回填样本, 本周不推送");
                                            *ADVICE_REPORT_LAST
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner()) =
                                                Some(advice_report_date);
                                        }
                                        Err(error) => log::warn!("[建议质量] 生成失败: {error}"),
                                    }
                                }
                                None => log::warn!("[建议质量] 数据库不可用, 本轮跳过"),
                            }
                        }
                    }

                    // 票状态自动流转（2026-10-18）：持仓快照驱动，不猜不断言。
                    //   持仓里有 + ticket 无        → 开票 stage=holding
                    //   持仓里有 + stage=observing  → 推进到 holding（观察池的票被买了）
                    //   持仓里无 + stage=holding    → 关闭，stage=exited
                    // 放在 15:40 观察池之前：先让 stage 反映真实持仓，再生成新观察。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(15, 35, 0).unwrap()
                    {
                        static STAGE_SYNC_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = STAGE_SYNC_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false);
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                let date_text = advice_report_date.format("%Y-%m-%d").to_string();
                                match stock_analysis::monitor::ticket_stage_sync::sync_stages_from_positions(
                                    &db,
                                    &date_text,
                                ) {
                                    Ok(report) => {
                                        report.log();
                                        *STAGE_SYNC_LAST
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner()) =
                                            Some(advice_report_date);
                                    }
                                    Err(error) => log::warn!(
                                        "[票状态] 失败, 保留重试 date={date_text}: {error}"
                                    ),
                                }
                            } else {
                                log::warn!("[票状态] 数据库不可用, 本轮跳过");
                            }
                        }
                    }

                    // 加仓/减仓识别（2026-10-18）：紧接状态同步之后。
                    // 相邻两份持仓快照比 quantity，写 ticket_event（不改 stage）。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(15, 36, 0).unwrap()
                    {
                        static POS_CHANGE_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = POS_CHANGE_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false);
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                let date_text = advice_report_date.format("%Y-%m-%d").to_string();
                                match stock_analysis::monitor::position_change_detect::detect_position_changes(
                                    &db,
                                    &date_text,
                                ) {
                                    Ok(report) => {
                                        report.log();
                                        *POS_CHANGE_LAST
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner()) =
                                            Some(advice_report_date);
                                    }
                                    Err(error) => log::warn!(
                                        "[持仓变化] 失败, 保留重试 date={date_text}: {error}"
                                    ),
                                }
                            }
                        }
                    }

                    // 市场情绪周期（2026-10-24，情绪—逻辑框架）：15:35。
                    // 落涨停池快照 + 五档阶段（冰点/修复/发酵/高潮/退潮），供两处使用：
                    // 情绪高潮期压掉连板 ≥4 的高位追价、冰点期放宽（见 ticket_auction_price /
                    // ticket_entry_proposal）。阈值预注册在 market_regime 顶部，不按周调。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(15, 35, 0).unwrap()
                    {
                        static MARKET_REGIME_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = MARKET_REGIME_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false);
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                let date_text =
                                    advice_report_date.format("%Y-%m-%d").to_string();
                                match stock_analysis::monitor::market_regime::capture(
                                    &db, &date_text,
                                )
                                .await
                                {
                                    Ok(snapshot) => {
                                        log::info!("{}", snapshot.summary_line());
                                        *MARKET_REGIME_LAST
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner()) =
                                            Some(advice_report_date);
                                    }
                                    Err(error) => log::warn!(
                                        "[情绪周期] 失败，下一轮重试 date={date_text}: {error}"
                                    ),
                                }
                            }
                        }
                    }

                    // 分型重算（批 1.1，2026-10-23）：15:37，持仓变化之后、淘汰之前。
                    //
                    // 为什么是 15:37 而不是方案原文的 15:42：15:38 的淘汰规则要用当日分型
                    // 决定观察期上限（情绪型 5 天 / 趋势型 10 天），排在淘汰之后等于永远用昨天的型。
                    // 分型只依赖日线（昨日已落库），15:37 时可算，不需要等观察池。
                    //
                    // 幂等：`recompute_active` 只在型别/理由变化时写事件，重启重放不会产生重复行，
                    // 所以这里 static 只当加速缓存（不写文件 marker）。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(15, 37, 0).unwrap()
                    {
                        static REGIME_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = REGIME_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false);
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                let date_text = advice_report_date.format("%Y-%m-%d").to_string();
                                match stock_analysis::monitor::ticket_regime::recompute_active(
                                    &db, &date_text,
                                ) {
                                    Ok(report) => {
                                        report.log();
                                        *REGIME_LAST.lock().unwrap_or_else(|e| e.into_inner()) =
                                            Some(advice_report_date);
                                    }
                                    Err(error) => log::warn!(
                                        "[分型] 失败, 保留重试 date={date_text}: {error}"
                                    ),
                                }
                            }
                        }
                    }

                    // 观察池淘汰（2026-10-18）：超期/跌幅出池，只管 observing。
                    // 批 8：放到 21:30 日线后，用当日收盘判跌幅；15:38 时 stock_daily
                    // 还没有今天的数据，拿昨收会误判「今天跌」。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(21, 35, 0).unwrap()
                    {
                        static EVICT_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = EVICT_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false);
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                let date_text = advice_report_date.format("%Y-%m-%d").to_string();
                                match stock_analysis::monitor::ticket_eviction::evict_stale_observations(
                                    &db,
                                    &date_text,
                                ) {
                                    Ok(report) => {
                                        report.log();
                                        write_evict_marker(&date_text, report.evicted.len());
                                        *EVICT_LAST
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner()) =
                                            Some(advice_report_date);
                                    }
                                    Err(error) => log::warn!(
                                        "[观察淘汰] 失败, 保留重试 date={date_text}: {error}"
                                    ),
                                }
                            }
                        }
                    }

                    // 淘汰补跑（2026-11-07）：进程在 21:35 前后停摆/重启时，当天那次
                    // 淘汰不会执行（11-06：17:11 停进程、22:27 才起，34 张票超期未出池）。
                    // 启动后按「最近完整日线日」补一次；marker 判重，成功才写。
                    {
                        static EVICT_CATCHUP_DONE: std::sync::Mutex<bool> =
                            std::sync::Mutex::new(false);
                        let done = *EVICT_CATCHUP_DONE
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if !done {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                match stock_analysis::monitor::ticket_eviction::latest_complete_daily_date(&db, 800) {
                                    Ok(Some(target_date)) => {
                                        let marker = std::path::Path::new("data/ticket_eviction").join(&target_date);
                                        if marker.is_file() {
                                            *EVICT_CATCHUP_DONE
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner()) = true;
                                        } else {
                                            match stock_analysis::monitor::ticket_eviction::evict_stale_observations(&db, &target_date) {
                                                Ok(report) => {
                                                    report.log();
                                                    write_evict_marker(&target_date, report.evicted.len());
                                                    *EVICT_CATCHUP_DONE
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner()) = true;
                                                }
                                                Err(error) => log::warn!(
                                                    "[观察淘汰][补跑] 失败, 下一轮重试 date={target_date}: {error}"
                                                ),
                                            }
                                        }
                                    }
                                    Ok(None) => {
                                        *EVICT_CATCHUP_DONE
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner()) = true;
                                    }
                                    Err(error) => log::warn!(
                                        "[观察淘汰][补跑] 最近完整日线日查询失败: {error}"
                                    ),
                                }
                            }
                        }
                    }

                    // 观察池（2026-10-17 P1.1；2026-10-19 接上板块轮动路）。
                    // operator 口径为「按板块轮动 + 按新闻催化」，两路都在这里落票：
                    // - 新闻：news_ai_assessment 的 positive/major_positive + target_code
                    // - 板块：15:30 落库的板块榜 top10 → board_member 成分股 → 按涨幅取每板块前 3
                    //
                    // 板块路依赖 board_member 当日数据，所以先跑 build_from_ranking。
                    // 桥接 BoardConstituents 到 2026-10-19 才支持 board_code 口径，
                    // 此前只会 code→board 反查，按板块选票这条根本走不通。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(15, 40, 0).unwrap()
                    {
                        static WATCH_POOL_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        // 2026-10-22: 持久判重。static 在重启后清零，而「时间已过→补跑」
                        // 会让整轮重放（10-21 一晚跑了 3 轮，catalyst 事件同批票写 3 遍）。
                        let pool_marker = std::path::Path::new("data/watch_pool")
                            .join(advice_report_date.format("%Y-%m-%d").to_string());
                        let already = WATCH_POOL_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false)
                            || pool_marker.exists();
                        if !already {
                            match stock_analysis::database::DatabaseManager::try_get() {
                                Some(db) => {
                                    let date_text =
                                        advice_report_date.format("%Y-%m-%d").to_string();
                                    match stock_analysis::monitor::board_member::build_from_ranking(
                                        &db, &date_text, 10, 10_000,
                                    )
                                    .await
                                    {
                                        Ok(report) => {
                                            report.log();
                                            // 15:30 的归因可能早于成分快照；15:40 建完成分后
                                            // 再补一次，只有 with_board>0 才写完成 marker。
                                            refresh_attribution_benchmark_if_needed(&date_text);
                                        }
                                        Err(error) => log::warn!(
                                            "[板块成分] 榜单建表失败 date={date_text}: {error}"
                                        ),
                                    }
                                    // 2026-10-21：当日涨停集合，供板块轮动选票「涨停优先」。
                                    // 不依赖 stock_daily —— 当天常常只有几十只票（10-19 47 只 /
                                    // 10-20 46 只），price_date 会退到 5 天前，选出来的是「5 天前
                                    // 涨过一波」的票。拉取失败时退回纯涨幅排序，不阻断观察池。
                                    let limit_up_codes: std::collections::HashSet<String> =
                                        match stock_analysis::data_gateway::grpc_source::bridge_for(
                                            "LimitPools",
                                        ) {
                                            Ok(bridge) => match bridge
                                                .limit_pools(advice_report_date)
                                            {
                                                Ok(batch) => batch
                                                    .records()
                                                    .iter()
                                                    .map(|entry| entry.instrument.code().to_owned())
                                                    .collect(),
                                                Err(error) => {
                                                    log::warn!(
                                                        "[观察池] 涨停池拉取失败，本轮退回涨幅排序: {error}"
                                                    );
                                                    std::collections::HashSet::new()
                                                }
                                            },
                                            Err(error) => {
                                                log::warn!(
                                                    "[观察池] 涨停池桥不可用，本轮退回涨幅排序: {error}"
                                                );
                                                std::collections::HashSet::new()
                                            }
                                        };
                                    log::info!(
                                        "[观察池] 当日涨停 {} 只（板块轮动涨停优先）",
                                        limit_up_codes.len()
                                    );
                                    // 板块领涨股集合：BoardFlows 逐板块给 leader_code，
                                    // 用来做「龙头必选」。昨晚日志里的 BoardFlows 失败
                                    // （provider_transport Eastmoney）今天已不复现，实测
                                    // Industry/Concept 两种 category 都能返回 leader_code。
                                    // 拉取失败不阻断，只是退化成纯涨幅排序。
                                    let leader_codes: std::collections::HashSet<String> = {
                                        let mut set = std::collections::HashSet::new();
                                        for kind in [
                                            stock_analysis::data_gateway::board::BoardKind::Industry,
                                            stock_analysis::data_gateway::board::BoardKind::Concept,
                                        ] {
                                            match stock_analysis::data_gateway::board::BoardDataGateway::default()
                                                .day1_flows(kind, 10)
                                                .await
                                            {
                                                Ok(batch) => {
                                                    for fact in batch.records() {
                                                        if let Some(code) = &fact.leader_code {
                                                            let code = code.trim();
                                                            if !code.is_empty() {
                                                                set.insert(code.to_owned());
                                                            }
                                                        }
                                                    }
                                                }
                                                Err(error) => log::warn!(
                                                    "[观察池] 板块龙头拉取失败({kind:?}): {error}"
                                                ),
                                            }
                                        }
                                        set
                                    };
                                    log::info!(
                                        "[观察池] 板块龙头 {} 只（龙头优先）",
                                        leader_codes.len()
                                    );
                                    // 东财板块成分股：用当日榜单 top 板块的 BK 码拉成分
                                    // （ExternalV1 Eastmoney 臂）。board_member 是 TDX 体系
                                    // （tdx:industry:融资融券），与东财行业榜（BK1512 生猪养殖）
                                    // 的名字和代码交集都是 0，实测候选一直是 0。
                                    let eastmoney_members: std::collections::HashMap<
                                        String,
                                        Vec<String>,
                                    > = {
                                        let mut map = std::collections::HashMap::new();
                                        // 2026-10-22: gn_ 板块是新浪概念码，TDX 目录里很多名字不存在；
                                        // 失败属于预期缺口，合并成一行 info，不逐板块 warn。
                                        let mut tdx_misses: Vec<String> = Vec::new();
                                        #[derive(diesel::QueryableByName)]
                                        struct BRow {
                                            #[diesel(sql_type = diesel::sql_types::Text)]
                                            board_name: String,
                                            #[diesel(sql_type = diesel::sql_types::Text)]
                                            board_code: String,
                                        }
                                        let tops: Vec<BRow> = match db.get_conn() {
                                            Ok(mut conn) => {
                                                use diesel::RunQueryDsl as _;
                                                diesel::sql_query(
                                                    "SELECT board_name, board_code \
                                                 FROM board_ranking_daily \
                                                 WHERE trade_date = ? \
                                                   AND rank_fid IN ('f3','f62') \
                                                   AND rank_position < 10 \
                                                 GROUP BY board_name, board_code",
                                                )
                                                .bind::<diesel::sql_types::Text, _>(
                                                    date_text.clone(),
                                                )
                                                .load(&mut conn)
                                                .unwrap_or_default()
                                            }
                                            Err(error) => {
                                                log::warn!("[观察池] 板块榜查询失败: {error}");
                                                Vec::new()
                                            }
                                        };
                                        match stock_analysis::data_gateway::grpc_source::bridge_for(
                                            "BoardConstituents",
                                        ) {
                                            Ok(bridge) => {
                                                for row in tops {
                                                    match bridge
                                                        .board_constituents_by_board_async(
                                                            &row.board_code,
                                                            4000,
                                                        )
                                                        .await
                                                    {
                                                        Ok(batch) => {
                                                            let codes: Vec<String> = batch
                                                                .records()
                                                                .iter()
                                                                .map(|r| r.instrument_code.clone())
                                                                .collect();
                                                            if !codes.is_empty() {
                                                                map.insert(row.board_name, codes);
                                                            }
                                                        }
                                                        Err(error) => {
                                                            if row.board_code.starts_with("BK") {
                                                                log::warn!(
                                                                    "[观察池] 板块成分失败 {} {}: {error}",
                                                                    row.board_code,
                                                                    row.board_name
                                                                );
                                                            } else {
                                                                tdx_misses
                                                                    .push(row.board_name.clone());
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            Err(error) => log::warn!(
                                                "[观察池] BoardConstituents 桥不可用: {error}"
                                            ),
                                        }
                                        if !tdx_misses.is_empty() {
                                            log::info!(
                                                "[观察池] 非东财板块成分缺口 {} 个（TDX 目录无此名，预期）: {}",
                                                tdx_misses.len(),
                                                tdx_misses.join(",")
                                            );
                                        }
                                        map
                                    };
                                    log::info!(
                                        "[观察池] 东财板块成分 {} 个板块",
                                        eastmoney_members.len()
                                    );
                                    match stock_analysis::monitor::ticket_watch_pool::build_watch_pool(
                                        &db,
                                        &date_text,
                                        None,
                                        false,
                                        &limit_up_codes,
                                        &leader_codes,
                                        &eastmoney_members,
                                        None,
                                    ) {
                                        Ok(report) => {
                                            report.log();
                                            // 批 8：15:40 观察池新入选票给一条用户可见摘要。
                                            // 只在确实 opened>0 时推，避免每天空消息。
                                            if report.opened > 0 {
                                                match stock_analysis::monitor::ticket_watch_pool::render_selection_notice(
                                                    &db, &date_text,
                                                ) {
                                                    Ok(Some(text)) => {
                                                        let archive = std::path::Path::new(
                                                            "data/watch_pool_selection",
                                                        )
                                                        .join(format!("{date_text}.txt"));
                                                        if let Some(parent) = archive.parent() {
                                                            let _ = std::fs::create_dir_all(parent);
                                                        }
                                                        let _ = std::fs::write(&archive, &text);
                                                        if crate::notify::push_wechat(&text).await {
                                                            log::info!(
                                                                "[观察池] 入选推送成功 opened={}",
                                                                report.opened
                                                            );
                                                        } else {
                                                            log::warn!(
                                                                "[观察池] 入选推送失败（票已入池，归档已写）opened={}",
                                                                report.opened
                                                            );
                                                        }
                                                    }
                                                    Ok(None) => {}
                                                    Err(error) => log::warn!(
                                                        "[观察池] 入选摘要生成失败: {error}"
                                                    ),
                                                }
                                            }
                                            // P2：观察池建完立刻给「确实有买点」的票推入场区间
                                            // （observing → entry_proposed）。必须早于 16:00 明日计划，
                                            // 否则明日计划读到的是上一轮的旧 stage。
                                            match stock_analysis::monitor::ticket_entry_proposal::propose_for_observing(
                                                &db,
                                                &date_text,
                                            ) {
                                                Ok(proposal) => log::info!("{}", proposal.summary_line()),
                                                Err(error) => log::warn!(
                                                    "[入场参考] 失败 date={date_text}: {error}"
                                                ),
                                            }
                                            *WATCH_POOL_LAST
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner()) =
                                                Some(advice_report_date);
                                            // 2026-10-22: 写持久 marker（重启后不再重放本日轮次）。
                                            if let Some(parent) = pool_marker.parent() {
                                                let _ = std::fs::create_dir_all(parent);
                                            }
                                            let marker_text = format!(
                                                "news_candidates={} board_candidates={} total={} opened={} appended={}",
                                                report.news_candidates,
                                                report.board_candidates,
                                                report.candidates,
                                                report.opened,
                                                report.appended
                                            );
                                            if let Err(error) = std::fs::write(&pool_marker, marker_text) {
                                                log::warn!(
                                                    "[观察池] marker 写入失败（重启会重放）date={date_text}: {error}"
                                                );
                                            }
                                        }
                                        Err(error) => log::warn!(
                                            "[观察池] 生成失败, 保留重试 date={advice_report_date}: {error}"
                                        ),
                                    }
                                }
                                None => log::warn!("[观察池] 数据库不可用, 本轮跳过"),
                            }
                        }
                    }

                    // 盘中选票（2026-10-24）：14:50 跑一轮，15:05 前推送。
                    //
                    // 与 15:40 盘后那轮只差数据口径：板块榜用当日实时（BoardFlows）、
                    // 成分股涨幅用实时行情（RealtimeQuotes），来源记 board_rotation_pm；
                    // 盘后那轮仍用 15:30 落库的最终榜 + 当日日线，来源 board_rotation。
                    // 每天只尝试一次（失败不重试），避免在收盘前把桥打满。
                    if calendar::is_trading_day(advice_report_date)
                        && stock_analysis::monitor::watch_pool_intraday::selection_window(now_time)
                    {
                        static WATCH_POOL_PM_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let pm_marker = std::path::Path::new("data/watch_pool_intraday")
                            .join(advice_report_date.format("%Y-%m-%d").to_string());
                        let already = WATCH_POOL_PM_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false)
                            || pm_marker.exists();
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                let date_text =
                                    advice_report_date.format("%Y-%m-%d").to_string();
                                match stock_analysis::monitor::watch_pool_intraday::run(
                                    &db, &date_text,
                                )
                                .await
                                {
                                    Ok(report) => {
                                        log::info!("{}", report.summary_line());
                                        let text = stock_analysis::monitor::watch_pool_intraday::render_push(&db, &report);
                                        if !text.is_empty() {
                                            if crate::notify::push_wechat(&text).await {
                                                log::info!(
                                                    "[盘中选票] 已推送 {} 只",
                                                    report.picks.len()
                                                );
                                            } else {
                                                log::warn!("[盘中选票] 推送失败（票已入池）");
                                            }
                                        }
                                        if let Some(parent) = pm_marker.parent() {
                                            let _ = std::fs::create_dir_all(parent);
                                        }
                                        let marker_text = format!(
                                            "boards={} members={} quoted={} candidates={} opened={}",
                                            report.boards,
                                            report.member_codes,
                                            report.quoted,
                                            report.candidates,
                                            report.opened
                                        );
                                        if let Err(error) = std::fs::write(&pm_marker, marker_text)
                                        {
                                            log::warn!(
                                                "[盘中选票] marker 写入失败（重启会重放）: {error}"
                                            );
                                        }
                                    }
                                    Err(error) => log::warn!(
                                        "[盘中选票] 失败, 今日不再重试 date={date_text}: {error}"
                                    ),
                                }
                                // 成功失败都记账：失败时靠 15:40 盘后那轮兜底。
                                *WATCH_POOL_PM_LAST
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) =
                                    Some(advice_report_date);
                            } else {
                                log::warn!("[盘中选票] 数据库不可用, 本轮跳过");
                            }
                        }
                    }

                    // 板块榜落库（2026-10-18）：15:30，早于 15:44 的票优先级。
                    // 这个时序是必须的 —— 优先级要读当日 board_ranking_daily 算"板块强度"，
                    // 板块榜晚于优先级写就等于当天永远读不到。
                    // 15:30 只有涨幅榜时，15:35 后再尝试一次资金榜。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(15, 30, 0).unwrap()
                    {
                        static BOARD_RANK_LAST: std::sync::Mutex<
                            Option<(chrono::NaiveDate, bool)>,
                        > = std::sync::Mutex::new(None);
                        let retry_window =
                            now_time >= chrono::NaiveTime::from_hms_opt(15, 35, 0).unwrap();
                        let already = BOARD_RANK_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|(day, done)| day == advice_report_date && (done || !retry_window))
                            .unwrap_or(false);
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                let date_text = advice_report_date.format("%Y-%m-%d").to_string();
                                match stock_analysis::monitor::board_ranking_snapshot::refresh_board_rankings(
                                    &db,
                                    &date_text,
                                )
                                .await
                                {
                                    Ok(report) => {
                                        report.log();
                                        *BOARD_RANK_LAST
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner()) =
                                            Some((advice_report_date, report.f62_count > 0 || retry_window));
                                    }
                                    Err(error) => log::warn!(
                                        "[板块榜] 失败, 保留重试 date={date_text}: {error}"
                                    ),
                                }
                            }
                        }
                    }

                    // 板块轮动信号（2026-10-19）：15:34，板块榜落库之后、观察池之前。
                    // 只有存在**第二个可比交易日**时才计算——单日只能看排名，
                    // 算不出「接力/退潮」，强行给结论等于编造（BR-222）。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(15, 34, 0).unwrap()
                    {
                        static ROTATION_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = ROTATION_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false);
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                let date_text = advice_report_date.format("%Y-%m-%d").to_string();
                                match stock_analysis::monitor::board_rotation_signal::has_comparable_days(
                                    &db,
                                    &date_text,
                                ) {
                                    Ok(true) => {
                                        match stock_analysis::monitor::board_rotation_signal::build(
                                            &db, &date_text,
                                        ) {
                                            Ok(result) => {
                                                log::info!(
                                                    "[轮动] date={} prev={:?} 主线={} 新进={} 退潮={}",
                                                    result.trade_date,
                                                    result.prev_date,
                                                    result.mainline,
                                                    result.new,
                                                    result.fading
                                                );
                                                *ROTATION_LAST
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner()) =
                                                    Some(advice_report_date);
                                            }
                                            Err(error) => log::warn!(
                                                "[轮动] 计算失败, 保留重试 date={date_text}: {error}"
                                            ),
                                        }
                                    }
                                    Ok(false) => {
                                        log::info!(
                                            "[轮动] {date_text} 之前没有第二个交易日的板块榜，算不出接力（不是失败）"
                                        );
                                        *ROTATION_LAST
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner()) =
                                            Some(advice_report_date);
                                    }
                                    Err(error) => log::warn!(
                                        "[轮动] 可比日检查失败 date={date_text}: {error}"
                                    ),
                                }
                            }
                        }
                    }

                    // 价格失效时效检查（批 1.5，2026-10-23）：15:42，入场参考给完之后。
                    //
                    // 只处理 entry_proposed：趋势型超过 3 个交易日、情绪型跨日仍未触发
                    // → 记 kind='entry_invalidated'。**不改 stage、不淘汰票** ——
                    // 淘汰仍归 21:35 的 ticket_eviction（观察期上限按分型 5/10 天）。
                    // 盘中「跌破放弃价」那一条在 watch_pool_monitor_loop 里即时判，
                    // 这里补的是「一直没触发、价格窗口已过期」这一种。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(15, 42, 0).unwrap()
                    {
                        static EXPIRY_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = EXPIRY_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false);
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                let date_text = advice_report_date.format("%Y-%m-%d").to_string();
                                match stock_analysis::monitor::ticket_entry_trigger::invalidate_expired(
                                    &db, &date_text,
                                ) {
                                    Ok(report) => {
                                        report.log();
                                        if !report.invalidated.is_empty() {
                                            let mut text = format!("【{date_text} 价格失效】\n");
                                            for (code, reason) in &report.invalidated {
                                                text.push_str(&format!("\n{code} {reason}\n"));
                                            }
                                            text.push_str(
                                                "\n只作废价格，票仍在观察池；淘汰与否看观察期上限。",
                                            );
                                            if !crate::notify::push_wechat(&text).await {
                                                log::warn!("[价格失效] 推送失败（事件已记账）");
                                            }
                                        }
                                        *EXPIRY_LAST.lock().unwrap_or_else(|e| e.into_inner()) =
                                            Some(advice_report_date);
                                    }
                                    Err(error) => log::warn!(
                                        "[价格失效] 失败, 保留重试 date={date_text}: {error}"
                                    ),
                                }
                            }
                        }
                    }

                    // 观察池票优先级（2026-10-18）：15:44，观察池生成之后、记账之前。
                    // 五维加权：新闻催化 30% / 板块强度 20% / 可买价 25% / 仓位 15% / 概念共振 10%。
                    // 缺失维度从分母剔除，不当作 0 分。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(15, 44, 0).unwrap()
                    {
                        static PRIORITY_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = PRIORITY_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false);
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                let date_text = advice_report_date.format("%Y-%m-%d").to_string();
                                match stock_analysis::monitor::ticket_priority::rank_watch_pool(
                                    &db, &date_text,
                                ) {
                                    Ok(rows) => {
                                        log::info!(
                                            "[优先级] as_of={date_text} 标的={}",
                                            rows.len()
                                        );
                                        for (position, row) in rows.iter().enumerate() {
                                            log::info!("[优先级] {}", row.render(position + 1));
                                        }
                                        *PRIORITY_LAST.lock().unwrap_or_else(|e| e.into_inner()) =
                                            Some(advice_report_date);
                                    }
                                    Err(error) => log::warn!(
                                        "[优先级] 失败, 保留重试 date={date_text}: {error}"
                                    ),
                                }
                            }
                        }
                    }

                    // 投递记账（P1.2）：把当日已投递的逐票推送写进 ticket 时间轴。
                    // 口径（operator 2026-10-17）：观察池选出的票 + 实际持仓才建档；其余跳过。
                    // 只读打开 durable_delivery.sqlite3（相对 cwd=运行根），写失败不影响投递。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(15, 45, 0).unwrap()
                    {
                        static TICKET_SYNC_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = TICKET_SYNC_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false);
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                let delivery_db =
                                    std::path::PathBuf::from("data/durable_delivery.sqlite3");
                                let date_text = advice_report_date.format("%Y-%m-%d").to_string();
                                match stock_analysis::monitor::ticket_event_sync::sync_from_delivery(
                                    &db,
                                    &delivery_db,
                                    &date_text,
                                ) {
                                    Ok(report) => {
                                        report.log();
                                        *TICKET_SYNC_LAST
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner()) =
                                            Some(advice_report_date);
                                    }
                                    Err(error) => log::warn!(
                                        "[ticket记账] 同步失败, 保留重试 date={date_text}: {error}"
                                    ),
                                }
                            } else {
                                log::warn!("[ticket记账] 数据库不可用, 本轮跳过");
                            }
                        }
                    }

                    // 价格带落库（P1.3）：op 67 的 price_band 只在**观测快照日**有值，
                    // 当天不查就永久丢失 —— 这是本调度存在的唯一理由。
                    // 标的 = 当日 active tickets + 当前持仓；非快照日 limit_up/down 存 NULL。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(15, 50, 0).unwrap()
                    {
                        static PRICE_BAND_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = PRICE_BAND_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false);
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                let date_text = advice_report_date.format("%Y-%m-%d").to_string();
                                match stock_analysis::monitor::trading_fact_snapshot::refresh_daily_snapshots(
                                    &db,
                                    &date_text,
                                )
                                .await
                                {
                                    Ok(report) => {
                                        report.log();
                                        *PRICE_BAND_LAST
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner()) =
                                            Some(advice_report_date);
                                    }
                                    Err(error) => log::warn!(
                                        "[价格带落库] 失败, 保留重试 date={date_text}: {error}"
                                    ),
                                }
                            } else {
                                log::warn!("[价格带落库] 数据库不可用, 本轮跳过");
                            }
                        }
                    }

                    // P3.2 关联公司（15:52）：F10 取数 + AI 推断产业链上下游。
                    // F10 走 TDX 免费；AI 调 DeepSeek 要钱，所以只对观察池的票、
                    // 且只在该票还没有候选时调一次（load_candidates 非空就跳过）。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(15, 52, 0).unwrap()
                    {
                        static CHAIN_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = CHAIN_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false);
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                let watch_codes: Vec<String> = match db.get_conn() {
                                    Ok(mut conn) => {
                                        use diesel::sql_query;
                                        use diesel::sql_types::Text;
                                        use diesel::RunQueryDsl;

                                        #[derive(diesel::QueryableByName)]
                                        struct CodeRow {
                                            #[diesel(sql_type = Text)]
                                            code: String,
                                        }

                                        sql_query(
                                            "SELECT code FROM ticket_lifecycle WHERE close_date IS NULL",
                                        )
                                        .load::<CodeRow>(&mut conn)
                                        .map(|rows| rows.into_iter().map(|r| r.code).collect())
                                        .unwrap_or_default()
                                    }
                                    Err(_) => Vec::new(),
                                };

                                if watch_codes.is_empty() {
                                    log::info!("[关联公司] 观察池为空, 跳过");
                                } else {
                                    match stock_analysis::monitor::f10_profile::refresh_f10(
                                        &db,
                                        &watch_codes,
                                    ) {
                                        Ok(report) => report.log(),
                                        Err(error) => {
                                            log::warn!("[关联公司] F10 取数失败: {error}")
                                        }
                                    }

                                    let registry = stock_analysis::llm::LlmRegistry::from_env();
                                    match registry.select("chain_analysis") {
                                        Some(provider) => {
                                            let mut analyzed = 0usize;
                                            for code in &watch_codes {
                                                let has_candidates = match db.get_conn() {
                                                    Ok(mut conn) => {
                                                        stock_analysis::monitor::chain_ai::load_candidates(
                                                            &mut conn, code,
                                                        )
                                                        .map(|rows| !rows.is_empty())
                                                        .unwrap_or(false)
                                                    }
                                                    Err(_) => true,
                                                };
                                                if has_candidates {
                                                    continue;
                                                }
                                                match stock_analysis::monitor::chain_ai::analyze(
                                                    provider.clone(),
                                                    &db,
                                                    code,
                                                )
                                                .await
                                                {
                                                    Ok(report) => {
                                                        report.log();
                                                        analyzed += 1;
                                                    }
                                                    Err(error) => log::warn!(
                                                        "[关联公司] AI 推断失败 code={code}: {error}"
                                                    ),
                                                }
                                            }
                                            log::info!(
                                                "[关联公司] 完成 观察池={} 新推断={analyzed}",
                                                watch_codes.len()
                                            );
                                        }
                                        None => log::warn!(
                                            "[关联公司] 无可用 LLM provider（检查 DEEPSEEK_API_KEY）"
                                        ),
                                    }
                                }
                                *CHAIN_LAST.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(advice_report_date);
                            }
                        }
                    }

                    // 持仓桥同步（2026-10-20）：15:05 与 16:05 各一次。
                    //
                    // 数据源是 Windows 侧 TDX「资金股份」导出文件（HTTP 桥
                    // 10.211.55.3:18090），不是券商 API。gRPC 侧没有任何
                    // 账户/持仓 op，这是唯一能拿到实际持仓的通道。
                    //
                    // 两次的理由：15:05 是收盘后第一份；16:05 在明日计划生成
                    // 之后、统计之前再刷一次，确保用的是当天最终持仓。
                    if calendar::is_trading_day(advice_report_date) {
                        static HOLDINGS_SYNC: std::sync::Mutex<
                            Option<(chrono::NaiveDate, &'static str)>,
                        > = std::sync::Mutex::new(None);
                        let slot = if now_time >= chrono::NaiveTime::from_hms_opt(16, 5, 0).unwrap()
                        {
                            "16:05"
                        } else if now_time >= chrono::NaiveTime::from_hms_opt(15, 5, 0).unwrap() {
                            "15:05"
                        } else {
                            ""
                        };
                        let already = HOLDINGS_SYNC
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|(date, done_slot)| {
                                date == advice_report_date && done_slot == slot
                            })
                            .unwrap_or(false);
                        if !slot.is_empty() && !already {
                            // HTTP 走项目共享异步 client（SHARED_HTTP_CLIENT）：
                            // reqwest::blocking 在 tokio worker 线程上自建 runtime，
                            // 拿不到可用 reactor，错误只剩 "error sending request"。
                            match crate::holdings_sync::sync_once(
                                "http://10.211.55.3:18090",
                                "client-bundle/holdings-bridge-token.txt",
                            )
                            .await
                            {
                                Ok(report) => {
                                    log::info!(
                                        "[持仓桥] {slot} 同步成功 snapshot_at={} age={:.0}s positions={} inserted={}",
                                        report.snapshot_at,
                                        report.age_seconds,
                                        report.positions,
                                        report.inserted
                                    );
                                    *HOLDINGS_SYNC.lock().unwrap_or_else(|e| e.into_inner()) =
                                        Some((advice_report_date, slot));
                                }
                                Err(error) => {
                                    log::warn!("[持仓桥] {slot} 同步失败: {error}");
                                    // 失败也记账：否则每个 tick 都会重试并把日志刷爆
                                    // （实测同一秒 4 条）。下一个时段（15:05 → 16:05）
                                    // 仍会再试一次，重启后也会重试。
                                    *HOLDINGS_SYNC.lock().unwrap_or_else(|e| e.into_inner()) =
                                        Some((advice_report_date, slot));
                                }
                            }
                        }
                    }

                    // 盘后可买价推送（2026-10-18）：16:00，等 15:50 价格带 + 15:55 均线都落库后再算。
                    // 选股周报（批 4.3/4.4，2026-10-24）：周五 17:00，一周一次。
                    //
                    // 为什么是 17:00：15:55 均线、15:52 排雷、16:00 明日计划都跑完了，
                    // 周报读的是当天已落库的数据，不再和盘后链抢时点。
                    // 归档文件本身就是判重 marker（`data/perf_log/<date>_weekly.txt`）：
                    // 写成功才算跑过，重启不重推（铁律 12）。
                    if calendar::is_trading_day(advice_report_date)
                        && chrono::Datelike::weekday(&advice_report_date) == chrono::Weekday::Fri
                        && now_time >= chrono::NaiveTime::from_hms_opt(17, 0, 0).unwrap()
                    {
                        let date_text = advice_report_date.format("%Y-%m-%d").to_string();
                        let archive = std::path::Path::new("data/perf_log")
                            .join(format!("{date_text}_weekly.txt"));
                        if !archive.exists() {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                match stock_analysis::monitor::ticket_weekly_report::build(
                                    &db, &date_text,
                                ) {
                                    Ok(report) => {
                                        for error in &report.errors {
                                            log::warn!("[选股周报] {error}");
                                        }
                                        let text = report.render();
                                        if crate::notify::push_wechat(&text).await {
                                            if let Some(parent) = archive.parent() {
                                                let _ = std::fs::create_dir_all(parent);
                                            }
                                            if let Err(error) = std::fs::write(&archive, &text) {
                                                log::warn!(
                                                    "[选股周报] 归档写入失败（下周会重推）: {error}"
                                                );
                                            } else {
                                                log::info!(
                                                    "[选股周报] {date_text} 已推送并归档 {} 字",
                                                    text.chars().count()
                                                );
                                            }
                                        } else {
                                            log::warn!("[选股周报] 推送失败, 下一轮重试");
                                        }
                                    }
                                    Err(error) => log::warn!(
                                        "[选股周报] 生成失败 date={date_text}: {error}"
                                    ),
                                }
                            }
                        }
                    }

                    // 排雷标注（批 2.7，2026-10-23）：15:52，明日计划之前。
                    //
                    // 方案原文写 16:20，但 16:00 就生成明日计划 —— 排在计划之后等于当天
                    // 的雷只进库不进正文。改到 15:52（价格带/均线已落，计划还没生成）。
                    // 只扫 F10 原文关键词，**标注不挡买入**：埋雷是唯一不能靠次日纠错的风险。
                    // 关键词会误报（「不存在退市风险」也命中），上线后两周调词表。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(15, 52, 0).unwrap()
                    {
                        static RISK_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = RISK_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false);
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                let date_text = advice_report_date.format("%Y-%m-%d").to_string();
                                match stock_analysis::monitor::ticket_risk_flag::scan(
                                    &db, &date_text,
                                ) {
                                    Ok(report) => {
                                        report.log();
                                        if let Some(text) = report.render(&date_text) {
                                            if !crate::notify::push_wechat(&text).await {
                                                log::warn!("[排雷] 推送失败（事件已记账）");
                                            }
                                        }
                                        *RISK_LAST.lock().unwrap_or_else(|e| e.into_inner()) =
                                            Some(advice_report_date);
                                    }
                                    Err(error) => log::warn!(
                                        "[排雷] 失败, 保留重试 date={date_text}: {error}"
                                    ),
                                }
                            }
                        }
                    }

                    // 明日计划统一由 post_close_plan_scheduler 等收盘数据、归档并推送。
                    // 两个循环分别检查同一 marker 时，可能在任一方写入前重复投递。

                    // 观察池选股表现存档（2026-10-20）：16:05，在明日计划之后跑。
                    //
                    // 记录每批票的 D+1/D+3/D+5 收益与胜率。这是判断选股参数
                    // （每板块取 3 只是否合适）唯一靠得住的数据——盘感调不出来。
                    // 逐日落盘后在 data/perf_log/<date>.txt 累积。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(16, 5, 0).unwrap()
                    {
                        static PERF_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = PERF_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false);
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                match db.get_conn() {
                                    Ok(mut conn) => {
                                        let options = stock_analysis::monitor::watch_pool_perf::PerfOptions::default();
                                        match stock_analysis::monitor::watch_pool_perf::render(
                                            &mut conn, &options,
                                        ) {
                                            Ok(text) => {
                                                let date_text = advice_report_date
                                                    .format("%Y-%m-%d")
                                                    .to_string();
                                                let dir = std::path::Path::new("data/perf_log");
                                                if let Err(error) = std::fs::create_dir_all(dir) {
                                                    log::warn!(
                                                        "[观察池表现] 创建目录失败: {error}"
                                                    );
                                                }
                                                let path = dir.join(format!("{date_text}.txt"));
                                                match std::fs::write(&path, &text) {
                                                    Ok(()) => {
                                                        log::info!(
                                                            "[观察池表现] 已存档 {} 字 -> {}",
                                                            text.chars().count(),
                                                            path.display()
                                                        );
                                                        *PERF_LAST
                                                            .lock()
                                                            .unwrap_or_else(|e| e.into_inner()) =
                                                            Some(advice_report_date);
                                                    }
                                                    Err(error) => log::warn!(
                                                        "[观察池表现] 写文件失败: {error}"
                                                    ),
                                                }
                                            }
                                            Err(error) => {
                                                log::warn!("[观察池表现] 生成失败: {error}")
                                            }
                                        }
                                    }
                                    Err(error) => log::warn!("[观察池表现] 取连接失败: {error}"),
                                }
                            }
                        }
                    }

                    // 盘前行情探针（2026-10-25）：09:10 一次，把实时行情可用性推给 operator。
                    // 背景：10-23 价格类推送（09:25 竞价/持仓建议/T0）因 provider 全灭全停，
                    // operator 需要一个明确的「今天能不能推」的信号，而不是等没收到才发现。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(9, 10, 0).unwrap()
                    {
                        let marker = format!(
                            "data/preopen_probe/{}",
                            advice_report_date.format("%Y-%m-%d")
                        );
                        if !std::path::Path::new(&marker).exists() {
                            let codes = vec![
                                "000001".to_string(),
                                "600519".to_string(),
                                "002131".to_string(),
                                "600396".to_string(),
                            ];
                            let probe = tokio::task::spawn_blocking(move || {
                                stock_analysis::data_gateway::market_data::MarketDataGateway::new()
                                    .required_realtime_quotes(&codes)
                                    .map(|quotes| format!("{quotes:?}"))
                            })
                            .await;
                            let text = match probe {
                                Ok(Ok(detail)) => format!(
                                    "【09:10 行情探针】OK\n{} 只样本全部拿到完整报价\n样本：000001 / 600519 / 002131 / 600396\n→ 09:25 竞价与价格类推送按计划\n（内部：{}）",
                                    "4",
                                    detail.chars().take(160).collect::<String>()
                                ),
                                Ok(Err(error)) => format!(
                                    "【09:10 行情探针】失败\n{error}\n→ 当前未取得可用报价批次；09:25 竞价/价格类推送以届时实际行情为准（探针仅为 09:10 快照，不预言全天），系统按降级运行"
                                ),
                                Err(error) => format!("【09:10 行情探针】任务失败: {error}"),
                            };
                            if crate::notify::push_wechat(&text).await {
                                let _ = std::fs::create_dir_all("data/preopen_probe");
                                let _ = std::fs::write(&marker, "pushed\n");
                                log::info!("[盘前探针] 已推送并写 marker={marker}");
                            } else {
                                log::warn!("[盘前探针] 推送失败，下一轮重试");
                            }
                        }
                    }

                    // 商品价格（5.1，2026-10-24）：16:10 日更。
                    // 源是新浪 hq.sinajs.cn（GBK，需 Referer）；无合约品种（动力煤）不写行、
                    // 日志记「无源」，不补 0。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(16, 10, 0).unwrap()
                    {
                        static COMMODITY_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = COMMODITY_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false);
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                let date_text =
                                    advice_report_date.format("%Y-%m-%d").to_string();
                                match stock_analysis::monitor::commodity_price::refresh(
                                    &db, &date_text,
                                )
                                .await
                                {
                                    Ok(report) => {
                                        report.log();
                                        *COMMODITY_LAST
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner()) =
                                            Some(advice_report_date);
                                    }
                                    Err(error) => {
                                        log::warn!("[商品价格] 失败，下轮重试: {error}")
                                    }
                                }
                            }
                        }
                    }

                    // 持仓财报（2026-10-25）：披露当晚 20:30 / 22:30 两轮。
                    // 覆盖 持仓 ∪ 虚拟仓位；只推“今天有新披露”的票；建议带具体比例。
                    if calendar::is_trading_day(advice_report_date) {
                        let slot: u8 = if now_time
                            >= chrono::NaiveTime::from_hms_opt(22, 30, 0).unwrap()
                        {
                            2
                        } else if now_time
                            >= chrono::NaiveTime::from_hms_opt(20, 30, 0).unwrap()
                        {
                            1
                        } else {
                            0
                        };
                        if slot > 0 {
                            static EARNINGS_SLOT: std::sync::Mutex<Option<(chrono::NaiveDate, u8)>> =
                                std::sync::Mutex::new(None);
                            let already = EARNINGS_SLOT
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .map(|(date, done)| date == advice_report_date && done >= slot)
                                .unwrap_or(false);
                            if !already {
                                if let Some(db) = stock_analysis::database::DatabaseManager::try_get()
                                {
                                    let date_text =
                                        advice_report_date.format("%Y-%m-%d").to_string();
                                    let codes = match db.get_conn() {
                                        Ok(mut conn) => {
                                            stock_analysis::monitor::holding_earnings::ensure_schema(
                                                &mut conn,
                                            )
                                            .ok();
                                            stock_analysis::monitor::holding_earnings::covered_codes(
                                                &mut conn,
                                            )
                                        }
                                        Err(error) => {
                                            log::warn!("[持仓财报] 取连接失败: {error}");
                                            Vec::new()
                                        }
                                    };
                                    if codes.is_empty() {
                                        log::info!("[持仓财报] 无覆盖代码（快照/虚拟仓位皆空）");
                                    } else {
                                        let (written, errors) =
                                            match stock_analysis::monitor::holding_earnings::sync(
                                                &db, &codes,
                                            )
                                            .await
                                            {
                                                Ok(result) => result,
                                                Err(error) => (0, vec![error]),
                                            };
                                        if !errors.is_empty() {
                                            log::warn!(
                                                "[持仓财报] 同步失败 {} 项: {:?}",
                                                errors.len(),
                                                errors
                                            );
                                        }
                                        let mut parts: Vec<String> = Vec::new();
                                        if let Ok(mut conn) = db.get_conn() {
                                            let virtual_tags =
                                                stock_analysis::monitor::holding_earnings::virtual_codes(
                                                    &mut conn,
                                                );
                                            let mut announced_today = 0usize;
                                            for code in &codes {
                                                let Some(period) = stock_analysis::monitor::holding_earnings::latest_income_period(&mut conn, code) else {
                                                    continue;
                                                };
                                                let announced = stock_analysis::monitor::holding_earnings::announced_on(&mut conn, code, &period);
                                                if announced.as_deref() != Some(date_text.as_str()) {
                                                    continue;
                                                }
                                                announced_today += 1;
                                                let Some(metrics) = stock_analysis::monitor::holding_earnings::compute(&mut conn, code, &period) else {
                                                    continue;
                                                };
                                                let advice = stock_analysis::monitor::holding_earnings::advise(&metrics);
                                                let is_virtual = virtual_tags.iter().any(|c| c == code);
                                                let rendered = stock_analysis::monitor::holding_earnings::render(&metrics, &advice, is_virtual);
                                                if let Err(error) = stock_analysis::monitor::holding_earnings::record_report(
                                                    &mut conn, &metrics, &advice, &rendered, false,
                                                ) {
                                                    log::warn!("[持仓财报] 落库失败 {code}: {error}");
                                                }
                                                parts.push(rendered);
                                            }
                                            log::info!(
                                                "[持仓财报] synced_rows={written} announced_today={announced_today} covered={}",
                                                codes.len()
                                            );
                                        }
                                        if parts.is_empty() {
                                            log::info!("[持仓财报] 今晚无新披露，不推送");
                                        } else {
                                            let text = format!(
                                                "【持仓财报 {date_text}】\n\n{}\n\n建议只针对持仓比例，不自动交易；T+1 才能执行。",
                                                parts.join("\n\n")
                                            );
                                            if crate::notify::push_wechat(&text).await {
                                                if let Ok(mut conn) = db.get_conn() {
                                                    for code in &codes {
                                                        if let Some(period) = stock_analysis::monitor::holding_earnings::latest_income_period(&mut conn, code) {
                                                            if stock_analysis::monitor::holding_earnings::announced_on(&mut conn, code, &period).as_deref() == Some(date_text.as_str()) {
                                                                if let Some(metrics) = stock_analysis::monitor::holding_earnings::compute(&mut conn, code, &period) {
                                                                    let advice = stock_analysis::monitor::holding_earnings::advise(&metrics);
                                                                    let _ = stock_analysis::monitor::holding_earnings::record_report(
                                                                        &mut conn, &metrics, &advice, "", true,
                                                                    );
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                                log::info!("[持仓财报] 已推送 {} 只", parts.len());
                                                *EARNINGS_SLOT
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner()) =
                                                    Some((advice_report_date, slot));
                                            } else {
                                                log::warn!("[持仓财报] 推送失败，下一轮重试");
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // 日线+均线（P2 数据基础）：与 trading-authority 门解耦,
                    // 直接用 HistoricalBars 拉最近 30 个交易日、自算 ma5/ma10/ma20/量比。
                    // 代价：这是"自算的第二套口径"，authority 通了若数值不一致需要对齐。
                    if calendar::is_trading_day(advice_report_date)
                        && now_time >= chrono::NaiveTime::from_hms_opt(15, 55, 0).unwrap()
                    {
                        static DAILY_MA_LAST: std::sync::Mutex<Option<chrono::NaiveDate>> =
                            std::sync::Mutex::new(None);
                        let already = DAILY_MA_LAST
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|d| d == advice_report_date)
                            .unwrap_or(false);
                        if !already {
                            if let Some(db) = stock_analysis::database::DatabaseManager::try_get() {
                                let date_text = advice_report_date.format("%Y-%m-%d").to_string();
                                match stock_analysis::monitor::daily_bars_indicators::refresh_daily_bars_and_ma(
                                    &db,
                                    &date_text,
                                    None,
                                )
                                .await
                                {
                                    Ok(report) => {
                                        report.log();
                                        *DAILY_MA_LAST
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner()) =
                                            Some(advice_report_date);
                                    }
                                    Err(error) => log::warn!(
                                        "[日线均线] 失败, 保留重试 date={date_text}: {error}"
                                    ),
                                }
                            } else {
                                log::warn!("[日线均线] 数据库不可用, 本轮跳过");
                            }
                        }
                    }

                    // 全市场日线（2026-10-22，修 B.8）：**不再放在这里**。
                    // 2965 只串行拉取 + 写入本来就要几十分钟到一小时，放在盘后调度链里
                    // 会把后面的块（16:00 明日计划、19:00 复盘）顶住——10-22 实测 15:55
                    // 那班被同类长任务挤到 21:16 才结束。已改为独立任务
                    // `full_universe_bars_loop()`（main 里 spawn）。
                }

                if session == MarketSession::Morning || session == MarketSession::Afternoon {
                    let limit_pool_date = chrono::Local::now().date_naive();
                    let result = tokio::task::spawn_blocking(move || {
                        intraday_market::acquire_intraday_market_inputs(
                            || {
                                let analyzer =
                                    stock_analysis::market_analyzer::MarketAnalyzer::new(None)
                                        .map_err(|error| {
                                            format!("初始化市场分析器失败: {error}")
                                        })?;
                                analyzer
                                    .get_limit_up_observation(limit_pool_date)
                                    .map_err(|error| format!("涨停池获取失败: {error}"))
                            },
                            || {
                                std::thread::sleep(std::time::Duration::from_millis(800));
                                market_data::fetch_scanner_position_quotes()
                            },
                        )
                    })
                    .await;

                    let resolved = intraday_market::resolve_intraday_market_inputs(
                        result.map_err(|error| error.to_string()),
                    );
                    if let Some(error) = resolved.limit_error.as_deref() {
                        log::error!("[盘中监控] 涨停池批次拒绝: {error}");
                    }
                    if let Some(error) = resolved.position_error.as_deref() {
                        log::error!(
                            "[盘中监控][Scanner] consumer_unavailable=scanner_quote_acquisition_failed; 持仓价格检测暂停: {error}"
                        );
                    }
                    if let Some(error) = resolved.task_error.as_deref() {
                        log::error!(
                            "[盘中监控][Scanner] consumer_unavailable=scanner_acquisition_task_failed; 持仓价格检测暂停: {error}"
                        );
                    }
                    let consumer_plan = resolved.consumer_plan();
                    if !consumer_plan.use_limit_data && !consumer_plan.use_position_data {
                        log::error!("[盘中监控] 两路行情均不可用，仅跳过依赖这两路数据的计算");
                    }
                    debug_assert!(consumer_plan.run_independent_jobs);
                    // Keep the original opaque pool and quote observations for
                    // this tick. Vec projections below are display/date-level
                    // inputs only; Detector uses the sealed quote itself.
                    let limit_observation = resolved.limit_stocks;
                    let scanner_position_quotes = resolved.position_quotes;
                    let limit_stocks = limit_observation
                        .as_ref()
                        .map(|observation| observation.stocks().to_vec());
                    let position_quotes = scanner_position_quotes
                        .as_ref()
                        .map(market_data::ScannerPositionQuotes::top_stocks);
                    if let Some(observation) = limit_observation.as_ref() {
                        let evidence = observation.limit_pool_batch().evidence();
                        log::debug!(
                            "[盘中监控] date_pool_only date={} batch_id={} source_at={:?}",
                            observation.trading_date(),
                            evidence.batch_id,
                            evidence.source_at
                        );
                    }

                    {
                        // ▶ 新增：开盘后虚拟记录观察仓位（仅一次）

                        if entry_mode == AirRefuelEntryMode::Confirm
                            && session == MarketSession::Morning
                            && !virtual_observation.is_empty()
                            && virtual_observation.iter().all(|(_, _, p)| *p == 0.0)
                        {
                            log::info!(
                                "[P-05 开盘] 虚拟观察仓位初始化（{}手 × {}只）",
                                confirm_shares / 100,
                                virtual_observation.len()
                            );

                            // 从当前行情中获取这些候选的开盘价/实时价

                            if let Some(position_quotes) = position_quotes.as_ref() {
                                for pos_quote in position_quotes {
                                    for virtual_pos in &mut virtual_observation {
                                        if virtual_pos.0 == pos_quote.code && virtual_pos.2 == 0.0 {
                                            virtual_pos.2 = pos_quote.price;
                                        }
                                    }
                                }
                            }

                            // 补充从limit_stocks中没获取到的价格

                            if let Some(limit_stocks) = limit_stocks.as_ref() {
                                for limit_stock in limit_stocks {
                                    for virtual_pos in &mut virtual_observation {
                                        if virtual_pos.0 == limit_stock.code && virtual_pos.2 == 0.0
                                        {
                                            virtual_pos.2 = limit_stock.price;
                                        }
                                    }
                                }
                            }

                            // v63 (P-04 fix): 兜底拉 LLM 推荐的虚拟观察 codes 真报价

                            //   - 旧 bug: virtual_pos 来自 LLM 文本解析, 但 fill 只查 user holdings/watchlist + 涨停

                            //     限制, LLM 推的非持仓非涨停股 entry_price 永远 0.0 → push_virtual_next_day_review 跳过整条

                            //   - 新: 显式走统一 Gateway 给所有 virtual_observation codes (无持仓关系)

                            let virt_codes: Vec<String> = virtual_observation
                                .iter()
                                .filter(|(_, _, p)| *p == 0.0)
                                .map(|(c, _, _)| c.clone())
                                .collect();

                            if !virt_codes.is_empty() {
                                let virt_quotes =
                                    crate::blocking_market_data::run_blocking_market_data(
                                        "P-05 virtual observation quotes",
                                        move || market_data::fetch_realtime_quotes(&virt_codes),
                                    )
                                    .await;
                                match virt_quotes {
                                    Ok(virt_quotes) => {
                                        for quote in virt_quotes {
                                            for virtual_pos in &mut virtual_observation {
                                                if virtual_pos.0 == quote.code
                                                    && virtual_pos.2 == 0.0
                                                {
                                                    virtual_pos.2 = quote.price;
                                                }
                                            }
                                        }
                                    }
                                    Err(error) => {
                                        log::error!("[P-05 开盘] 虚拟观察报价批次拒绝: {}", error);
                                    }
                                }
                            }

                            // v58: 持久化虚拟观察快照 (保留旧逻辑)

                            if !virtual_snapshot_persisted {
                                let mut records: Vec<VirtualObservationRecord> = Vec::new();

                                let today = chrono::Local::now().format("%Y-%m-%d").to_string();

                                for (code, name, price) in &virtual_observation {
                                    if *price > 0.0 {
                                        records.push(VirtualObservationRecord {
                                            entry_date: today.clone(),

                                            code: code.clone(),

                                            name: name.clone(),

                                            entry_price: *price,

                                            shares: confirm_shares,

                                            entry_mode: "confirm".to_string(),
                                        });
                                    }
                                }

                                if !records.is_empty() {
                                    match persist_virtual_observation_snapshot(&records) {
                                        Ok(()) => virtual_snapshot_persisted = true,
                                        Err(error) => {
                                            log::error!(
                                                "[虚拟观察仓] confirm 快照批次拒绝: {}",
                                                error
                                            )
                                        }
                                    }
                                }
                            }

                            // v58: 改用 v12 §14.5 P-05 dispatcher (替代内联 lines.join)

                            let hhmm = chrono::Local::now().format("%H:%M").to_string();

                            let total_amount: f64 = virtual_observation
                                .iter()
                                .filter(|(_, _, p)| *p > 0.0)
                                .map(|(_, _, p)| p * confirm_shares as f64)
                                .sum();

                            let _ = push_templates::dispatch_virtual_watch_daily(
                                &hhmm,
                                &virtual_observation,
                                confirm_shares,
                            )
                            .await;

                            log::info!(
                                "[P-05 开盘] 虚拟观察仓位已推送（合计 ¥{:.0}）",
                                total_amount
                            );
                        }

                        // 首板/二板/三板识别：全市场涨停池，各自独立消息，每只仅推一次

                        if let Some(limit_stocks) =
                            limit_stocks.as_ref().filter(|stocks| !stocks.is_empty())
                        {
                            let mut need_lookup: Vec<(String, String)> = Vec::new();

                            for s in limit_stocks {
                                if board_notified.contains(&s.code) {
                                    continue;
                                }

                                if !board_level_cache.contains_key(&s.code) {
                                    need_lookup.push((s.code.clone(), s.name.clone()));
                                }
                            }

                            if !need_lookup.is_empty() {
                                let need_lookup: Vec<(String, String)> =
                                    need_lookup.into_iter().take(40).collect();

                                let looked_up = tokio::task::spawn_blocking(move || {
                                    market_data::lookup_board_level_batch(&need_lookup)
                                })
                                .await;

                                match looked_up {
                                    Ok(Ok(levels)) => board_level_cache.extend(levels),
                                    Ok(Err(error)) => {
                                        log::error!("[连板识别] 数据批次拒绝: {}", error)
                                    }
                                    Err(error) => {
                                        log::error!("[连板识别] 后台任务失败: {}", error)
                                    }
                                }
                            }

                            let mut first_lines: Vec<String> = Vec::new();

                            let mut second_lines: Vec<String> = Vec::new();

                            let mut third_lines: Vec<String> = Vec::new();

                            let missing_main_flow = limit_stocks
                                .iter()
                                .filter(|stock| stock.main_net_yi.is_none())
                                .count();
                            if missing_main_flow > 0 {
                                log::warn!(
                                    "[涨停板] {} 行缺少主力净流，排除在主力排序之外",
                                    missing_main_flow
                                );
                            }
                            let mut sorted_limits: Vec<_> = limit_stocks
                                .iter()
                                .filter(|stock| stock.main_net_yi.is_some())
                                .cloned()
                                .collect();

                            sorted_limits.sort_by(|a, b| {
                                b.main_net_yi
                                    .partial_cmp(&a.main_net_yi)
                                    .unwrap_or(std::cmp::Ordering::Equal)
                            });

                            for s in sorted_limits.iter().take(50) {
                                let level = match board_level_cache.get(&s.code) {
                                    Some(v) => *v,

                                    None => continue,
                                };

                                if !board_notified.insert(s.code.clone()) {
                                    continue;
                                }

                                let main_flow = s
                                    .main_net_yi
                                    .map(|value| format!("{value:+.2}亿"))
                                    .unwrap_or_else(|| "暂无".to_string());
                                let volume_ratio = s
                                    .volume_ratio
                                    .map(|value| format!("{value:.1}"))
                                    .unwrap_or_else(|| "暂无".to_string());
                                let row = format!(
                                    "  {}({}) 主力{} 量比{} {:+.1}%",
                                    s.name, s.code, main_flow, volume_ratio, s.change_pct,
                                );

                                match level {
                                    1 => first_lines.push(row),

                                    2 => second_lines.push(row),

                                    _ => third_lines.push(row),
                                }
                            }

                            let ts = chrono::Local::now().format("%H:%M").to_string();
                            // MU-limit-boards counted (2026-09-20): binding 锚定
                            // 本地业务日 (盘中 tick 与 ts 同源; 与 I-01 盘中
                            // 轮动同形态)。
                            let business_date = chrono::Local::now().date_naive();

                            if !first_lines.is_empty() {
                                push_templates::push_limit_boards_counted(
                                    business_date,
                                    push_templates::LimitBoardsShape::First,
                                    &ts,
                                    &first_lines,
                                )
                                .await;
                            }

                            if !second_lines.is_empty() {
                                push_templates::push_limit_boards_counted(
                                    business_date,
                                    push_templates::LimitBoardsShape::Second,
                                    &ts,
                                    &second_lines,
                                )
                                .await;
                            }

                            if !third_lines.is_empty() {
                                push_templates::push_limit_boards_counted(
                                    business_date,
                                    push_templates::LimitBoardsShape::ThirdPlus,
                                    &ts,
                                    &third_lines,
                                )
                                .await;
                            }
                        }

                        // 主力排名（仅在真实涨停池可用时排序）

                        // A2 (2026-08-31): 盘中批量资金流 overlay — 上游 RealtimeQuotes
                        // 视图无主力净流字段 (delegate 5 字段), ProviderTopNRankings 盘中
                        // 不 admit。按 code 提取最近已发布的分钟主力净额，缺失的票跳过。
                        // volume_ratio 上游无实时视图, vol_burst 保持 A1 哨兵静默。
                        let flow_codes = scanner_position_quotes
                            .as_ref()
                            .map(|observation| observation.requested().to_vec())
                            .unwrap_or_default();
                        // Early quotes remain display inputs. Scanner acquires
                        // one complete original batch after all preceding awaits.
                        let (flow_overlay, fresh_scanner_quotes) =
                            intraday_market::acquire_scanner_quotes_after_overlay(
                                fetch_flow_overlay(flow_codes),
                                move || {
                                    intraday_market::scanner_window_open_at(
                                        chrono::Utc::now(),
                                        limit_pool_date,
                                    )
                                },
                                market_data::fetch_scanner_position_quotes,
                            )
                            .await;
                        let scanner_position_quotes = match fresh_scanner_quotes {
                            Ok(quotes) => Some(quotes),
                            Err(error) => {
                                log::warn!("[盘中监控][Scanner] consumer_unavailable=scanner_quote_refresh_failed; 持仓价格检测暂停: {error}");
                                None
                            }
                        };
                        // Only this fresh sealed quote supplies realtime
                        // price/change; date-level pools cannot replace it.
                        let mut stock_map = std::collections::HashMap::new();
                        if let Some(observation) = scanner_position_quotes.as_ref() {
                            log::debug!(
                                "[盘中监控][Scanner] requested_positions={} admitted_quotes={}",
                                observation.requested().len(),
                                observation.quotes().len()
                            );
                            for quote in observation.quotes() {
                                stock_map.insert(quote.code().to_owned(), quote);
                            }
                        }

                        let mut ranked = limit_stocks.as_ref().map(|stocks| {
                            stocks
                                .iter()
                                .filter_map(|stock| {
                                    overlay_net_yi(&flow_overlay, stock).map(|flow| (stock, flow))
                                })
                                .collect::<Vec<_>>()
                        });

                        if let Some(ranked) = ranked.as_mut() {
                            ranked.sort_by(|(_, av), (_, bv)| {
                                bv.partial_cmp(av).unwrap_or(std::cmp::Ordering::Equal)
                            });
                        }

                        let total_ranked = ranked.as_ref().map(Vec::len);

                        // 持仓遍历：信号融合（不再单独推送每条事件）

                        for (code, quote) in &stock_map {
                            // Read-only work can also take time. The UTC check
                            // occurs after this lookup and the quote refresh,
                            // immediately before any transition or Detector use.
                            let t1_locked = match stock_analysis::portfolio::is_t1_locked(code) {
                                Ok(v) => v,
                                Err(e) => {
                                    log::warn!(
                                        "[t+1] is_t1_locked({}) 失败: {} — 按锁定处理",
                                        code,
                                        e
                                    );
                                    true
                                }
                            };
                            let rank = ranked
                                .as_ref()
                                .and_then(|rows| rows.iter().position(|(r, _)| r.code == *code))
                                .map(|position| position + 1);
                            if !intraday_market::scanner_window_open_at(
                                chrono::Utc::now(),
                                limit_pool_date,
                            ) {
                                log::warn!("[盘中监控][Scanner] consumer_unavailable=scanner_continuous_session_closed; 本轮持仓价格检测暂停");
                                break;
                            }
                            let checked = match scanner.validate_admitted_quote(quote) {
                                Ok(checked) => checked,
                                Err(reason) => {
                                    log::warn!(
                                        "[盘中监控][Scanner] consumer_unavailable={} code={} provider={:?} batch_id={} source_at={} observed_at={}; 原状态保留",
                                        reason.reason_code(), code, quote.evidence().provider,
                                        quote.evidence().batch_id, quote.source_at(), quote.observed_at()
                                    );
                                    continue;
                                }
                            };
                            let s = stock_analysis::market_data::TopStock {
                                code: checked.code().to_owned(),
                                name: checked.name().to_owned(),
                                price: checked.price(),
                                change_pct: checked.change_percent(),
                                volume_ratio: None,
                                main_net_yi: None,
                            };
                            // 告警源修复 (2026-08-31): 上游 quote 合同暂不携带量比/主力净流
                            // (两数据源 limit_up.rs:186 / project_top_stock_batch 硬编码 None)。
                            // 缺失时不再 continue 整只股票 —— limit_up/limit_down/board_break
                            // 不依赖这两项, 照常检测。A2: 主力净流取 MoneyFlows overlay
                            // 的已接纳真实值，缺失保持 None 并只跳过依赖它的信号。
                            // volume_ratio 上游无实时视图 (RealtimeQuotes 5 字段 /
                            // ProviderTopNRankings 盘中不 admit), vol_burst 保持静默。
                            // 量比缺失是静态事实 (数据源硬编码 None) 而非事件, 打 debug 避免
                            // 每 tick × 每股刷屏; 主力净流缺失才是事件性 (overlay 失败),
                            // 保留 warn。
                            let main_net_yi = overlay_net_yi(&flow_overlay, &s);
                            let volume_ratio = s.volume_ratio;
                            if s.volume_ratio.is_none() {
                                log::debug!(
                                    "[盘中监控] {}({}) 缺少量比 (上游无实时视图), 量比信号静默跳过",
                                    s.name,
                                    s.code
                                );
                            }
                            if s.main_net_yi.is_none() && !flow_overlay.contains_key(code) {
                                log::warn!(
                                    "[盘中监控] {}({}) 缺少主力净流 (MoneyFlows 无此股), 净流入/净流出信号静默跳过",
                                    s.name,
                                    s.code
                                );
                            }

                            // The existing 9.5%/1.1 diagnostics are not qualified
                            // board/price-limit evidence. This quote gate checks
                            // price consumption only; D17 remains Unknown.
                            let is_limit_up = s.change_pct >= 9.5;

                            let prev_was_limit = was_limit_up.contains(code);

                            // 状态追踪

                            if is_limit_up {
                                was_limit_up.insert(code.clone());
                            } else {
                                was_limit_up.remove(code);
                            }

                            let snap = StockSnapshot {
                                code: s.code.clone(),

                                name: s.name.clone(),

                                price: s.price,

                                change_pct: s.change_pct,

                                volume_ratio,

                                main_net_yi,

                                limit_up_price: Some(s.price * 1.1),

                                was_limit_up: prev_was_limit,

                                t1_locked,
                            };

                            // 信号收集 + 突变检测

                            let mut signals: Vec<Signal> = Vec::new();

                            let mut emergency_note = String::new();

                            for mut e in detector.scan_stock(&snap) {
                                signal_count += 1;

                                // G5a (2026-08-20 spec §5): 同步归因, 2s 预算,
                                // 失败出声不折叠; ai_decision 随审计落库
                                // ({failure:?} 用 Debug 格式 — AttributionFailure 是否实现
                                // Display 未承诺, Debug 恒可用)
                                if let Err(failure) =
                                    stock_analysis::monitor::attribution::apply_attribution(&mut e)
                                {
                                    log::warn!("[G5a] attribution failed: {failure:?}");
                                }
                                if let Err(error) =
                                    stock_analysis::monitor::alert_log::append_jsonl(&e)
                                {
                                    log::warn!("[G5a] alert audit append failed: {error:?}");
                                }

                                let (dir, strength) = match e.category {
                                    AlertCategory::LimitUp | AlertCategory::MainInflow => {
                                        (1.0, 80.0)
                                    }

                                    AlertCategory::LimitDown | AlertCategory::MainOutflow => {
                                        (-1.0, 80.0)
                                    }

                                    AlertCategory::VolBurst => (1.0, 60.0),

                                    AlertCategory::BoardBreak => (-1.0, 90.0),

                                    _ => (0.0, 40.0),
                                };

                                signals.push(Signal::new(
                                    match e.category {
                                        AlertCategory::MainInflow | AlertCategory::MainOutflow => {
                                            SignalSource::FundFlow
                                        }

                                        _ => SignalSource::Technical,
                                    },
                                    dir,
                                    strength,
                                    0.0,
                                ));

                                // 突变检测：仅记录状态，不单独推送

                                if matches!(e.category, AlertCategory::BoardBreak) {
                                    emergency_note = "⚠️ 炸板！".to_string();
                                }

                                // BR-192: in-memory alerts have no durable lifecycle
                                // owner, so every alert category stays fail-closed.
                                if !matches!(
                                    e.category,
                                    AlertCategory::LimitUp | AlertCategory::LimitDown
                                ) {
                                    if let Some(ev) = state_machine.process(e) {
                                        alert_count += 1;
                                        reject_unbound_alert_delivery(&ev);
                                    }
                                }
                            }

                            // 信号融合

                            let resonance = if signals.is_empty() {
                                0.0
                            } else {
                                fusion.resonance(&signals)
                            };

                            let recommend = fusion.recommend(resonance);

                            // 涨停/跌停突变一次推送（走状态机防重复）

                            if is_limit_up || s.change_pct <= -9.5 {
                                let event = AlertEvent {
                                    level: if s.change_pct <= -9.5 {
                                        AlertLevel::Emergency
                                    } else {
                                        AlertLevel::Important
                                    },

                                    category: if s.change_pct <= -9.5 {
                                        AlertCategory::LimitDown
                                    } else {
                                        AlertCategory::LimitUp
                                    },

                                    code: code.clone(),

                                    name: s.name.clone(),

                                    message: if s.change_pct <= -9.5 {
                                        format!("{} 跌停 {:.1}%", s.name, s.change_pct)
                                    } else {
                                        format!("{} 涨停 {:.1}%", s.name, s.change_pct)
                                    },

                                    detail: AlertDetail {
                                        price: Some(s.price),

                                        change_pct: Some(s.change_pct),

                                        volume_ratio: s.volume_ratio,

                                        main_flow_yi: s.main_net_yi,

                                        threshold: None,

                                        news_title: None,

                                        news_summary: None,

                                        news_importance: None,

                                        ai_decision: None,

                                        t1_locked,

                                        extra: rank.zip(total_ranked).map(|(r, total)| {
                                            format!(
                                                "主力排名 {}/{} | 共振{:.0} {}",
                                                r, total, resonance, recommend
                                            )
                                        }),
                                    },

                                    triggered_at: chrono::Local::now(),
                                    routed_external_id: None,
                                };

                                if let Some(ev) = state_machine.process(event) {
                                    alert_count += 1;

                                    reject_unbound_alert_delivery(&ev);
                                }
                            }

                            // BR-192: the in-memory board-break transition has no
                            // durable occurrence owner and cannot authorize delivery.
                            if !emergency_note.is_empty() {
                                log::warn!(
                                    "[炸板][BR-192] capability_unavailable=holding_event_counted_binding_unavailable; \
                                     external delivery disabled code={} event={}",
                                    code,
                                    AlertCategory::BoardBreak.key()
                                );
                            }

                            if resonance.abs() > 30.0 {
                                log::info!(
                                    "[信号融合] {}({}) 共振={:0} 建议={}",
                                    s.name,
                                    code,
                                    resonance,
                                    recommend
                                );
                            }

                            // v19.13: 移除原来的做T推送 (line 2827-2834)

                            // 旧: 对 limit_stocks (涨停股 Top 10) ∩ our_codes (持仓+watchlist) 推

                            // 问题: 涨停股很少是持仓 (持仓 6 只, 涨停 Top 10 通常不重叠), 即使重叠也包括 watchlist

                            // 新: 下方 "持仓专属做T扫描" 才是真路径

                            // 这里只保留 signal_count + alert_count, 不推做T
                        }

                        // BR-151 / BR-153: user-confirmed holdings + Magic TDX-only
                        // evidence. This path emits reverse-T observations, not orders.
                        if last_t0_scan.elapsed().as_secs() >= 30 {
                            match prepare_t0_messages().await {
                                Ok(messages) => {
                                    let mut outcomes = Vec::with_capacity(messages.len());
                                    for prepared in messages {
                                        log::info!(
                                            "[做T-持仓][BR-153][BR-192] evaluated code={} decision={} first_line={}",
                                            prepared.code,
                                            prepared
                                                .binding
                                                .schedule_occurrence_identity()
                                                .get(..12)
                                                .unwrap_or(
                                                    prepared
                                                        .binding
                                                        .schedule_occurrence_identity()
                                                ),
                                            prepared.text.lines().nth(1).unwrap_or("")
                                        );
                                        let presentation_token =
                                            match presentation_registry::acquire_token(
                                                "T-05-t0-advice",
                                                notify::PushKind::T0Advice,
                                                "t0_dispatcher",
                                                "render_t0_advice",
                                            ) {
                                                Ok(token) => token,
                                                Err(reason) => {
                                                    log::error!(
                                                    "[做T-持仓][BR-196] presentation token rejected code={} reason={}",
                                                    prepared.code,
                                                    reason
                                                );
                                                    outcomes
                                                        .push(notify::PushOutcome::Denied(reason));
                                                    continue;
                                                }
                                            };
                                        // 2026-10-16: 推送前提取跟踪元数据 (binding 随后 move 进推送).
                                        let advice_tracking_meta = (
                                            prepared
                                                .binding
                                                .schedule_occurrence_identity()
                                                .to_owned(),
                                            prepared
                                                .binding
                                                .business_date()
                                                .format("%Y-%m-%d")
                                                .to_string(),
                                            prepared.code.clone(),
                                        );
                                        let outcome = notify::push_counted_with_binding(
                                            presentation_token,
                                            &prepared.text,
                                            None,
                                            prepared.binding,
                                        )
                                        .await;
                                        let pushed = matches!(
                                            outcome,
                                            notify::PushOutcome::Pushed
                                                | notify::PushOutcome::Deduped
                                        );
                                        if !pushed {
                                            log::error!(
                                                "[BR-116][BR-153] 做T投递未确认 code={} outcome={:?}",
                                                prepared.code,
                                                outcome
                                            );
                                        } else {
                                            // 2026-10-16: 建议执行跟踪落行 (best-effort,
                                            // 失败不影响推送; 执行结果后续回填).
                                            let (occurrence, business_date, code) =
                                                advice_tracking_meta;
                                            match stock_analysis::database::DatabaseManager::try_get() {
                                                Some(db) => match db.get_conn() {
                                                    Ok(mut conn) => {
                                                        if let Err(error) = stock_analysis::database::advice_outcome_tracking::record_advice_push(
                                                            &mut *conn,
                                                            &occurrence,
                                                            &business_date,
                                                            "T0Advice",
                                                            &code,
                                                            &chrono::Utc::now().to_rfc3339(),
                                                        ) {
                                                            log::warn!(
                                                                "[建议跟踪] 落库失败(不影响推送) code={code} error={error}"
                                                            );
                                                        }
                                                    }
                                                    Err(error) => log::warn!(
                                                        "[建议跟踪] 连接不可用(不影响推送) code={code} error={error}"
                                                    ),
                                                },
                                                None => log::warn!(
                                                    "[建议跟踪] DatabaseManager 未初始化(不影响推送) code={code}"
                                                ),
                                            }
                                        }
                                        outcomes.push(outcome);
                                    }
                                    if t0_delivery_outcomes_confirmed(&outcomes) {
                                        last_t0_scan = std::time::Instant::now();
                                    }
                                }
                                Err(error) => log::error!(
                                    "[做T-持仓][BR-153] 数据批次拒绝，保留立即重试资格: {}",
                                    error
                                ),
                            }
                        }

                        // 产业链扫描已统一到 news_monitor_loop 的 8:00-22:00 窗口调度，

                        // 此处不再重复（避免盘中 monitor_loop 与 news_monitor_loop 双跑双推）。

                        // v19.12: 盘面走向 (R-02 盘中简版) + 涨停产业链 (R-03 盘中简版) — 每 5 分钟硬推
                        // b013 P1-10: 改用独立 last_market_view 计时器
                        if last_market_view.elapsed().as_secs() >= 300 {
                            let market_view =
                                tokio::task::spawn_blocking(|| -> Result<String, String> {
                                    let batch =
                                        stock_analysis::data_gateway::BoardDataGateway::new()
                                            .day1_flows_blocking(
                                                stock_analysis::data_gateway::BoardKind::Concept,
                                                10,
                                            )
                                            .map_err(|error| {
                                                format!("盘中概念板块主力净流入样本失败: {error}")
                                            })?;
                                    render_board_flow_market_view(
                                        &batch,
                                        &chrono::Local::now().format("%H:%M").to_string(),
                                    )
                                })
                                .await;

                            match market_view {
                                Ok(Ok(text)) if !text.is_empty() => {
                                    // 2026-09-20: R-02 升级 counted 持久投递
                                    // (MU-intraday-market)。每时间槽独立 occurrence;
                                    // Rolling 900s 全局头镜像旧 L4 冷却 (5 分钟循环
                                    // 实际每 15 分钟一推)。失败 retry_authorized=false
                                    // — 5 分钟循环新渲染重试即进程内补偿, durable
                                    // 不补发过时时间戳卡 (防全天失败重启 flood)。
                                    let view_hhmm =
                                        chrono::Local::now().format("%H:%M").to_string();
                                    let view_date = chrono::Local::now().date_naive();
                                    let outcome =
                                        match push_templates::build_intraday_counted_binding(
                                            view_date,
                                            push_templates::IntradayProducer::MarketView {
                                                hhmm: view_hhmm,
                                            },
                                            &text,
                                        )
                                        .and_then(
                                            |binding| {
                                                crate::presentation_registry::acquire_token(
                                                    "I-01-intraday-market",
                                                    notify::PushKind::IntradayMarket,
                                                    "intraday_market_dispatcher",
                                                    "render_intraday_market",
                                                )
                                                .map(|token| (token, binding))
                                            },
                                        ) {
                                            Ok((token, binding)) => {
                                                crate::notify::push_counted_with_binding(
                                                    token, &text, None, binding,
                                                )
                                                .await
                                            }
                                            Err(reason) => {
                                                log::error!(
                                                "[BR-116][BR-196] 盘中盘面 counted 准备失败: {reason}"
                                            );
                                                crate::notify::PushOutcome::Denied(reason)
                                            }
                                        };
                                    if periodic_delivery_confirmed(&outcome) {
                                        last_market_view = std::time::Instant::now();
                                    } else {
                                        log::error!(
                                            "[BR-116] 盘中盘面投递未确认，保留到期状态: {:?}",
                                            outcome
                                        );
                                    }
                                }
                                Ok(Ok(_)) => {
                                    log::info!("[盘中盘面] 板块榜真实空结果，跳过");
                                    last_market_view = std::time::Instant::now();
                                }
                                Ok(Err(error)) => log::error!("[盘中盘面] 数据批次拒绝: {}", error),
                                Err(error) => log::error!("[盘中盘面] 后台任务失败: {}", error),
                            }
                        }

                        // ═══════════════════════════════════════════════════════════════

                        // v34: I-03 涨停扩散与板块补涨 (15 min 周期, 与 v18 LimitBoards 互补)

                        //   - 数据源: limit_up_stocks + chain_mapper 板块归类

                        //   - 模板: render_industry_chain_intraday (主链 + 龙头 + 补涨候选)

                        //   - 静默: 涨停池空时短路

                        //   - 与 v18 LimitBoards (首板/二板/三板 split) 互补不冲突

                        // ═══════════════════════════════════════════════════════════════

                        if last_industry_chain_intraday.elapsed().as_secs() >= 900 {
                            // v41: 读共享 banner

                            if let Some(banner) = current_banner_for("I-03 industry chain") {
                                let hhmm = chrono::Local::now().format("%H:%M").to_string();
                                if push_templates::dispatch_industry_chain_intraday_periodic(
                                    &hhmm, &banner,
                                )
                                .await
                                {
                                    last_industry_chain_intraday = std::time::Instant::now();
                                } else {
                                    log::error!(
                                    "[I-03][BR-091] dispatcher did not confirm delivery; timer not advanced"
                                );
                                }
                            }
                        }

                        // ═══════════════════════════════════════════════════════════════

                        // v38: I-04 持仓操作建议 (30 min 周期, v12 §14.5 冷却 30 min/票)

                        //   - 遍历当前持仓, 用 cost/hard_stop 生成 plan

                        //   - 简化版: 涨幅 >5% 减仓, <-3% 加仓, 否则持有

                        //   - 真实意图: 接入 decision::evaluate_holding (v12.2 规划)

                        //   - 静默: 无持仓时短路

                        // ═══════════════════════════════════════════════════════════════

                        if holding_plan_schedule.begin_if_due(
                            chrono::Utc::now()
                                .with_timezone(
                                    &chrono::FixedOffset::east_opt(8 * 60 * 60)
                                        .expect("valid Shanghai offset"),
                                )
                                .date_naive(),
                            std::time::Instant::now(),
                        ) {
                            let report = holding_plan::dispatch_tick(current_banner_for(
                                "I-04 holding plan",
                            ))
                            .await;
                            for failure in report.failures {
                                log::error!("[I-04][T-03] {failure}");
                            }
                            if report.physically_accepted != 0 {
                                log::info!(
                                    "[T-03] physical Accepted and locally drained: {}",
                                    report.physically_accepted
                                );
                            }
                        }

                        // ═══════════════════════════════════════════════════════════════

                        // 2026-08-07 审计接入 (A 组孤儿): I-09 板块 TOP + I-09A 量价反向。
                        // 原实现 (push_templates) 数据源/渲染/token 完整但生产零调度 —
                        // 运行时接入, 60 min 周期 (fetch_board_ranking 实时数据,
                        // 板块异动需新闻归因文本, 空快讯 → 空文本兜底模式)。

                        // I-09 板块 TOP: 板块涨跌排行 TOP5 (f3=涨幅榜)

                        if last_sector_top.elapsed().as_secs() >= 3600 {
                            let hhmm = chrono::Local::now().format("%H:%M").to_string();

                            if push_templates::dispatch_sector_top_daily(&hhmm).await {
                                last_sector_top = std::time::Instant::now();
                            } else {
                                // 2026-08-07: 失败也推进计时器 — 数据源不可用
                                // (上游 BoardDataGateway 合同缺口实证) 每 30s 重试
                                // 轰炸日志, 改 1 小时后重试 (成功恢复时效可接受)。
                                last_sector_top = std::time::Instant::now();
                                log::warn!(
                                    "[I-09] dispatcher did not confirm; 1 小时后重试 (失败节流)"
                                );
                            }
                        }

                        // I-09A 量价反向: 板块异动无新闻归因 → 推送 (仅异动, 空归因说明)

                        if last_sector_anomaly.elapsed().as_secs() >= 3600 {
                            use stock_analysis::data_gateway::{
                                GatewayBatch, GlobalNewsGateway, GlobalNewsProvider,
                            };
                            let news_text = match GlobalNewsGateway::new()
                                .global_news(GlobalNewsProvider::Cailianpress, 20)
                                .await
                            {
                                Ok(GatewayBatch::Available { records, .. })
                                    if !records.is_empty() =>
                                {
                                    records
                                        .iter()
                                        .take(10)
                                        .map(|r| r.title.clone())
                                        .collect::<Vec<_>>()
                                        .join("; ")
                                }
                                _ => String::new(),
                            };
                            let hhmm = chrono::Local::now().format("%H:%M").to_string();

                            if push_templates::dispatch_sector_anomaly_daily(&hhmm, &news_text)
                                .await
                            {
                                last_sector_anomaly = std::time::Instant::now();
                            } else {
                                // 2026-08-07: 同 I-09 — 失败也推进计时器 (1 小时重试节流)。
                                last_sector_anomaly = std::time::Instant::now();
                                log::warn!(
                                    "[I-09A] dispatcher did not confirm; 1 小时后重试 (失败节流)"
                                );
                            }
                        }

                        // ═══════════════════════════════════════════════════════════════

                        // v44 + v54 + v60: T-14/T-15 trade_pipeline 调度 (F8 拆分)

                        //   - T-14 (15 min) 调 dispatch_trade_pipeline_orders (只 order events)

                        //   - T-15 (5 min) 调 dispatch_trade_pipeline_fills (只 fill events)

                        //   - 拆分后 5 min T-15 不会再扫 order events (旧 bug 3x 工作量)

                        //   - 沙箱: trade_pipeline 空, 静默短路

                        //   - 真实 intent: broker 委托/成交回报 event

                        if push_templates::trade_event_source_registered()
                            && last_post_fixed_order.elapsed().as_secs() >= 900
                        {
                            let hhmm = chrono::Local::now().format("%H:%M").to_string();
                            match current_banner_for("T-14 trade pipeline") {
                                Some(banner) => {
                                    if push_templates::dispatch_trade_pipeline_orders_periodic(
                                        &hhmm, &banner,
                                    )
                                    .await
                                    {
                                        last_post_fixed_order = std::time::Instant::now();
                                    }
                                }
                                None => log::error!("[T-14][BR-108] banner unavailable"),
                            }
                        }

                        if push_templates::trade_event_source_registered()
                            && last_post_fixed_fill.elapsed().as_secs() >= 300
                        {
                            let hhmm = chrono::Local::now().format("%H:%M").to_string();
                            match current_banner_for("T-15 trade pipeline") {
                                Some(banner) => {
                                    if push_templates::dispatch_trade_pipeline_fills_periodic(
                                        &hhmm, &banner,
                                    )
                                    .await
                                    {
                                        last_post_fixed_fill = std::time::Instant::now();
                                    }
                                }
                                None => log::error!("[T-15][BR-108] banner unavailable"),
                            }
                        }

                        // ═══════════════════════════════════════════════════════════════

                        // v46 + v59: T-16 ST 涨跌幅变更 (开盘 9:30 一次/票/日)

                        //   - 新规 2026-07-06: 主板 ST/*ST 5%→10%

                        //   - v59 修复: 真正调 dispatch_st_price_limit_changed (F2 死代码修复)

                        //   - 真实数据源: portfolio.get_st_positions() (is_st/star_st 暂写死, broker 接入后真接)

                        // ═══════════════════════════════════════════════════════════════

                        if !st_price_pushed {
                            let now_time = chrono::Local::now().time();

                            let st_trigger = chrono::NaiveTime::from_hms_opt(9, 30, 0).unwrap();

                            if now_time >= st_trigger {
                                match dispatch_st_price_limit_batch("09:30").await {
                                    Ok(count) => {
                                        st_price_pushed = true;
                                        log::info!("[T-16] ST 涨跌幅变更已推 {count} 只持仓");
                                    }
                                    Err(error) => {
                                        log::error!("[T-16] real-data batch rejected: {error}");
                                    }
                                }
                            }
                        }

                        // ═══════════════════════════════════════════════════════════════

                        // v47 + v59: T-17 ETF 收盘集合竞价 (14:57 一次)

                        //   - 新规 2026-07-06: 上交所基金收盘 14:57-15:00 集合竞价

                        //   - v59 修复: 真正调 dispatch_etf_closing_call_auction (F2 死代码修复)

                        //   - 真实数据源: portfolio ETF 持仓 + 集合竞价行情 (后续 PR)

                        // ═══════════════════════════════════════════════════════════════

                        // 2026-08-07 审计接入: T-12 尾盘提示 (14:55-14:57, 每日一次)。
                        // 原 render_close_call 模板无生产调度 — 现走 counted 投递
                        // (跳水票才推)。成功才封口, 失败保留当日重试。
                        if !close_call_pushed {
                            let now_time = chrono::Local::now().time();

                            let close_call_trigger =
                                chrono::NaiveTime::from_hms_opt(14, 55, 0).unwrap();

                            if now_time >= close_call_trigger {
                                if let Some(banner) = current_banner_for("T-12 close call") {
                                    match prepare_close_call_messages(&banner).await {
                                        Ok(messages) => {
                                            let mut confirmed = true;
                                            for prepared in messages {
                                                let token = match crate::presentation_registry::acquire_token(
                                                    "T-12-close-call",
                                                    PushKind::CloseCall,
                                                    "close_call_dispatcher",
                                                    "render_close_call",
                                                ) {
                                                    Ok(token) => token,
                                                    Err(reason) => {
                                                        log::error!(
                                                        "[T-12][BR-196] token rejected code={} reason={}",
                                                        prepared.code,
                                                        reason
                                                    );
                                                        confirmed = false;
                                                        continue;
                                                    }
                                                };
                                                let outcome = notify::push_counted_with_binding(
                                                    token,
                                                    &prepared.text,
                                                    None,
                                                    prepared.binding,
                                                )
                                                .await;
                                                if !matches!(
                                                    outcome,
                                                    notify::PushOutcome::Pushed
                                                        | notify::PushOutcome::Deduped
                                                ) {
                                                    log::error!(
                                                    "[T-12][BR-116] 尾盘提示投递未确认 code={} outcome={:?}",
                                                    prepared.code,
                                                    outcome
                                                );
                                                    confirmed = false;
                                                } else {
                                                    log::info!(
                                                        "[T-12] delivered code={} outcome={:?}",
                                                        prepared.code,
                                                        outcome
                                                    );
                                                }
                                            }
                                            if confirmed {
                                                close_call_pushed = true;
                                            } else {
                                                log::error!(
                                                    "[T-12][BR-091] dispatcher did not confirm; retry kept"
                                                );
                                            }
                                        }
                                        Err(error) => log::error!(
                                            "[T-12] 尾盘提示批次拒绝, 保留重试资格: {error}"
                                        ),
                                    }
                                }
                            }
                        }

                        if !etf_closing_pushed {
                            let now_time = chrono::Local::now().time();

                            let etf_trigger = chrono::NaiveTime::from_hms_opt(14, 57, 0).unwrap();

                            if now_time >= etf_trigger {
                                // BR-105: ETF 持仓 + 集合竞价真实 producer 尚未接入。
                                // 保持显式禁用，禁止用固定名称/代码制造生产报告。
                                etf_closing_pushed = true;
                                log::error!("[T-17][BR-105] disabled=no_etf_auction_producer");
                            }
                        }
                    }
                }

                if session == MarketSession::AfterHours {
                    break;
                }

                if session == MarketSession::LunchBreak {
                    log::info!("[午休] 暂停扫描");

                    tokio::time::sleep(tokio::time::Duration::from_secs(90 * 60)).await;

                    continue;
                }

                tokio::time::sleep(tokio::time::Duration::from_secs(poll_secs)).await;
            }

            // BR-192: the legacy close summary flattened market/account facts
            // and discarded their immutable source identities. Skip before the
            // duplicate index/portfolio/T+1 acquisitions.
            log::warn!(
                "[收盘总结][BR-192] capability_unavailable=close_summary_daily_report_counted_binding_unavailable; \
                 skipped before index, portfolio, and T+1 acquisition"
            );

            log::warn!(
                "[持仓汇总][BR-192] capability_unavailable=position_summary_binding_unavailable; \
                 real positions lack a <=30s provider capture/account batch and paper positions \
                 lack an immutable portfolio snapshot with complete ordered quote evidence"
            );

            log::warn!(
                "[收盘复盘][BR-103][BR-192] capability_unavailable=close_review_account_binding_unavailable; \
                 skipped before report construction"
            );

            // 盘后独立维度：优选次日候选（最多 5 只，达不到阈值可少推/不推），强调可解释性，不复用盘中量能信号口径。

            // v57: 改用 A-08 TomorrowWatch PushKind (合并 OptimalClose)

            log::warn!("[盘后][BR-112] tomorrow candidates disabled=incomplete_source_contract");

            // BR-192: the mutable daily virtual snapshot and projected T+1
            // closes do not form an immutable counted-delivery binding.
            if stock_analysis::config::get_monitor_config()
                .air_refuel
                .next_day_review_enabled
            {
                log::warn!(
                    "[虚拟观察仓][BR-192] capability_unavailable=virtual_t1_daily_report_counted_binding_unavailable; \
                     skipped before snapshot and K-line acquisition"
                );
            }

            // v18/v19: 多轮 AI 由既有 19:00 strict post-session owner 负责。
            // 这里不再调用旧的全量抓取入口，避免重复拉 250 日 K 线、财报和六类工具数据。
            log::info!("[收盘] 多轮 AI 转由 post_session_review_scheduler 统一调度");

            let prediction_summary = prediction::hit_rate_summary_at(prediction::shanghai_now(), 7)
                .unwrap_or_else(|error| {
                    format!("近7个已完成交易日已验证信号样本命中率不可用: {error}")
                });
            log::info!(
                "[收盘] 信号{}条 告警{}条 | DQ: {} | {}",
                signal_count,
                alert_count,
                scanner.dq_summary(),
                prediction_summary
            );

            // 盘后不能立刻回到外层 loop：`while !is_market_active()` 在
            // session=盘后 时直接 break，外层会无间隔重入，导致每秒重复
            // “进入交易时段”并把日志刷成 GB 级。盘后调度都有日期 marker，
            // 这里睡 5 分钟再检查即可；下一交易日开盘前会自然恢复。
            tokio::time::sleep(tokio::time::Duration::from_secs(300)).await;

            // 收盘后继续循环，等待下一个交易日
        }
    };

    tokio::join!(intraday_loop, market_loop);
}

fn render_board_flow_market_view(
    batch: &stock_analysis::data_gateway::GatewayBatch<stock_analysis::data_gateway::BoardFlowFact>,
    hhmm: &str,
) -> Result<String, String> {
    use stock_analysis::data_gateway::{BoardKind, GatewayBatch};

    let evidence = batch.evidence();
    let records = match batch {
        GatewayBatch::VerifiedEmpty(_) => {
            log::info!(
                "[盘中盘面][BR-188] status=verified_empty provider={:?} observed_at={} batch_id={}",
                evidence.provider,
                evidence.observed_at,
                evidence.batch_id
            );
            return Ok(String::new());
        }
        GatewayBatch::Available { records, .. } => records,
    };
    if records.is_empty() {
        return Err("盘中概念板块 Gateway 返回非法 Available 空批次".to_string());
    }

    let mut normalized = Vec::with_capacity(records.len());
    for (index, board) in records.iter().enumerate() {
        let expected_rank =
            u32::try_from(index + 1).map_err(|_| "盘中概念板块样本排名超出 u32".to_string())?;
        if board.kind != BoardKind::Concept
            || board.rank != expected_rank
            || board.code.trim() != board.code
            || board.code.is_empty()
            || board.name.trim() != board.name
            || board.name.is_empty()
        {
            return Err(format!(
                "盘中概念板块主力净流入样本身份/顺序非法: index={} code={:?} name={:?} kind={:?} rank={}",
                index, board.code, board.name, board.kind, board.rank
            ));
        }
        let (Some(return_pct), Some(main_net_yuan)) = (board.return_pct, board.main_net_yuan)
        else {
            return Err(format!(
                "盘中概念板块主力净流入样本字段缺失: code={} return_pct={:?} main_net_yuan={:?}",
                board.code, board.return_pct, board.main_net_yuan
            ));
        };
        if !return_pct.is_finite() || !main_net_yuan.is_finite() {
            return Err(format!(
                "盘中概念板块主力净流入样本字段非有限: code={} return_pct={} main_net_yuan={}",
                board.code, return_pct, main_net_yuan
            ));
        }
        normalized.push((board, return_pct, main_net_yuan));
    }

    let avg_return = normalized.iter().map(|entry| entry.1).sum::<f64>() / normalized.len() as f64;
    let strong = normalized.iter().filter(|entry| entry.1 > 3.0).count();
    let (first, first_return, first_net) = normalized[0];
    let mut text = format!(
        "📊 资金样本榜首: {} 主力{:+.2}亿、涨跌{:+.2}%（{hhmm}）\n概念板块主力净流入样本 {} 个 | 涨幅算术均值 {avg_return:+.2}% | 涨幅>3% {strong} 个\n",
        first.name,
        first_net / 1e8,
        first_return,
        normalized.len(),
    );
    text.push_str(&format!(
        "Provider 主力净流入排名 Top{}:\n",
        normalized.len().min(5)
    ));
    for (board, return_pct, main_net_yuan) in normalized.iter().take(5) {
        text.push_str(&format!(
            "  {} {:+.2}% 主力{:.2}亿\n",
            board.name,
            return_pct,
            main_net_yuan / 1e8
        ));
    }
    let display_time = |field, raw: Option<&str>| {
        raw.and_then(|value| {
            stock_analysis::data_gateway::parse_evidence_instant(
                "BoardFlows",
                evidence.provider,
                field,
                value,
            )
            .ok()
        })
        .map(|time| {
            time.with_timezone(
                &chrono::FixedOffset::east_opt(8 * 3600).expect("Shanghai offset is valid"),
            )
            .format("%m-%d %H:%M:%S +08:00")
            .to_string()
        })
        .unwrap_or_else(|| "未取得可展示时点".to_string())
    };
    text.push_str(&format!(
        "来源: {:?} / {}\n源时点: {} | 系统观察: {}\n口径: Provider 返回的资金排名样本，非全市场，也未核验持仓关联。",
        evidence.provider,
        evidence.source,
        display_time("source_at", evidence.source_at.as_deref()),
        display_time("observed_at", Some(&evidence.observed_at)),
    ));
    log::info!(
        "[盘中盘面][BR-188] status=available provider={:?} observed_at={} batch_id={} records={}",
        evidence.provider,
        evidence.observed_at,
        evidence.batch_id,
        records.len()
    );
    Ok(text)
}

/// BR-116: a periodic delivery is complete only after a real sink acceptance or
/// an explicit governance deduplication. Denials and sink failures remain due.
fn periodic_delivery_confirmed(outcome: &notify::PushOutcome) -> bool {
    matches!(
        outcome,
        notify::PushOutcome::Pushed | notify::PushOutcome::Deduped
    )
}

async fn post_close_news_review() {
    use chrono::{Duration as ChronoDuration, Utc};

    use stock_analysis::data_gateway::{GatewayBatch, SinaInstrumentNewsGateway};
    use stock_analysis::database::DatabaseManager;

    let now = Utc::now();

    let from = now - ChronoDuration::days(30);

    let gateway = SinaInstrumentNewsGateway::new();

    let holdings: Vec<String> = match stock_analysis::portfolio::get_positions() {
        Ok(positions) => positions
            .into_iter()
            .map(|position| position.code)
            .collect(),
        Err(error) => {
            log::error!("[盘后] 新闻回溯持仓查询失败: {}", error);
            return;
        }
    };

    // P3.1: 新闻覆盖从「只持仓」扩到「持仓 + 活跃票」。
    // 观察池里的票才是候选买入对象，只回溯持仓会让新闻催化维永远空转。
    let watch_codes: Vec<String> = match stock_analysis::database::DatabaseManager::try_get() {
        Some(db) => match db.get_conn() {
            Ok(mut conn) => {
                use diesel::sql_query;
                use diesel::sql_types::Text;
                use diesel::RunQueryDsl;

                #[derive(diesel::QueryableByName)]
                struct CodeRow {
                    #[diesel(sql_type = Text)]
                    code: String,
                }

                sql_query("SELECT code FROM ticket_lifecycle WHERE close_date IS NULL")
                    .load::<CodeRow>(&mut conn)
                    .map(|rows| rows.into_iter().map(|row| row.code).collect())
                    .unwrap_or_else(|error| {
                        log::warn!("[盘后] 活跃票查询失败, 仅回溯持仓: {}", error);
                        Vec::new()
                    })
            }
            Err(error) => {
                log::warn!("[盘后] 连接不可用, 仅回溯持仓: {}", error);
                Vec::new()
            }
        },
        None => {
            log::warn!("[盘后] 数据库未初始化, 仅回溯持仓");
            Vec::new()
        }
    };

    let mut holdings = holdings;
    for code in watch_codes {
        if !holdings.contains(&code) {
            holdings.push(code);
        }
    }

    log::info!(
        "[盘后] 拉 {} 只持仓近 30 天个股新闻 (from={}, to={})",
        holdings.len(),
        from.format("%Y-%m-%d"),
        now.format("%Y-%m-%d")
    );

    if holdings.is_empty() {
        log::warn!("[盘后] 当前无持仓, 跳过回溯");

        return;
    }

    for code in &holdings {
        match gateway.instrument_news_in_range(code, from, now).await {
            Ok(GatewayBatch::Available { records, evidence }) => {
                let total = records.len();
                let mut written = 0usize;
                let mut failed = 0usize;
                let Some(database) = DatabaseManager::try_get() else {
                    log::error!(
                        "[盘后][BR-163] {code} Sina 个股新闻已接纳但数据库未初始化; \
                         batch_id={} records={total}",
                        evidence.batch_id
                    );
                    continue;
                };
                for record in &records {
                    match database.insert_news_item(record.persistence_item()) {
                        Ok(()) => written += 1,
                        Err(error) => {
                            failed += 1;
                            log::error!("[盘后][BR-163] {code} Sina 个股新闻落库失败: {error}");
                        }
                    }
                }

                log::info!(
                    "[盘后][BR-163] {code} Sina 个股新闻: status=available \
                     provider={:?} batch_id={} 拉 {} 条, DB 写 {} 条, 失败 {} 条",
                    evidence.provider,
                    evidence.batch_id,
                    total,
                    written,
                    failed
                );
            }
            Ok(GatewayBatch::VerifiedEmpty(evidence)) => {
                log::info!(
                    "[盘后][BR-163] {code} Sina 个股新闻: status=verified_empty \
                     provider={:?} batch_id={} source_at={}",
                    evidence.provider,
                    evidence.batch_id,
                    evidence.source_at.as_deref().unwrap_or("absent")
                );
            }
            Err(error) if error.audit_outcome() == "unsupported" => {
                log::warn!(
                    "[盘后][BR-163] {code} Sina 个股新闻不支持: reason_code={} retryable={}: {error}",
                    error.reason_code(),
                    error.retryable()
                );
            }
            Err(error) => {
                log::warn!(
                    "[盘后][BR-163] {code} Sina 个股新闻不可用: outcome={} reason_code={} \
                     retryable={}: {error}",
                    error.audit_outcome(),
                    error.reason_code(),
                    error.retryable()
                );
            }
        }
    }

    log::info!("[盘后] 持仓回溯完成 ({} 只持仓)", holdings.len());
}

/// v13.12 (Task 12): 盘后回溯调度 — 每 30 分钟 tick 一次, 若本地时间已过 15:30 则触发一次.

/// 简化策略: 进入盘后时段后每 30 分钟最多触发一次 (避免重启后多触).

/// 观察池定向监控（2026-10-18）：盘中每 30 秒扫描异动。
///
/// 只在交易时段拉行情 —— 非交易时段拿到的是上一交易日的陈旧值，
/// 用陈旧值算"日内涨跌幅"会误报。
/// 观察池竞价观测（2026-10-18）：每个交易日 09:25-09:32 拉一次竞价终态。
///
/// 淘汰完成 marker（`data/ticket_eviction/<date>`）：跨进程判重，也是补跑依据。
fn write_evict_marker(date: &str, evicted: usize) {
    let marker = std::path::Path::new("data/ticket_eviction").join(date);
    if let Some(parent) = marker.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(error) = std::fs::write(&marker, format!("evicted={evicted}\n")) {
        log::warn!("[观察淘汰] marker 写入失败 date={date}: {error}");
    }
}

/// 为什么不常驻拉：竞价只有一个终态（09:25 撮合完成），
/// 拉一次就够。`done_for` 保证当天只拉一次，失败才重试。
/// 2026-11-04：09:25 批量回执可能瞬时 invalid，09:32 后延长到 09:45
/// 只补写原始证据，不再补推 P-02（P-02 仍在 09:32 前结束）。
async fn auction_watch_loop() {
    let mut done_for: Option<chrono::NaiveDate> = None;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(20)).await;

        let now = chrono::Local::now();
        let today = now.date_naive();
        if !calendar::is_trading_day(today) || done_for == Some(today) {
            continue;
        }
        let time = now.time();
        if time < chrono::NaiveTime::from_hms_opt(9, 25, 0).unwrap()
            || time > chrono::NaiveTime::from_hms_opt(9, 45, 0).unwrap()
        {
            continue;
        }
        let raw_only = time > chrono::NaiveTime::from_hms_opt(9, 32, 0).unwrap();

        let Some(db) = stock_analysis::database::DatabaseManager::try_get() else {
            continue;
        };

        match stock_analysis::monitor::auction_watch::observe(&db).await {
            Ok(rows) => {
                let date_text = today.format("%Y-%m-%d").to_string();
                log::info!("[竞价观察] 标的={} 竞价终态 raw_only={raw_only}", rows.len());
                for row in &rows {
                    log::info!("[竞价观察] {}", row.render());
                }
                // 先把原始回执落盘；失败不写 marker，下一轮重试。
                if let Err(error) =
                    stock_analysis::monitor::auction_watch::write_raw(&date_text, &rows)
                {
                    log::warn!("[竞价原始] 写入失败, 下一轮重试: {error}");
                    continue;
                }
                if raw_only {
                    log::info!("[竞价原始] 09:32 后只补原始归档，不补推 P-02");
                    done_for = Some(today);
                    continue;
                }
                // 2026-11-15：09:25 顺带验证一次五档盘口，成功即让
                // OrderBook capability 刷新（腾讯五档也可，不再只靠 T0）。
                let book_codes = rows.iter().map(|row| row.code.clone()).collect::<Vec<_>>();
                if !book_codes.is_empty() {
                    match stock_analysis::data_gateway::MarketCapabilitiesGateway::new()
                        .order_books(&book_codes)
                        .await
                    {
                        Ok(batch) => log::info!(
                            "[盘口] 09:25 验证 provider={:?} records={}",
                            batch.evidence().provider,
                            batch.records().len()
                        ),
                        Err(error) => log::warn!("[盘口] 09:25 验证失败: {error}"),
                    }
                }
                // 批 1.3（2026-10-23）：情绪型票给竞价买价，趋势型仍走 ma 回踩。
                // 与竞价观察共用同一批 rows，不额外拉一次 op 61。
                let price_marker = std::path::Path::new("data/auction_price").join(&date_text);
                match stock_analysis::monitor::ticket_auction_price::build(&db, &date_text, &rows) {
                    Ok(report) => {
                        log::info!("{}", report.summary_line());
                        for error in &report.errors {
                            log::warn!("[竞价买价] {error}");
                        }
                        // 6.3：先落证据包，再推送——推送失败也要能追溯当次决策。
                        if !report.evidence_facts.is_empty() {
                            // 先转成 String：Box<dyn Error> 跨 await 会破坏 Send。
                            match db.get_conn().map_err(|error| error.to_string()) {
                                Ok(mut evidence_conn) => {
                                    let root = std::path::Path::new(".");
                                    let captured_at = chrono::Local::now().to_rfc3339();
                                    let mut written = 0usize;
                                    for fact in &report.evidence_facts {
                                        let mut bundle = stock_analysis::monitor::ticket_evidence_bundle::EvidenceBundle::for_auction(
                                            &date_text,
                                            &captured_at,
                                            fact,
                                        );
                                        // 09:25 包继承同日 P01 包的选入理由（concept/新闻/batch id），
                                        // 避免同一只票在两条入口里一个有一个没有。
                                        let prior_path = root
                                            .join("data")
                                            .join("ticket_evidence")
                                            .join(&date_text)
                                            .join(format!("{}-01.json", fact.code));
                                        if bundle.selection.concept.is_none() {
                                            if let Ok(text) = std::fs::read_to_string(&prior_path) {
                                                if let Ok(prior) =
                                                    serde_json::from_str::<serde_json::Value>(&text)
                                                {
                                                    if let Some(selection) = prior.get("selection") {
                                                        bundle.selection.concept = selection
                                                            .get("concept")
                                                            .and_then(|value| value.as_str())
                                                            .map(str::to_owned);
                                                        bundle.selection.limit_pool_batch_id = selection
                                                            .get("limit_pool_batch_id")
                                                            .and_then(|value| value.as_str())
                                                            .map(str::to_owned);
                                                        if let Some(news) =
                                                            selection.get("news").and_then(|value| value.as_array())
                                                        {
                                                            bundle.selection.news = news.clone();
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        bundle.filings = stock_analysis::monitor::ticket_evidence_bundle::fetch_filings(
                                            &fact.code,
                                            &date_text,
                                        )
                                        .await;
                                        if bundle.filings.status == "ok" {
                                            bundle
                                                .missing
                                                .retain(|field| field != "official_filing");
                                        }
                                        // 6.5：09:25 取到的公告逐条落 ticket_event；
                                        // 与 P01 同一 summary 格式，同日同公告幂等。
                                        for item in &bundle.filings.items {
                                            let summary = format!(
                                                "公告：{}｜{}｜{}",
                                                item.title, item.published_at, item.url
                                            );
                                            match stock_analysis::database::ticket_lifecycle::event_exists_same_day(
                                                &mut evidence_conn,
                                                fact.ticket_id,
                                                "filing",
                                                &captured_at,
                                                &summary,
                                            ) {
                                                Ok(true) => continue,
                                                Ok(false) => {}
                                                Err(error) => {
                                                    log::warn!(
                                                        "[证据包] {} 公告查重失败: {error}",
                                                        fact.code
                                                    );
                                                    continue;
                                                }
                                            }
                                            if let Err(error) = stock_analysis::database::ticket_lifecycle::append_event(
                                                &mut evidence_conn,
                                                fact.ticket_id,
                                                &captured_at,
                                                "filing",
                                                Some("OfficialFiling"),
                                                Some(&item.announcement_id),
                                                Some(&summary),
                                            ) {
                                                log::warn!(
                                                    "[证据包] {} 公告事件写入失败: {error}",
                                                    fact.code
                                                );
                                            }
                                        }
                                        bundle.fundamentals = stock_analysis::monitor::ticket_evidence_bundle::load_fundamentals_cache(
                                            &fact.code,
                                            &date_text,
                                        );
                                        if bundle.fundamentals.status == "ok" {
                                            bundle
                                                .missing
                                                .retain(|field| field != "financial_statements");
                                        }
                                        match stock_analysis::monitor::ticket_evidence_bundle::write_bundle(
                                            root,
                                            &mut evidence_conn,
                                            &bundle,
                                            2,
                                        ) {
                                            Ok(_) => written += 1,
                                            Err(error) => {
                                                log::warn!("[证据包] {} 写入失败: {error}", fact.code)
                                            }
                                        }
                                    }
                                    log::info!(
                                        "[证据包] 09:25 写入 {}/{}",
                                        written,
                                        report.evidence_facts.len()
                                    );
                                }
                                Err(error) => log::warn!("[证据包] 取连接失败: {error}"),
                            }
                        }
                        // 6.10 shadow：开关未开时也生成一份参考语义正文，
                        // 只写日志不推送，用于切换前对照（避免“改词后才发现”）。
                        if !stock_analysis::monitor::output_contract::reference_language_enabled() {
                            if let Some(reference_text) = report.render_with(&date_text, true) {
                                log::info!("[6.10-shadow] 参考语义预览（未推送）:\n{reference_text}");
                            }
                        }
                        match report.render(&date_text) {
                            Some(text) => {
                                if crate::notify::push_wechat(&text).await {
                                    if let Some(parent) = price_marker.parent() {
                                        let _ = std::fs::create_dir_all(parent);
                                    }
                                    if let Err(error) =
                                        std::fs::write(&price_marker, report.summary_line())
                                    {
                                        log::warn!(
                                            "[竞价买价] marker 写入失败（重启会重推）: {error}"
                                        );
                                    }
                                } else {
                                    log::warn!("[竞价买价] 推送失败, 下一轮重试（不写 marker）");
                                }
                            }
                            None => log::info!("[竞价买价] 无情绪型票, 今晚不推（不是失败）"),
                        }
                    }
                    Err(error) => log::warn!("[竞价买价] 生成失败, 下一轮重试: {error}"),
                }
                done_for = Some(today);
            }
            Err(error) => log::warn!("[竞价观察] 拉取失败, 下一轮重试: {error}"),
        }
    }
}

/// 2026-11-16: 定向监控每日上限必须跨进程重启生效。此前计数只在内存里，
/// 11:31 重启后 300757 从 4 条清零又推到 6 条。状态极小，直接落 data/。
fn directional_cap_path() -> std::path::PathBuf {
    std::path::Path::new("data").join("directional_daily_count.json")
}

fn load_directional_caps(date: &str) -> std::collections::HashMap<String, usize> {
    let text = match std::fs::read_to_string(directional_cap_path()) {
        Ok(text) => text,
        Err(_) => return std::collections::HashMap::new(),
    };
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            log::warn!("[定向监控] 上限状态解析失败, 按 0 计: {error}");
            return std::collections::HashMap::new();
        }
    };
    if value.get("date").and_then(|v| v.as_str()) != Some(date) {
        return std::collections::HashMap::new();
    }
    value
        .get("counts")
        .and_then(|v| v.as_object())
        .map(|map| {
            map.iter()
                .filter_map(|(code, count)| count.as_u64().map(|n| (code.clone(), n as usize)))
                .collect()
        })
        .unwrap_or_default()
}

fn save_directional_caps(date: &str, counts: &std::collections::HashMap<String, usize>) {
    let path = directional_cap_path();
    if let Some(parent) = path.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            log::warn!("[定向监控] 上限状态目录创建失败: {error}");
            return;
        }
    }
    let value = serde_json::json!({ "date": date, "counts": counts });
    if let Err(error) = std::fs::write(&path, value.to_string()) {
        log::warn!("[定向监控] 上限状态写入失败: {error}");
    }
}

async fn watch_pool_monitor_loop() {
    use std::collections::HashMap;

    let mut last_prices: HashMap<String, f64> = HashMap::new();
    // 2026-12-08：键→(上次推送时刻, 内容哈希)。只有**实际投递成功**后才登记；
    // 推送失败必须保留重试机会（旧逻辑 30min 后还会重试）。
    let mut alerted_at: HashMap<String, (chrono::DateTime<chrono::Utc>, u64)> = HashMap::new();
    // 同一票 limit_up false→true 时清掉旧内容哈希，避免开板回封被同文抑制。
    let mut last_limit_up: HashMap<String, bool> = HashMap::new();
    // 2026-11-14 operator 决定：定向监控每票每日推送上限 4 条（L1 实际推送）。
    // 状态变化仍即时推；同状态 30 分钟窗之外的重复由每日上限兜底。
    const DIRECTIONAL_DAILY_CAP: usize = 4;
    let mut daily_count: HashMap<String, usize> = HashMap::new();
    let mut daily_count_date = String::new();
    // 推送通道失败时短暂退避，避免每 30 秒重试并重复写 push_log；成功即清零。
    let mut push_backoff_until: Option<std::time::Instant> = None;
    let mut push_failures: u32 = 0;
    // 批 1.4/1.5（2026-10-23）：入场判据缓存。每日 09:26 / 13:01 各预热一次，
    // 扫描只比价不查库（buy_zone 含日线聚合，30 秒一轮重算会把主库读爆）。
    let mut trigger_cache: Option<stock_analysis::monitor::ticket_entry_trigger::TriggerCache> =
        None;
    let mut trigger_slot: Option<u8> = None;
    // 预热失败时的退避：行情/日线缺失会让 warm 每次都失败，30 秒重试等于压库。
    let mut trigger_warm_failed_at: Option<std::time::Instant> = None;

    loop {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;

        let now = chrono::Local::now();
        if !calendar::is_trading_day(now.date_naive()) {
            continue;
        }
        let time = now.time();
        let in_session = (time >= chrono::NaiveTime::from_hms_opt(9, 30, 0).unwrap()
            && time <= chrono::NaiveTime::from_hms_opt(11, 30, 0).unwrap())
            || (time >= chrono::NaiveTime::from_hms_opt(13, 0, 0).unwrap()
                && time <= chrono::NaiveTime::from_hms_opt(15, 0, 0).unwrap());
        if !in_session {
            continue;
        }

        let Some(db) = stock_analysis::database::DatabaseManager::try_get() else {
            continue;
        };

        // 预热槽位：上午（09:26 起）/ 下午（13:01 起）。换槽重算一次，
        // 因为当日涨停/分型在中午可能变化（情绪型票封板）。
        let date_text = now.format("%Y-%m-%d").to_string();
        if daily_count_date != date_text {
            daily_count = load_directional_caps(&date_text);
            daily_count_date = date_text.clone();
            alerted_at.clear(); // 跨日重置内容去重，新交易日静态状态可再推一次
            last_limit_up.clear();
        }
        let slot: u8 = if time >= chrono::NaiveTime::from_hms_opt(13, 1, 0).unwrap() {
            1
        } else {
            0
        };
        let warm_due = trigger_cache.is_none() || trigger_slot != Some(slot);
        let warm_allowed = trigger_warm_failed_at
            .map(|at| at.elapsed() >= std::time::Duration::from_secs(300))
            .unwrap_or(true);
        if warm_due && warm_allowed {
            match stock_analysis::monitor::ticket_entry_trigger::warm(&db, &date_text) {
                Ok(cache) => {
                    log::info!(
                        "[触发确认] 预热日={date_text} 槽={} 标的={} 跳过={}",
                        slot,
                        cache.targets.len(),
                        cache.skipped.len()
                    );
                    for skip in &cache.skipped {
                        log::info!("[触发确认] 跳过 {skip}");
                    }
                    trigger_cache = Some(cache);
                    trigger_slot = Some(slot);
                    trigger_warm_failed_at = None;
                }
                Err(error) => {
                    trigger_warm_failed_at = Some(std::time::Instant::now());
                    log::warn!("[触发确认] 预热失败, 5 分钟内不重试: {error}")
                }
            }
        }

        let alerts =
            match stock_analysis::monitor::watch_pool_monitor::scan(&db, &last_prices).await {
                Ok(alerts) => alerts,
                Err(error) => {
                    log::warn!("[定向监控] 扫描失败: {error}");
                    continue;
                }
            };

        let now_utc = chrono::Utc::now();
        let mut pending: Vec<(&stock_analysis::monitor::watch_pool_monitor::WatchAlert, String, u64)> =
            Vec::new();
        let mut pending_counts: HashMap<String, usize> = HashMap::new();
        for alert in &alerts {
            // 批 2.9（拓 2.1）事件分级：价格 ±3% 与新闻命中是 L1，即时推；
            // 「较上次急变」「同板块关联票」是 L2，只进日志（现行为）。
            let level1 = alert.reason.contains("新闻") || alert.reason.contains("日内");
            let key = format!(
                "{}|{}|{}",
                alert.code,
                if level1 { "L1" } else { "L2" },
                alert.state_key
            );
            // 开板后回封是新的封板事件；清掉旧哈希，不能因为文案相同吞掉。
            let was_limit_up = last_limit_up.get(&alert.code).copied().unwrap_or(false);
            if alert.limit_up && !was_limit_up {
                alerted_at.remove(&key);
            }
            last_limit_up.insert(alert.code.clone(), alert.limit_up);

            let already = daily_count.get(&alert.code).copied().unwrap_or(0)
                + pending_counts.get(&alert.code).copied().unwrap_or(0);
            if level1 && already >= DIRECTIONAL_DAILY_CAP {
                log::debug!(
                    "[定向监控] {} 达到每日上限 {} 条，跳过",
                    alert.code,
                    DIRECTIONAL_DAILY_CAP
                );
                continue;
            }
            // 去重键用 (票, 级别, 状态)。同状态*同内容*当日只推一次（静态状态如
            // 「涨停不可成交」价格不变，30min 冷却到期重推是纯噪声）；内容变化才按 30min 窗再推。
            let content_hash = {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                alert.render().hash(&mut h);
                h.finish()
            };
            if stock_analysis::monitor::watch_pool_monitor::directional_suppress(
                alerted_at.get(&key),
                content_hash,
                now_utc,
            ) {
                continue;
            }
            log::info!("[定向监控] state={} {}", alert.state_key, alert.render());
            if level1 {
                *pending_counts.entry(alert.code.clone()).or_insert(0) += 1;
                pending.push((alert, key, content_hash));
            } else {
                // L2 只进日志、不投递；可立即登记内容，避免日志重复。
                alerted_at.insert(key, (now_utc, content_hash));
            }
        }

        // 2026-11-16 操作者决定：同一轮扫描的多票 L1 合并成一条推送，
        // 不再一票一条（今日 13:01-13:02 两分钟发了约 20 条）。
        // 单票上限、状态窗、去重逻辑不变，只改投递形态。
        let push_allowed = push_backoff_until
            .map(|until| std::time::Instant::now() >= until)
            .unwrap_or(true);
        if !pending.is_empty() && push_allowed {
            pending.sort_by(|(left, _, _), (right, _, _)| {
                right
                    .change_percent
                    .abs()
                    .total_cmp(&left.change_percent.abs())
            });
            let text = if pending.len() == 1 {
                format!("【{} 定向监控】{}", date_text, pending[0].0.render())
            } else {
                let mut text = format!("【{} 定向监控】{} 条\n", date_text, pending.len());
                for (index, (alert, _, _)) in pending.iter().enumerate() {
                    if index > 0 {
                        text.push('\n');
                    }
                    text.push_str(&alert.render());
                }
                text
            };
            // 只有实际投递成功才登记去重和每日上限；失败按指数退避，保留重试。
            if crate::notify::push_wechat(&text).await {
                push_failures = 0;
                push_backoff_until = None;
                for (alert, key, content_hash) in &pending {
                    alerted_at.insert(key.clone(), (now_utc, *content_hash));
                    *daily_count.entry(alert.code.clone()).or_insert(0) += 1;
                }
                save_directional_caps(&date_text, &daily_count);
            } else {
                push_failures = push_failures.saturating_add(1);
                let exponent = push_failures.min(4).saturating_sub(1);
                let retry_secs = 30u64.saturating_mul(1u64 << exponent).min(300);
                push_backoff_until = Some(
                    std::time::Instant::now() + std::time::Duration::from_secs(retry_secs),
                );
                log::warn!(
                    "[定向监控] L1 合并推送失败（{} 条，{}s 后重试）",
                    pending.len(),
                    retry_secs
                );
            }
        }

        // 只更新触发过的票的价格。未触发的票变动 <1%，继续用旧价无影响。
        for alert in &alerts {
            last_prices.insert(alert.code.clone(), alert.price);
        }

        // 入场触发 / 价格失效：即时推送（时间敏感，不做 30 分钟聚合）。
        if let Some(cache) = &trigger_cache {
            if !cache.is_empty() {
                match stock_analysis::monitor::ticket_entry_trigger::evaluate(cache).await {
                    Ok(hits) => {
                        for hit in &hits {
                            // 6.5：盘中触发时按票取公告；失败只影响证据包，
                            // 不阻断触发记账与推送。
                            let filings = if hit.action.as_str() == "triggered" {
                                Some(
                                    stock_analysis::monitor::ticket_evidence_bundle::fetch_filings(
                                        &hit.code,
                                        &date_text,
                                    )
                                    .await,
                                )
                            } else {
                                None
                            };
                            match stock_analysis::monitor::ticket_entry_trigger::record(
                                &db,
                                &date_text,
                                hit,
                                filings.as_ref(),
                            ) {
                                Ok(stock_analysis::monitor::ticket_entry_trigger::RecordOutcome::Recorded) => {
                                    log::info!(
                                        "[触发确认] {} {} {:?}",
                                        hit.code,
                                        hit.action.as_str(),
                                        hit.basis()
                                    );
                                    // 7.3：盘中触发附一行量价描述；读不到就省略，不阻断推送。
                                    let daily_note = db.get_conn().ok().and_then(|mut conn| {
                                        stock_analysis::monitor::ticket_card::daily_description_before(
                                            &mut conn,
                                            &hit.code,
                                            &date_text,
                                        )
                                        .ok()
                                        .flatten()
                                    });
                                    let text = format!("【{}】", date_text)
                                        + &hit.render_with(daily_note.as_deref());
                                    if !crate::notify::push_wechat(&text).await {
                                        log::warn!("[触发确认] {} 推送失败（事件已记账）", hit.code);
                                    }
                                }
                                Ok(stock_analysis::monitor::ticket_entry_trigger::RecordOutcome::Duplicate) => {}
                                Err(error) => {
                                    log::warn!("[触发确认] {} 记账失败: {error}", hit.code)
                                }
                            }
                        }
                    }
                    Err(error) => log::warn!("[触发确认] 判定失败: {error}"),
                }
            }
        }
    }
}

async fn post_close_news_scheduler() {
    use std::time::Duration;

    let threshold = chrono::NaiveTime::from_hms_opt(15, 30, 0)
        .unwrap_or_else(|| chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap());

    let mut interval = tokio::time::interval(Duration::from_secs(1800));

    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    log::info!(
        "[盘后调度] 启动 (30 min tick, 触发条件: 本地时间 >= {})",
        threshold.format("%H:%M")
    );

    loop {
        interval.tick().await;

        let now_local = chrono::Local::now();

        if now_local.time() >= threshold {
            log::info!("[盘后调度] tick @ {} → 触发回溯", now_local.format("%H:%M"));

            post_close_news_review().await;
        }
    }
}

/// 6.6：交易日 16:30 后为活跃票预取财报缓存。`ticket_fundamentals` 是独立
/// CLI（ExternalV1 单请求最多 10 只），这里只负责调度与缺缓存补齐；读缓存在
/// P01/09:25/持仓计划侧已经接好。缓存文件存在即视为该票当日已完成，避免每
/// 30 分钟重复拉取。
async fn post_close_fundamentals_scheduler() {
    use std::time::Duration;

    let threshold = chrono::NaiveTime::from_hms_opt(16, 30, 0)
        .unwrap_or_else(|| chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap());
    let mut interval = tokio::time::interval(Duration::from_secs(1800));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    log::info!(
        "[财务预取] 启动 (30 min tick, 触发条件: 交易日 >= {})",
        threshold.format("%H:%M")
    );

    loop {
        interval.tick().await;
        let now = chrono::Local::now();
        if now.time() < threshold
            || !stock_analysis::calendar::is_trading_day(now.date_naive())
        {
            continue;
        }
        let date_text = now.format("%Y-%m-%d").to_string();
        let Some(db) = stock_analysis::database::DatabaseManager::try_get() else {
            continue;
        };
        let codes = match db.get_conn() {
            Ok(mut conn) => match stock_analysis::database::ticket_lifecycle::active_ticket_states(
                &mut conn,
            ) {
                Ok(states) => {
                    let mut seen = std::collections::HashSet::new();
                    states
                        .into_iter()
                        .filter_map(|state| {
                            if seen.insert(state.code.clone()) {
                                Some(state.code)
                            } else {
                                None
                            }
                        })
                        .collect::<Vec<_>>()
                }
                Err(error) => {
                    log::warn!("[财务预取] 活跃票查询失败: {error}");
                    continue;
                }
            },
            Err(error) => {
                log::warn!("[财务预取] 数据库连接失败: {error}");
                continue;
            }
        };
        let active_count = codes.len();
        let missing = codes
            .into_iter()
            .filter(|code| !fundamentals_cache_exists(&date_text, code))
            .collect::<Vec<_>>();
        if missing.is_empty() {
            log::debug!("[财务预取] date={date_text} 活跃票缓存已齐");
            continue;
        }
        let Some(exe) = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(|dir| dir.join("ticket_fundamentals")))
            .filter(|path| path.exists())
        else {
            log::warn!("[财务预取] 未找到 ticket_fundamentals 二进制，跳过 date={date_text}");
            continue;
        };

        log::info!(
            "[财务预取] date={} 活跃票={} 缺缓存={}",
            date_text,
            active_count,
            missing.len()
        );
        for chunk in missing.chunks(10) {
            let codes_arg = chunk.join(",");
            let exe = exe.clone();
            let date = date_text.clone();
            let output = tokio::task::spawn_blocking(move || {
                std::process::Command::new(exe)
                    .arg("--codes")
                    .arg(codes_arg)
                    .arg("--date")
                    .arg(date)
                    .output()
            })
            .await;
            match output {
                Ok(Ok(out)) if out.status.success() => {
                    log::info!(
                        "[财务预取] date={} codes={} ok",
                        date_text,
                        chunk.len()
                    );
                }
                Ok(Ok(out)) => {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    log::warn!(
                        "[财务预取] date={} codes={} 失败 status={:?} stderr={}",
                        date_text,
                        chunk.len(),
                        out.status.code(),
                        stderr.chars().take(300).collect::<String>()
                    );
                }
                Ok(Err(error)) => log::warn!("[财务预取] 启动 ticket_fundamentals 失败: {error}"),
                Err(error) => log::warn!("[财务预取] 任务 join 失败: {error}"),
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}

/// 社保/养老金生产 job：monitor 内调度，21:50 等当日日线入库后执行。
/// 调用仓库内 `run_after_close.sh`；wrapper 已显式 `--send`，失败下一轮 5 分钟后重试。
fn social_holdings_disclosure_window(date: chrono::NaiveDate) -> bool {
    use chrono::Datelike;
    matches!(date.month(), 5 | 9 | 11) && date.day() <= 10
}

async fn social_holdings_push_scheduler() {
    use std::time::Duration;

    let enabled = std::env::var("SOCIAL_HOLDINGS_PUSH_ENABLED")
        .map(|v| v != "0")
        .unwrap_or(true);
    if !enabled {
        log::info!("[社保推送] SOCIAL_HOLDINGS_PUSH_ENABLED=0，调度不启动");
        return;
    }
    let runner = std::env::var("SOCIAL_HOLDINGS_RUNNER").unwrap_or_else(|_| {
        "/Users/zhangzhen/Desktop/Quant/stock_analysis/scripts/sec_holders/run_after_close.sh"
            .to_owned()
    });
    let threshold = chrono::NaiveTime::from_hms_opt(21, 50, 0)
        .unwrap_or_else(|| chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap());
    let mut last_attempt: Option<std::time::Instant> = None;
    log::info!(
        "[社保推送] 调度启动 (60s tick, 交易日 >= {}, runner={})",
        threshold.format("%H:%M"),
        runner
    );

    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let now = chrono::Local::now();
        if now.time() < threshold
            || !stock_analysis::calendar::is_trading_day(now.date_naive())
        {
            continue;
        }
        let date_text = now.format("%Y-%m-%d").to_string();
        // 只在披露截止后的窗口内运行；否则 after_close_job 会 no-op，
        // 不能让它把当天标记成“已完成”。
        if !social_holdings_disclosure_window(now.date_naive()) {
            continue;
        }
        let marker = std::path::Path::new("data/social_holdings_pushed").join(&date_text);
        if marker.exists() {
            continue;
        }
        if let Some(last) = last_attempt {
            if last.elapsed() < Duration::from_secs(300) {
                continue;
            }
        }
        last_attempt = Some(std::time::Instant::now());
        if !std::path::Path::new(&runner).exists() {
            log::error!("[社保推送] runner 不存在: {runner}");
            continue;
        }
        let mut command = tokio::process::Command::new("bash");
        command.arg(&runner).kill_on_drop(true);
        let output = match tokio::time::timeout(Duration::from_secs(420), command.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                log::warn!("[社保推送] 启动失败 date={date_text}: {error}");
                continue;
            }
            Err(_) => {
                log::warn!("[社保推送] 超时 420s date={date_text}");
                continue;
            }
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            log::warn!(
                "[社保推送] 失败 date={date_text} status={} stdout={} stderr={}",
                output.status,
                stdout.chars().rev().take(600).collect::<String>().chars().rev().collect::<String>(),
                stderr.chars().rev().take(600).collect::<String>().chars().rev().collect::<String>()
            );
            continue;
        }
        if stdout.contains("[no-op]") {
            log::warn!("[社保推送] 数据/窗口未就绪 no-op date={date_text}，5 分钟后重试");
            continue;
        }
        if let Some(parent) = marker.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(error) = std::fs::write(&marker, stdout.len().to_string()) {
            log::warn!("[社保推送] marker 写入失败 date={date_text}: {error}");
        }
        log::info!(
            "[社保推送] 完成 date={date_text} stdout_tail={}",
            stdout.chars().rev().take(600).collect::<String>().chars().rev().collect::<String>()
        );
    }
}


/// 2026-11-16：明日计划（16:00）独立调度。
/// 原实现写在 market_loop 的盘后分支里：只有扫描循环 break 之后才会走到，
/// 进程在 15:00 之后重启、或循环没退出时，16:00 的条件永远等不到
/// （11-14、11-16 实测 marker 与推送都为 0）。这里改成独立任务，每分钟查一次，
/// 沿用同一份 data/buy_zone_pushed/<date> marker 保证幂等。
async fn post_close_plan_scheduler() {
    use std::time::Duration;

    let threshold = chrono::NaiveTime::from_hms_opt(16, 0, 0)
        .unwrap_or_else(|| chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap());
    log::info!(
        "[可买价] 明日计划调度启动 (60s tick, 触发条件: 交易日 >= {})",
        threshold.format("%H:%M")
    );

    let mut waiting_day = None;
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let now = chrono::Local::now();
        if now.time() < threshold
            || !stock_analysis::calendar::is_trading_day(now.date_naive())
        {
            continue;
        }
        let date_text = now.format("%Y-%m-%d").to_string();
        let marker = std::path::Path::new("data/buy_zone_pushed").join(&date_text);
        if marker.exists() {
            continue;
        }
        let Some(db) = stock_analysis::database::DatabaseManager::try_get() else {
            continue;
        };
        let complete = std::path::Path::new("data/daily_bars_full")
            .join(&date_text)
            .is_file();
        let text = match stock_analysis::monitor::buy_zone_dispatch::render_plan_if_ready(
            &db, &date_text, complete,
        ) {
            Ok(Some(text)) => text,
            Ok(None) => {
                if waiting_day != Some(now.date_naive()) {
                    log::info!(
                        "[可买价] 等待 {date_text} 收盘日线与均线，不使用历史价位，待就绪再推送"
                    );
                    waiting_day = Some(now.date_naive());
                }
                continue;
            }
            Err(error) => {
                log::warn!("[可买价] 明日计划生成失败 date={date_text}: {error}");
                continue;
            }
        };
        if chrono::Local::now().date_naive() != now.date_naive() {
            continue;
        }
        let chars = text.chars().count();
        let archive = std::path::Path::new("data/buy_zone_archive")
            .join(format!("{date_text}.txt"));
        if let Some(parent) = archive.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(error) = std::fs::write(&archive, &text) {
            log::warn!("[可买价] 正文归档失败 date={date_text}: {error}");
        }
        log::info!("[可买价] 明日计划生成 {chars} 字");
        if crate::notify::push_wechat(&text).await {
            if let Some(parent) = marker.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(error) = std::fs::write(&marker, chars.to_string()) {
                log::warn!("[可买价] marker 写入失败（重启可能重推） date={date_text}: {error}");
            }
            log::info!("[可买价] 明日计划已推送");
        } else {
            log::warn!("[可买价] 明日计划推送失败，保留重试");
        }
    }
}

fn fundamentals_cache_exists(date: &str, code: &str) -> bool {
    std::path::Path::new("data")
        .join("fundamentals")
        .join(date)
        .join(format!("{code}.json"))
        .exists()
}

/// 10:30/14:00 多周期推送的股票展示名：名称解析失败时仍保留代码，
/// 但正常路径必须显示 `名称(代码)`，避免只有编号无法辨认。
fn ticket_display_label(
    code: &str,
    names: &std::collections::HashMap<String, String>,
) -> String {
    match names.get(code).map(String::as_str).map(str::trim) {
        Some(name) if !name.is_empty() => format!("{name}({code})"),
        _ => code.to_string(),
    }
}

/// 从本地已有名称列补齐展示名，覆盖 Gateway 名称解析降级/不完整的场景。
/// 只读、只用于展示，不改变任何交易/证据身份；表缺失或查询失败只记日志。
fn load_local_ticket_names(codes: &[String]) -> std::collections::HashMap<String, String> {
    use diesel::RunQueryDsl as _;

    let mut names = std::collections::HashMap::new();
    if codes.is_empty() {
        return names;
    }
    let Some(db) = stock_analysis::database::DatabaseManager::try_get() else {
        return names;
    };
    let Ok(mut conn) = db.get_conn() else {
        log::warn!("[多周期] 本地股票名称查询连接失败");
        return names;
    };
    #[derive(diesel::QueryableByName)]
    struct NameRow {
        #[diesel(sql_type = diesel::sql_types::Text)]
        code: String,
        #[diesel(sql_type = diesel::sql_types::Text)]
        name: String,
    }
    // 先持仓/快照，再观察清单/历史推送；entry 保留首个非空名称。
    for table in [
        "stock_position",
        "user_position_snapshot_item",
        "catalyst_watchlist_daily",
        "pushed_stocks",
    ] {
        let sql = format!(
            "SELECT code,name FROM {table} \
             WHERE code = ? AND length(trim(name)) > 0 \
             ORDER BY rowid DESC LIMIT 1"
        );
        for code in codes {
            match diesel::sql_query(sql.as_str())
                .bind::<diesel::sql_types::Text, _>(code)
                .load::<NameRow>(&mut conn)
            {
                Ok(rows) => {
                    for row in rows {
                        names.entry(row.code).or_insert(row.name);
                    }
                }
                Err(error) => log::debug!("[多周期] 本地名称来源 {table} 不可用: {error}"),
            }
        }
    }
    names
}

/// 7.4：交易日 10:30/14:00 各一次，给活跃票拉 60min/15min 多周期评估。
/// 只推“命中数/信号/风险/是否共振”，不推建议入场价，也不参与触发。
/// 每槽位写 marker，进程重启不重复推。
async fn intraday_multi_timeframe_loop() {
    use std::time::Duration;

    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let now = chrono::Local::now();
        if !stock_analysis::calendar::is_trading_day(now.date_naive()) {
            continue;
        }
        let time = now.time();
        let slot = if time >= chrono::NaiveTime::from_hms_opt(10, 30, 0).unwrap()
            && time < chrono::NaiveTime::from_hms_opt(10, 35, 0).unwrap()
        {
            "10:30"
        } else if time >= chrono::NaiveTime::from_hms_opt(14, 0, 0).unwrap()
            && time < chrono::NaiveTime::from_hms_opt(14, 5, 0).unwrap()
        {
            "14:00"
        } else {
            continue;
        };
        let date_text = now.format("%Y-%m-%d").to_string();
        let marker_dir = std::path::Path::new("data").join("minute_review");
        let marker = marker_dir.join(format!("{date_text}-{}.done", slot.replace(':', "")));
        if marker.exists() {
            continue;
        }
        let Some(db) = stock_analysis::database::DatabaseManager::try_get() else {
            continue;
        };
        let codes = match db.get_conn() {
            Ok(mut conn) => match stock_analysis::database::ticket_lifecycle::active_ticket_states(
                &mut conn,
            ) {
                Ok(states) => {
                    let mut seen = std::collections::HashSet::new();
                    states
                        .into_iter()
                        .filter_map(|state| {
                            if seen.insert(state.code.clone()) {
                                Some(state.code)
                            } else {
                                None
                            }
                        })
                        .take(10)
                        .collect::<Vec<_>>()
                }
                Err(error) => {
                    log::warn!("[多周期] 活跃票查询失败: {error}");
                    continue;
                }
            },
            Err(error) => {
                log::warn!("[多周期] 数据库连接失败: {error}");
                continue;
            }
        };
        if codes.is_empty() {
            continue;
        }
        let mut ticket_names =
            match push_templates::resolve_preopen_head_names(&codes).await {
                Ok(names) => names,
                Err(error) => {
                    log::warn!("[多周期] Gateway 股票名称解析失败，回落本地名称: {error}");
                    std::collections::HashMap::new()
                }
            };
        for (code, name) in load_local_ticket_names(&codes) {
            ticket_names.entry(code).or_insert(name);
        }
        if ticket_names.len() < codes.len() {
            log::warn!(
                "[多周期] 名称缺失 codes={} resolved={}",
                codes.len(),
                ticket_names.len()
            );
        }
        log::info!(
            "[多周期] date={date_text} slot={slot} 标的={}",
            codes.len()
        );
        let mut lines = Vec::new();
        let mut evaluated = 0_usize;
        let mut failed = 0_usize;
        let mut zero_hit = 0_usize;
        for code in &codes {
            match stock_analysis::pipeline::multi_timeframe_assessment(code).await {
                Ok(Some(assessment)) => {
                    evaluated += 1;
                    if assessment.hit_count == 0 {
                        zero_hit += 1;
                        continue;
                    }
                    let signals = assessment
                        .signals
                        .iter()
                        .take(2)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("；");
                    let risk = assessment
                        .risks
                        .iter()
                        .take(1)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("；");
                    let label = ticket_display_label(code, &ticket_names);
                    lines.push(format!(
                        "· {label} 命中{}/5｜{}｜{}｜{}",
                        assessment.hit_count,
                        if signals.is_empty() { "—" } else { &signals },
                        if risk.is_empty() { "—" } else { &risk },
                        if assessment.ready() {
                            "信号共振"
                        } else {
                            "未共振"
                        }
                    ));
                }
                Ok(None) => {
                    evaluated += 1;
                }
                Err(error) => {
                    failed += 1;
                    log::warn!("[多周期] {code} {error}");
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let mut slot_completed = true;
        // 2026-11-16：全部标的因数据不可用而失败时，不能写 marker 冒充“已完成”。
        // 今日两槽就是 10/10 MinuteData 失败 + 空正文 + marker 存在。
        if evaluated == 0 && failed > 0 {
            log::warn!(
                "[多周期] slot={slot} 全部 {failed} 只评估失败，本槽不写 marker（下一分钟重试）"
            );
            continue;
        }
        // 2026-11-19：区分“没有分钟数据/全失败”和“评估成功但无信号”。
        // 原实现两者都只留 marker，验收侧无法判断槽位到底跑没跑。
        log::info!(
            "[多周期] slot={slot} 评估完成 evaluated={evaluated} failed={failed} 零命中={zero_hit} 有信号={}",
            lines.len()
        );
        if !lines.is_empty() {
            let text = format!(
                "【{date_text} {slot} 多周期只读】\n{}\n⚠ 只读，不是买入信号；不构成下单指令。",
                lines.join("\n")
            );
            if !crate::notify::push_wechat(&text).await {
                log::warn!("[多周期] 推送失败 slot={slot}，保留槽位供本轮重试");
                slot_completed = false;
            } else {
                log::info!("[多周期] slot={slot} 已投递 {} 条信号", lines.len());
            }
        } else {
            log::info!("[多周期] slot={slot} 无共振信号，本槽不投递");
        }
        if slot_completed {
            if let Err(error) = std::fs::create_dir_all(&marker_dir)
                .and_then(|_| std::fs::write(&marker, b""))
            {
                log::warn!("[多周期] marker 写入失败 {}: {error}", marker.display());
            }
        }
    }
}

/// BR-192: an in-memory AlertEvent is not a durable lifecycle transition and
/// cannot mint counted delivery evidence. Keep the failure explicit and make
/// provider/sink call counts observably zero until a real owner is introduced.
fn reject_unbound_alert_delivery(event: &AlertEvent) -> bool {
    log::warn!(
        "[盘中告警][BR-192] capability_unavailable=alert_daily_report_counted_binding_unavailable; \
         provider_calls=0 sink_calls=0 code={} category={}",
        event.code,
        event.category.key()
    );
    false
}

#[cfg(test)]
fn build_price_map(
    quotes: &[stock_analysis::market_data::TopStock],
) -> std::collections::HashMap<String, f64> {
    quotes.iter().map(|q| (q.code.clone(), q.price)).collect()
}

#[derive(Debug, Clone)]
struct ReviewLimitChainCandidate {
    code: String,
    name: String,
    #[cfg(test)]
    sector: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReviewLimitChainRejection {
    code: String,
    reason: String,
}

#[derive(Debug, Default)]
struct ReviewLimitChainBatch {
    accepted: Vec<stock_analysis::market_analyzer::limit_chain_review::StockLimitStats>,
    rejected: Vec<ReviewLimitChainRejection>,
    source_errors: Vec<String>,
}

impl ReviewLimitChainBatch {
    fn source_complete(&self) -> bool {
        self.rejected.is_empty() && self.source_errors.is_empty()
    }
}

#[cfg(test)]
fn collect_review_limit_chain_stocks_with<ResolveSector, FetchLimitDays>(
    candidates: &[ReviewLimitChainCandidate],
    mut resolve_sector: ResolveSector,
    mut fetch_limit_days: FetchLimitDays,
) -> ReviewLimitChainBatch
where
    ResolveSector: FnMut(&str) -> Result<String, String>,
    FetchLimitDays: FnMut(&str) -> Result<Vec<bool>, String>,
{
    use stock_analysis::market_analyzer::limit_chain_review::StockLimitStats;

    let mut batch = ReviewLimitChainBatch::default();
    for candidate in candidates {
        let code = candidate.code.trim();
        let name = candidate.name.trim();
        if code.is_empty() || name.is_empty() {
            batch.rejected.push(ReviewLimitChainRejection {
                code: code.to_string(),
                reason: "股票代码或名称缺失".to_string(),
            });
            continue;
        }

        let sector = candidate
            .sector
            .as_deref()
            .map(str::trim)
            .filter(|sector| !sector.is_empty() && *sector != "其他")
            .map(str::to_string)
            .map(Ok)
            .unwrap_or_else(|| resolve_sector(code));
        let sector = match sector {
            Ok(sector) if !sector.trim().is_empty() && sector.trim() != "其他" => sector,
            Ok(_) => {
                batch.rejected.push(ReviewLimitChainRejection {
                    code: code.to_string(),
                    reason: "真实行业数据为空".to_string(),
                });
                continue;
            }
            Err(error) => {
                batch.rejected.push(ReviewLimitChainRejection {
                    code: code.to_string(),
                    reason: format!("行业数据获取失败: {error}"),
                });
                continue;
            }
        };

        let limit_days = match fetch_limit_days(code) {
            Ok(days) if !days.is_empty() => days,
            Ok(_) => {
                batch.rejected.push(ReviewLimitChainRejection {
                    code: code.to_string(),
                    reason: "日 K 数据为空".to_string(),
                });
                continue;
            }
            Err(error) => {
                batch.rejected.push(ReviewLimitChainRejection {
                    code: code.to_string(),
                    reason: format!("日 K 获取失败: {error}"),
                });
                continue;
            }
        };
        let consecutive_days = limit_days
            .iter()
            .take(10)
            .take_while(|is_limit_up| **is_limit_up)
            .count();
        if consecutive_days == 0 {
            continue;
        }
        let board_level = match u8::try_from(consecutive_days) {
            Ok(value) => value,
            Err(_) => {
                batch.rejected.push(ReviewLimitChainRejection {
                    code: code.to_string(),
                    reason: format!("连板数溢出: {consecutive_days}"),
                });
                continue;
            }
        };
        batch.accepted.push(StockLimitStats {
            code: code.to_string(),
            name: name.to_string(),
            chain: sector,
            board_level,
            is_limit_up_today: true,
            is_first_board: consecutive_days == 1,
            consecutive_days: u32::from(board_level),
        });
    }
    batch
}

async fn load_review_limit_chain_stocks(
    holdings: &[stock_analysis::portfolio::Position],
    date: &str,
) -> Result<ReviewLimitChainBatch, String> {
    let mut source_errors = Vec::new();
    let watchlist =
        match tokio::task::spawn_blocking(stock_analysis::portfolio::get_watchlist).await {
            Ok(Ok(watchlist)) => watchlist,
            Ok(Err(error)) => {
                source_errors.push(format!("R-03 自选查询失败: {error}"));
                Vec::new()
            }
            Err(error) => {
                source_errors.push(format!("R-03 自选查询任务失败: {error}"));
                Vec::new()
            }
        };
    let mut seen_codes = std::collections::HashSet::new();
    let mut candidates = Vec::new();
    for position in holdings.iter().chain(watchlist.iter()) {
        if !seen_codes.insert(position.code.clone()) {
            continue;
        }
        candidates.push(ReviewLimitChainCandidate {
            code: position.code.clone(),
            name: position.name.clone(),
            #[cfg(test)]
            sector: None,
        });
        if candidates.len() == 20 {
            break;
        }
    }
    let review_date = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .map_err(|error| format!("R-03 非法复盘日期 {date}: {error}"))?;
    let gateway_batch = stock_analysis::data_gateway::ReviewDataGateway::new()
        .r03_upper_limit_pool(review_date)
        .await
        .map_err(|error| {
            log::warn!(
                "[DataGateway][R-03] status=unavailable disabled=no_verified_batch error={}",
                error
            );
            format!("R-03 disabled=no_verified_batch: {error}")
        })?;
    log::info!("[DataGateway][R-03] {}", gateway_batch);
    map_review_limit_chain_gateway_batch(candidates, &gateway_batch, source_errors)
}

fn map_review_limit_chain_gateway_batch(
    candidates: Vec<ReviewLimitChainCandidate>,
    gateway_batch: &stock_analysis::data_gateway::GatewayBatch<
        stock_analysis::data_gateway::UpperLimitRecord,
    >,
    source_errors: Vec<String>,
) -> Result<ReviewLimitChainBatch, String> {
    let mut batch = ReviewLimitChainBatch::default();
    if gateway_batch.is_verified_empty() {
        batch.source_errors.extend(source_errors);
        return Ok(batch);
    }

    let mut provider_rows = std::collections::HashMap::new();
    for record in gateway_batch.records() {
        if provider_rows.insert(record.code.clone(), record).is_some() {
            return Err(format!(
                "R-03 provider batch contains duplicate security {}",
                record.code
            ));
        }
    }

    for candidate in candidates {
        let code = candidate.code.trim();
        let name = candidate.name.trim();
        if code.is_empty() || name.is_empty() {
            batch.rejected.push(ReviewLimitChainRejection {
                code: code.to_string(),
                reason: "股票代码或名称缺失".to_string(),
            });
            continue;
        }
        let Some(record) = provider_rows.get(code) else {
            // A complete market batch proves this monitored security is not in today's limit pool.
            continue;
        };
        let Some(theme) = record
            .theme
            .as_deref()
            .map(str::trim)
            .filter(|theme| !theme.is_empty() && *theme != "其他")
        else {
            batch.rejected.push(ReviewLimitChainRejection {
                code: code.to_string(),
                reason: "已选涨停池来源的题材证据缺失".to_string(),
            });
            continue;
        };
        let Some(streak) = record.streak else {
            batch.rejected.push(ReviewLimitChainRejection {
                code: code.to_string(),
                reason: "已选涨停池来源的连板数缺失".to_string(),
            });
            continue;
        };
        let board_level = u8::try_from(streak)
            .map_err(|_| format!("R-03 涨停池连板数溢出: code={code} streak={streak}"))?;
        batch.accepted.push(
            stock_analysis::market_analyzer::limit_chain_review::StockLimitStats {
                code: code.to_string(),
                name: name.to_string(),
                chain: theme.to_string(),
                board_level,
                is_limit_up_today: true,
                is_first_board: streak == 1,
                consecutive_days: streak,
            },
        );
    }
    batch.source_errors.extend(source_errors);
    Ok(batch)
}

/// v3: 收盘时记录净值快照到 ledger 表

#[cfg(test)]
async fn build_close_review_report() -> Result<String, String> {
    tokio::task::spawn_blocking(|| -> Result<String, String> {
        // Until a real account cash snapshot exists this returns an explicit
        // error and prevents historical ledger rows from being reported as today.
        snapshot_portfolio_value()?;
        let trades = stock_analysis::portfolio::get_trade_history(90)
            .map_err(|error| format!("获取成交历史失败: {error}"))?;
        let mut reviews = stock_analysis::review::journal::review_closed_trades(&trades)
            .map_err(|error| format!("复盘成交 FIFO 失败: {error}"))?;
        let post_exit_summary = stock_analysis::review::journal::enrich_post_exit(&mut reviews);
        if let Err(error) = stock_analysis::review::journal::govern_post_exit_enrichment(
            "close_review_report",
            &post_exit_summary,
        ) {
            return Err(format!("收盘复盘卖出后走势补全失败: {error}"));
        }

        let equity = stock_analysis::portfolio::get_equity_curve_as_of(
            365,
            chrono::Local::now().date_naive(),
        )
        .map_err(|error| format!("获取净值曲线失败: {error}"))?;
        let mut stats = stock_analysis::review::equity::compute_stats(&equity)
            .map_err(|error| format!("复盘净值统计失败: {error}"))?;
        stock_analysis::review::equity::enrich_with_trades(&mut stats, &reviews)
            .map_err(|error| format!("复盘交易统计失败: {error}"))?;
        let holdings = stock_analysis::portfolio::get_positions()
            .map_err(|error| format!("获取持仓失败: {error}"))?;
        let quotes = market_data::fetch_position_quotes()?;
        let prices = build_price_map(&quotes);
        Ok(
            stock_analysis::review::report::generate_daily_report_with_ledger(
                &reviews,
                &stats,
                &holdings,
                &prices,
                Some(equity.as_slice()),
            ),
        )
    })
    .await
    .map_err(|error| format!("收盘复盘后台任务失败: {error}"))?
}

#[cfg(test)]
fn snapshot_portfolio_value() -> Result<(), String> {
    Err(
        "disabled=no_fresh_real_account_cash_snapshot; refusing cash=0 and first-day pnl=0"
            .to_string(),
    )
}

#[cfg(test)]
mod tests_v17_4_d {
    use super::*;

    fn snapshot_reminder_claim(
        state: stock_analysis::durable_delivery::DecisionState,
        receipt: Option<&str>,
    ) -> crate::durable_delivery_runtime::BusinessDateOnceDispatchEvidence {
        crate::durable_delivery_runtime::BusinessDateOnceDispatchEvidence {
            decision_identity: "TEST_CODE_snapshot_stale_decision".to_owned(),
            state,
            sink_calls: 1,
            current_attempt_identity: Some("TEST_CODE_attempt".to_owned()),
            authoritative_receipt_sha256: receipt.map(str::to_owned),
            source_binding_mode: None,
            schedule_hydration: None,
        }
    }

    fn board_flow_batch(
        records: Vec<stock_analysis::data_gateway::BoardFlowFact>,
    ) -> stock_analysis::data_gateway::GatewayBatch<stock_analysis::data_gateway::BoardFlowFact>
    {
        stock_analysis::data_gateway::GatewayBatch::Available {
            records,
            evidence: stock_analysis::data_gateway::BatchEvidence {
                provider: stock_analysis::market_domain::ProviderId::Eastmoney,
                source: "TEST_CODE_eastmoney-board-flow".to_owned(),
                source_at: Some("1785290400.000000000".to_owned()),
                observed_at: "1785290401.000000000".to_owned(),
                batch_id: "TEST_CODE_board_flow_batch".to_owned(),
            },
        }
    }

    fn board_flow(
        code: &str,
        name: &str,
        rank: u32,
        return_pct: Option<f64>,
        main_net_yuan: Option<f64>,
    ) -> stock_analysis::data_gateway::BoardFlowFact {
        stock_analysis::data_gateway::BoardFlowFact {
            code: code.to_owned(),
            name: name.to_owned(),
            kind: stock_analysis::data_gateway::BoardKind::Concept,
            rank,
            return_pct,
            main_net_yuan,
            leader_code: None,
            leader_name: None,
        }
    }

    #[test]
    fn br188_market_view_preserves_provider_flow_rank_and_names_semantics() {
        let batch = board_flow_batch(vec![
            board_flow(
                "TEST_CODE_BK0001",
                "测试概念甲",
                1,
                Some(-1.0),
                Some(300_000_000.0),
            ),
            board_flow(
                "TEST_CODE_BK0002",
                "测试概念乙",
                2,
                Some(5.0),
                Some(200_000_000.0),
            ),
        ]);
        let rendered = render_board_flow_market_view(&batch, "TEST_CODE_10:00").unwrap();
        assert!(rendered.contains("概念板块主力净流入样本"));
        assert!(rendered.contains("Provider 主力净流入排名 Top2"));
        assert!(rendered.starts_with("📊 资金样本榜首: 测试概念甲 主力+3.00亿、涨跌-1.00%"));
        assert!(rendered.contains("样本 2 个 | 涨幅算术均值 +2.00% | 涨幅>3% 1 个"));
        assert!(rendered.contains("TEST_CODE_eastmoney-board-flow"));
        assert!(rendered.contains("+08:00"));
        assert!(rendered.contains("非全市场，也未核验持仓关联"));
        assert!(rendered.find("测试概念甲").unwrap() < rendered.find("测试概念乙").unwrap());
        assert!(!rendered.contains("领涨板块"));
    }

    #[test]
    fn br188_market_view_rejects_missing_fields_and_rank_drift() {
        let missing = board_flow_batch(vec![board_flow(
            "TEST_CODE_BK0001",
            "测试概念甲",
            1,
            None,
            Some(300_000_000.0),
        )]);
        assert!(render_board_flow_market_view(&missing, "TEST_CODE_10:00")
            .unwrap_err()
            .contains("字段缺失"));

        let rank_drift = board_flow_batch(vec![board_flow(
            "TEST_CODE_BK0001",
            "测试概念甲",
            2,
            Some(1.0),
            Some(300_000_000.0),
        )]);
        assert!(
            render_board_flow_market_view(&rank_drift, "TEST_CODE_10:00")
                .unwrap_err()
                .contains("顺序非法")
        );
    }

    #[test]
    fn br188_market_view_missing_clock_is_explicit_without_current_time_fallback() {
        let mut batch = board_flow_batch(vec![board_flow(
            "TEST_CODE_BK0001",
            "测试概念",
            1,
            Some(1.0),
            Some(300_000_000.0),
        )]);
        if let stock_analysis::data_gateway::GatewayBatch::Available { evidence, .. } = &mut batch {
            evidence.source_at = None;
            evidence.observed_at = "TEST_CODE_INVALID_TIMESTAMP".to_owned();
        }
        let text = render_board_flow_market_view(&batch, "TEST_CODE_10:00").unwrap();
        assert!(text.contains("源时点: 未取得可展示时点 | 系统观察: 未取得可展示时点"));
        assert!(!text.contains("源时点: TEST_CODE_10:00"));
    }

    /// AC46: config 默认值 screener_min_score = 75
    #[test]
    fn screener_min_score_default_is_75() {
        let cfg = stock_analysis::config::MonitorConfig::default();
        assert_eq!(cfg.screener_min_score, 75, "v17.4 §5.3.2 默认 75");
    }

    #[test]
    fn br116_periodic_delivery_commits_pushed_and_deduped_only() {
        assert!(periodic_delivery_confirmed(&notify::PushOutcome::Pushed));
        assert!(periodic_delivery_confirmed(&notify::PushOutcome::Deduped));
        assert!(!periodic_delivery_confirmed(&notify::PushOutcome::Denied(
            "TEST_CODE denied".to_string()
        )));
        assert!(!periodic_delivery_confirmed(
            &notify::PushOutcome::SinkError("TEST_CODE sink".to_string())
        ));
    }

    #[test]
    fn br116_snapshot_reminder_gate_serializes_attempts_and_reinspects_unconfirmed() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 8, 17).unwrap();
        let mut gate = SnapshotReminderGate::default();

        assert!(gate.try_begin(today));
        assert!(
            !gate.try_begin(today),
            "same-day concurrent attempt must wait"
        );

        gate.finish(today, false);
        assert!(
            gate.try_begin(today),
            "unconfirmed attempt must allow a durable claim reinspection"
        );

        gate.finish(today, true);
        assert!(!gate.try_begin(today), "confirmed attempt closes the day");
    }

    #[tokio::test]
    async fn br116_snapshot_reminder_startup_then_timer_prepares_once() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 8, 17).unwrap();
        let gate = std::sync::Mutex::new(SnapshotReminderGate::default());
        let inspect_calls = std::sync::atomic::AtomicUsize::new(0);
        let send_calls = std::sync::atomic::AtomicUsize::new(0);

        let startup = dispatch_snapshot_reminder_with_claim(
            &gate,
            today,
            || {
                inspect_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(Ok(None))
            },
            || {
                send_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(notify::PushOutcome::Pushed)
            },
        )
        .await;
        assert_eq!(
            startup,
            SnapshotReminderAttempt::Sent(notify::PushOutcome::Pushed)
        );

        let timer = dispatch_snapshot_reminder_with_claim(
            &gate,
            today,
            || {
                inspect_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(Ok(None))
            },
            || {
                send_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(notify::PushOutcome::Pushed)
            },
        )
        .await;
        assert_eq!(timer, SnapshotReminderAttempt::AlreadyHandled);
        assert_eq!(inspect_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(send_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn br116_snapshot_reminder_uncertain_claim_blocks_same_day_retry() {
        use stock_analysis::durable_delivery::DecisionState;

        let today = chrono::NaiveDate::from_ymd_opt(2026, 8, 17).unwrap();
        let gate = std::sync::Mutex::new(SnapshotReminderGate::default());
        let send_calls = std::sync::atomic::AtomicUsize::new(0);
        let first = dispatch_snapshot_reminder_with_claim(
            &gate,
            today,
            || std::future::ready(Ok(None)),
            || {
                send_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(notify::PushOutcome::SinkError(
                    "TEST_CODE timeout".to_owned(),
                ))
            },
        )
        .await;
        assert!(matches!(
            first,
            SnapshotReminderAttempt::Sent(notify::PushOutcome::SinkError(_))
        ));

        for _ in 0..2 {
            let attempt = dispatch_snapshot_reminder_with_claim(
                &gate,
                today,
                || {
                    std::future::ready(Ok(Some(snapshot_reminder_claim(
                        DecisionState::UncertainManualReview,
                        None,
                    ))))
                },
                || {
                    send_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    std::future::ready(notify::PushOutcome::Pushed)
                },
            )
            .await;
            assert!(matches!(
                attempt,
                SnapshotReminderAttempt::ExistingClaim {
                    state: DecisionState::UncertainManualReview,
                    ..
                }
            ));
        }
        assert_eq!(send_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn br116_snapshot_reminder_restarted_gate_honors_durable_claim_and_receipt() {
        use stock_analysis::durable_delivery::DecisionState;

        let today = chrono::NaiveDate::from_ymd_opt(2026, 8, 17).unwrap();
        let send_calls = std::sync::atomic::AtomicUsize::new(0);
        for (state, receipt) in [
            (DecisionState::Delivered, Some("TEST_CODE_receipt")),
            (DecisionState::RejectedDurable, None),
            (DecisionState::AttemptInFlight, None),
        ] {
            let restarted_gate = std::sync::Mutex::new(SnapshotReminderGate::default());
            let attempt = dispatch_snapshot_reminder_with_claim(
                &restarted_gate,
                today,
                || std::future::ready(Ok(Some(snapshot_reminder_claim(state, receipt)))),
                || {
                    send_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    std::future::ready(notify::PushOutcome::Pushed)
                },
            )
            .await;
            assert!(matches!(attempt, SnapshotReminderAttempt::ExistingClaim {
                state: found,
                ..
            } if found == state));
            let confirmed = restarted_gate.lock().unwrap().last_confirmed;
            assert_eq!(
                confirmed,
                (state == DecisionState::Delivered).then_some(today)
            );
        }
        assert_eq!(send_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn br116_snapshot_reminder_preflight_failure_fails_closed_until_clean_read() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 8, 17).unwrap();
        let gate = std::sync::Mutex::new(SnapshotReminderGate::default());
        let send_calls = std::sync::atomic::AtomicUsize::new(0);
        let unavailable = dispatch_snapshot_reminder_with_claim(
            &gate,
            today,
            || std::future::ready(Err("TEST_CODE claim read unavailable".to_owned())),
            || {
                send_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(notify::PushOutcome::Pushed)
            },
        )
        .await;
        assert!(matches!(
            unavailable,
            SnapshotReminderAttempt::PreflightFailed(_)
        ));
        assert_eq!(send_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        let clean_read = dispatch_snapshot_reminder_with_claim(
            &gate,
            today,
            || std::future::ready(Ok(None)),
            || {
                send_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(notify::PushOutcome::Pushed)
            },
        )
        .await;
        assert_eq!(
            clean_read,
            SnapshotReminderAttempt::Sent(notify::PushOutcome::Pushed)
        );
        assert_eq!(send_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn br116_snapshot_reminder_delivered_without_receipt_stays_unconfirmed() {
        use stock_analysis::durable_delivery::DecisionState;

        let today = chrono::NaiveDate::from_ymd_opt(2026, 8, 17).unwrap();
        let gate = std::sync::Mutex::new(SnapshotReminderGate::default());
        let send_calls = std::sync::atomic::AtomicUsize::new(0);
        for _ in 0..2 {
            let attempt = dispatch_snapshot_reminder_with_claim(
                &gate,
                today,
                || {
                    std::future::ready(Ok(Some(snapshot_reminder_claim(
                        DecisionState::Delivered,
                        None,
                    ))))
                },
                || {
                    send_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    std::future::ready(notify::PushOutcome::Pushed)
                },
            )
            .await;
            assert!(matches!(
                attempt,
                SnapshotReminderAttempt::PreflightFailed(_)
            ));
        }
        assert_eq!(gate.lock().unwrap().last_confirmed, None);
        assert_eq!(send_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}

// ========================================================================
// v17.3 Task 5: Event CLI integration test — TDD RED step
// ========================================================================

#[cfg(test)]
mod tests_v17_3_integration {
    use stock_analysis::event::cli::parse_args;

    /// Verifies that --history parses as a terminal event command (not a monitor flag).
    /// This test will fail until main() wires event::cli::parse_args.
    #[test]
    fn event_commands_are_terminal_commands() {
        let cmd =
            parse_args(&["monitor", "--history", "--date=2026-07-16", "--limit=100"]).unwrap();
        assert!(
            cmd.is_some(),
            "parse_args should return Some for --history; got None — CLI not wired in main()"
        );
    }
}

#[cfg(test)]
mod tests_post_session_review_scheduler {
    use super::*;
    use chrono::{NaiveDate, NaiveDateTime};
    use sha2::{Digest, Sha256};

    #[tokio::test]
    async fn br239_timeout_keeps_retry_blocked_until_detached_worker_finishes() {
        static ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let worker_release = std::sync::Arc::clone(&release);

        let first = run_tracked_review_attempt_with_timeout(
            &ACTIVE,
            std::time::Duration::from_millis(10),
            async move {
                worker_release.notified().await;
                Ok::<_, String>(())
            },
        )
        .await;
        assert!(first.unwrap_err().contains("timed out"));

        let overlapping = run_tracked_review_attempt_with_timeout(
            &ACTIVE,
            std::time::Duration::from_millis(10),
            async { Ok::<_, String>(()) },
        )
        .await;
        assert!(overlapping.unwrap_err().contains("already in flight"));

        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while ACTIVE.load(std::sync::atomic::Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("detached worker releases the process-wide attempt lease");

        run_tracked_review_attempt_with_timeout(
            &ACTIVE,
            std::time::Duration::from_secs(1),
            async { Ok::<_, String>(()) },
        )
        .await
        .expect("retry becomes eligible only after the worker exits");
    }

    fn at(hour: u32, minute: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 7, 21)
            .expect("valid test date")
            .and_hms_opt(hour, minute, 0)
            .expect("valid test time")
    }

    fn br192_hydration(
        task: review_batch::ReviewTask,
        business_date: NaiveDate,
    ) -> stock_analysis::durable_delivery::ScheduleHydration {
        let task_identity = review_batch::review_task_identity(business_date, task);
        let decision_identity = format!(
            "TEST_CODE_{}_{}_DECISION",
            business_date.format("%Y%m%d"),
            task.label()
        );
        let transition_identity = format!(
            "TEST_CODE_{}_{}_TRANSITION",
            business_date.format("%Y%m%d"),
            task.label()
        );
        let transition_basis_canonical = serde_json::to_vec(&serde_json::json!({
            "task_identity": task_identity.clone(),
            "business_date": business_date.format("%Y-%m-%d").to_string(),
            "task": task.label(),
            "source": "TEST_CODE_SOURCE",
            "rule_ids": ["BR-110", "BR-140", "BR-192"],
            "source_time": null,
            "snapshot_size": 1,
            "request_hashes": ["a".repeat(64)],
            "batch_ids": ["TEST_CODE_BATCH"],
        }))
        .expect("serialize task basis");
        let transition_basis_sha256 = format!("{:x}", Sha256::digest(&transition_basis_canonical));
        let transition_canonical = serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "transition_identity": transition_identity.clone(),
            "task_identity": task_identity.clone(),
            "decision_identity": decision_identity.clone(),
            "source_identity": "TEST_CODE_SOURCE",
            "task_disposition": "Accepted",
            "task_binding_sha256": transition_basis_sha256,
            "generic_disposition_identity": "TEST_CODE_DISPOSITION",
            "generic_disposition_sha256": "b".repeat(64),
        }))
        .expect("serialize task transition");
        let transition_sha256 = format!("{:x}", Sha256::digest(&transition_canonical));

        stock_analysis::durable_delivery::ScheduleHydration {
            decision_identity,
            task_identity,
            transition_identity,
            transition_canonical,
            transition_sha256,
            transition_basis_canonical,
            transition_basis_sha256,
            immutable_audit_ref: "TEST_CODE_AUDIT_REF".to_owned(),
            hydration_state: stock_analysis::durable_delivery::ScheduleHydrationState::Pending,
        }
    }

    #[test]
    fn br139_review_is_due_only_after_threshold_on_a_trading_day() {
        assert!(!post_session_review_window_open(at(18, 59), true));
        assert!(post_session_review_window_open(at(19, 0), true));
        assert!(!post_session_review_window_open(at(19, 0), false));
    }

    #[test]
    fn br140_weekend_manual_review_uses_the_latest_completed_trading_day() {
        let observed_at = NaiveDate::from_ymd_opt(2026, 7, 25)
            .expect("valid Saturday")
            .and_hms_opt(2, 42, 50)
            .expect("valid observed time");
        let context = review_batch::ReviewRunContext::at(observed_at);

        assert_eq!(
            context.review_date(),
            NaiveDate::from_ymd_opt(2026, 7, 24).expect("known completed Friday")
        );
        assert_eq!(context.observed_at(), observed_at);
        assert_eq!(
            context.eligibility_time(),
            chrono::NaiveTime::from_hms_opt(23, 59, 59).expect("valid end-of-day time")
        );
    }

    #[test]
    fn br152_expensive_enrichment_is_post_close_only() {
        assert!(!post_close_analysis_window_open(at(14, 59)));
        assert!(post_close_analysis_window_open(at(15, 0)));
    }

    #[test]
    fn br139_schedule_state_is_scoped_to_one_trading_date() {
        let date = at(19, 0).date();
        let state = review_batch::ReviewScheduleState::for_date(date);
        assert!(!state.due_tasks(at(19, 0)).is_empty());
        let next_day = date
            .succ_opt()
            .expect("test date has a successor")
            .and_hms_opt(19, 0, 0)
            .expect("valid next-day time");
        assert!(state.due_tasks(next_day).is_empty());
    }

    #[test]
    fn br192_main_caller_acknowledges_only_transitions_applied_to_its_business_date() {
        let date = at(19, 0).date();
        let current = br192_hydration(review_batch::ReviewTask::R09, date);
        let foreign = br192_hydration(
            review_batch::ReviewTask::A01,
            date.succ_opt().expect("next business date fixture"),
        );
        let acknowledged = std::cell::RefCell::new(std::collections::BTreeSet::new());
        let mut schedule = review_batch::ReviewScheduleState::for_date(date);

        let applied = apply_durable_review_hydrations_and_acknowledge(
            &mut schedule,
            &[current.clone(), foreign.clone()],
            |identities| {
                acknowledged.replace(identities.clone());
                Ok(())
            },
        )
        .expect("current-date hydration is durably acknowledged");

        assert_eq!(
            applied,
            std::collections::BTreeSet::from([review_batch::ReviewTask::R09])
        );
        assert_eq!(
            acknowledged.into_inner(),
            std::collections::BTreeSet::from([current.transition_identity.clone()])
        );
        assert!(schedule
            .due_tasks(at(19, 0))
            .contains(&review_batch::ReviewTask::A01));
        assert!(!schedule
            .due_tasks(at(19, 0))
            .contains(&review_batch::ReviewTask::R09));
        assert_ne!(current.transition_identity, foreign.transition_identity);
    }

    #[test]
    fn br192_main_caller_does_not_commit_local_application_when_durable_ack_fails() {
        let date = at(19, 0).date();
        let current = br192_hydration(review_batch::ReviewTask::R09, date);
        let mut schedule = review_batch::ReviewScheduleState::for_date(date);

        let error = apply_durable_review_hydrations_and_acknowledge(
            &mut schedule,
            std::slice::from_ref(&current),
            |_identities| Err("TEST_CODE_AUDIT_APPEND_FAILURE".to_owned()),
        )
        .expect_err("durable acknowledgement failure must propagate");

        assert_eq!(error, "TEST_CODE_AUDIT_APPEND_FAILURE");
        assert!(schedule
            .due_tasks(at(19, 0))
            .contains(&review_batch::ReviewTask::R09));
    }

    #[test]
    fn br139_long_running_branch_starts_review_scheduler() {
        let source = include_str!("main.rs");
        let production = source
            .split("mod tests_post_session_review_scheduler")
            .next()
            .expect("production source precedes scheduler tests");
        assert_eq!(
            production
                .matches("let post_close_news = tokio::spawn(post_close_news_scheduler());")
                .count(),
            1,
            "the long-running branch must own the post-close news scheduler"
        );
        assert_eq!(
            production
                .matches("spawn_post_session_review_scheduler(selection_v2_enabled)")
                .count(),
            1,
            "the long-running branch must own the post-session review scheduler"
        );
        assert_eq!(
            production
                .matches("news_monitor_loop(selection_v2_enabled)")
                .count(),
            1,
            "the long-running branch must pass the capability to the news loop"
        );
        assert!(
            !production.contains("let _intraday_handle = tokio::spawn"),
            "the intraday producer must remain inside the cancellable main-loop future"
        );
        let dispatcher_call = ["push_templates::", "dispatch_post_session_review("].concat();
        assert_eq!(
            production.matches(&dispatcher_call).count(),
            2,
            "the strict inner runner and the 2026-08-31 backfill scanner are the only production dispatcher owners"
        );
        let stale_owner = ["evening_", "pushed"].concat();
        assert!(
            !production.contains(&stale_owner),
            "the stale monitor-loop review owner must not return"
        );
    }

    #[test]
    fn br244_news_loop_owns_one_gate_and_one_governed_dispatch_caller() {
        let source = include_str!("main.rs");
        let production = source
            .split("mod tests_post_session_review_scheduler")
            .next()
            .expect("production source precedes scheduler tests");

        assert_eq!(
            production.matches("NewsFlashGate::new(").count(),
            1,
            "the resident news loop must own exactly one process-local NewsFlashGate"
        );
        assert_eq!(
            production
                .matches("reconcile_news_flash_business_date(")
                .count(),
            4,
            "startup, tick preflight, N02 reserve and scored N01 completion use immutable authority"
        );
        assert!(production.contains("raw SourceOnly path cannot mint scored N01"));
        assert!(production.contains(
            "awaiting fresh model receipt, immutable score readback and delivery authority"
        ));
        assert_eq!(
            production.matches("project_news_flash_events(").count(),
            1,
            "opaque admitted GlobalNews must cross one evidence-preserving projection seam"
        );
        assert_eq!(
            production.matches("push_flash_reservations(").count(),
            2,
            "N02 tick and N01 completion use the same governed reservation dispatcher and sole Gate"
        );
        let projection = production
            .find("project_news_flash_events(")
            .expect("BR-244 source projection caller");
        let acquisition = production[..projection]
            .rfind("fetch_raw_global_news_batch(")
            .expect("BR-244 raw acquisition caller");
        assert!(production[acquisition..projection].contains("&raw_news_sources"));
        let registry = production[..acquisition]
            .rfind("GlobalNewsSourceRegistry::new()")
            .expect("resident news owner retains raw source state");
        let tick_loop = production[registry..acquisition]
            .find("loop {")
            .expect("raw source registry must be created before the resident tick loop");
        assert!(registry + tick_loop < acquisition);
        let tick_authority = production[..acquisition]
            .rfind("reconcile_news_flash_business_date(")
            .expect("BR-244 tick authority caller");
        let gate = production
            .find("news_flash_gate.reserve_from_authority(")
            .expect("BR-244 authority-bound gate caller");
        let dispatch = production
            .find("push_flash_reservations(")
            .expect("BR-244 governed dispatcher caller");
        let selection_gate = production[dispatch..]
            .find("if selection_v2_enabled &&")
            .map(|offset| dispatch + offset)
            .expect("selection-only consumers retain their own gate after public dispatch");
        let failure_audit = production
            .find("audit_news_flash_source_failure(")
            .expect("BR-244 immutable failure audit caller");
        let batch_failure_audit = production
            .find("audit_news_flash_batch_failure(")
            .expect("BR-244 immutable batch-failure audit caller");
        let failure_audit_call = &production[failure_audit..];
        let failure_audit_call_end = failure_audit_call
            .find(')')
            .expect("BR-244 immutable failure audit call closes");
        let fresh_authority = production[failure_audit..gate]
            .rfind("reconcile_news_flash_business_date(")
            .map(|offset| failure_audit + offset)
            .expect("BR-244 fresh pre-reserve authority caller");
        assert!(
            failure_audit_call[..failure_audit_call_end].contains("failure"),
            "the typed failure-audit wrapper must consume the projected failure"
        );
        assert!(tick_authority < acquisition && acquisition < projection);
        assert!(projection < failure_audit);
        assert!(failure_audit < fresh_authority);
        assert!(batch_failure_audit < fresh_authority);
        assert!(fresh_authority < gate && gate < dispatch && dispatch < selection_gate);
    }

    #[test]
    fn br241_p01_has_one_reachable_owner_and_no_generic_delivery_bypass() {
        let main_source = include_str!("main.rs");
        let production = main_source
            .split("mod tests_post_session_review_scheduler")
            .next()
            .expect("production source precedes scheduler tests");
        let templates = include_str!("push_templates.rs");

        assert_eq!(
            production.matches("p01::p01_scheduler_loop()").count(),
            1,
            "resident P-01 must be a top-level sibling loop"
        );
        let scheduler = production
            .find("p01::p01_scheduler_loop()")
            .expect("P-01 resident owner");
        let market_loop = production
            .find("monitor_loop(&paper_scans),")
            .expect("market resident owner");
        assert!(
            scheduler < market_loop,
            "P-01 must start independently before the market-active wait"
        );
        assert!(production.contains(".p01_compensation_request()"));
        assert!(production.contains("p01::run_p01_compensation_once("));
        let compensation_classification = production
            .find("p01::classify_compensation_due")
            .expect("P-01 compensation must be classified");
        let audit_preflight = production
            .find("preflight_runtime_delivery_audit")
            .expect("delivery audit preflight");
        assert!(
            compensation_classification < audit_preflight,
            "invalid P-01 compensation must fail before any audit or sink initialization"
        );
        let scoped_activation = production
            .find("durable_delivery_runtime::authorize_p01_compensation_scope")
            .expect("P-01 compensation must bind its typed singleton-lease capability");
        assert!(compensation_classification < scoped_activation);
        assert!(scoped_activation < audit_preflight);
        let scoped_reconcile_guard = production
            .find("if p01_compensation.is_none()")
            .expect("P-01 compensation must skip global durable reconciliation");
        let global_reconcile = production
            .find("durable_delivery_runtime::ensure_startup_reconciled().await")
            .expect("ordinary startup durable barrier");
        assert!(scoped_reconcile_guard < global_reconcile);
        assert!(!production.contains("dispatch_preopen_news_hot_daily"));
        assert!(!templates.contains("pub async fn push_preopen_news_hot("));
        assert!(!templates.contains("pub async fn dispatch_preopen_news_hot_daily("));
    }

    #[test]
    fn br192_startup_reconciles_before_active_r09_runner_and_passes_one_context() {
        let source = include_str!("main.rs");
        let production = source
            .split("mod tests_post_session_review_scheduler")
            .next()
            .expect("production source precedes scheduler tests");

        assert!(!production.contains("producer activation disabled=no_producer"));
        assert!(production.contains(
            "component=cffex_futures_delivery capability=unavailable reason_code=cffex_confirmed_delivery_authority_unavailable_v2; upstream only supplies a planned calendar without month-specific confirmation; EventCalendar sink remains blocked"
        ));
        assert!(production.contains("durable_delivery_runtime::ensure_startup_reconciled().await"));
        let runner = production
            .split("\nasync fn run_strict_review_only_inner(\n")
            .nth(1)
            .and_then(|tail| tail.split("fn post_session_review_window_open").next())
            .expect("strict review runner");
        assert!(runner.contains("dispatch_post_session_review(context, due)"));
        assert!(!runner.contains("current_banner()"));
        assert!(!runner.contains("evaluate_account_mode_hook(true)"));
        assert!(!runner.contains("chrono::Local::now()"));
    }

    #[test]
    fn br183_post_session_scheduler_guards_selection_without_blocking_core_review() {
        let source = include_str!("main.rs");
        let production = source
            .split("mod tests_post_session_review_scheduler")
            .next()
            .expect("production source precedes scheduler tests");
        let scheduler = production
            .split("async fn post_session_review_scheduler(selection_v2_enabled: bool)")
            .nth(1)
            .and_then(|tail| tail.split("fn spawn_post_session_review_scheduler(").next())
            .expect("post-session scheduler body");
        let capability_guard = scheduler
            .find("if selection_v2_enabled {")
            .expect("selection capability guard");
        let v2 = scheduler
            .find(".settle_tick(now.fixed_offset(), 200, &outcome_gateway)")
            .expect("v2 recovery-first coordinator receives the captured Shanghai tick instant");
        let review_window_gate = scheduler
            .find("if !post_session_review_window_open(")
            .expect("core review window gate");
        assert!(
            capability_guard < v2 && v2 < review_window_gate,
            "v2 recovery must run before the independent core review window gate"
        );
        assert!(
            !scheduler.contains("selection_shadow::"),
            "the replaced legacy selection observer must not return"
        );
        let v2_branch = &scheduler[v2..review_window_gate];
        let error_branch = v2_branch.find("Err(error) =>").expect("v2 failure branch");
        let error_branch = v2 + error_branch;
        assert!(
            !scheduler[error_branch..review_window_gate].contains("continue;"),
            "selection failure must not suppress independent core review work"
        );
    }

    #[test]
    fn g5b_empty_runtime_initialization_precedes_resident_and_rollover_input_writers() {
        // Supplement the real runtime/routing cases with the two required
        // integration ordering contracts. No test clock or receipt is minted.
        let source = include_str!("main.rs");
        let production = source
            .split("mod tests_post_session_review_scheduler")
            .next()
            .unwrap();
        let barrier = production
            .find("durable_delivery_runtime::ensure_startup_reconciled().await")
            .unwrap();
        let service = production
            .find("} else if !selection_cli.requires_service_enablement() {")
            .unwrap();
        let resident = production[service..]
            .split("let main_loops = async")
            .next()
            .unwrap();
        let init = resident
            .find("g5b_v2::initialize_before_input_writers().await;")
            .unwrap();
        assert!(barrier < service);
        assert!(
            resident.find("} else {").unwrap() < init,
            "terminal CLI must not seed a head"
        );
        assert!(init < resident.find("let dryrun_reporter").unwrap());
        let market = production
            .split("let market_loop = async {")
            .nth(1)
            .unwrap()
            .split("let scanner = TieredScanner::new")
            .next()
            .unwrap();
        let init = market
            .find("g5b_v2::initialize_before_input_writers().await;")
            .unwrap();
        let waiting = market.find("while !is_market_active()").unwrap();
        let second_trading_check = market[..init]
            .rfind("if !calendar::today_is_trading_day() {")
            .unwrap();
        assert!(waiting < second_trading_check && second_trading_check < init);
        assert!(
            init < market
                .find("TieredScanner::load_portfolio_targets()")
                .unwrap()
        );
        assert_eq!(
            production
                .matches("g5b_v2::initialize_before_input_writers().await;")
                .count(),
            2
        );
    }

    #[test]
    fn g5b_archive_recovery_precedes_model_window_and_counted_handoff() {
        let source = include_str!("main.rs");
        let phase = source
            .split("// G5b 只在阻塞线程扫描已有 journal")
            .nth(1)
            .and_then(|tail| tail.split("// BR-226: 持仓快照").next())
            .expect("G5b monitor phase");
        let historical = phase
            .find(".existing_recovery_dates(recovery_now)")
            .expect("historical read-only discovery");
        let current = phase.find("g5b_v2::run_tick(").expect("current v2 owner");
        assert!(historical < current);
        assert!(!phase[..current].contains("push_counted_with_binding("));
        assert!(!phase.contains(".load_or_select("));
        assert!(!phase.contains("build_g5b_counted_binding("));
        assert!(phase.contains("tokio::task::spawn_blocking"));
    }

    #[test]
    fn br163_post_close_news_uses_typed_gateway_without_legacy_provider() {
        let source = include_str!("main.rs");
        let production = source
            .split("mod tests_post_session_review_scheduler")
            .next()
            .expect("production source precedes scheduler tests");
        let review = production
            .split("async fn post_close_news_review()")
            .nth(1)
            .and_then(|tail| tail.split("async fn post_close_news_scheduler()").next())
            .expect("post-close news review function");
        assert!(review.contains("SinaInstrumentNewsGateway"));
        assert!(review.contains(".instrument_news_in_range(code, from, now)"));
        let retired_provider = ["Sina", "NewsProvider"].concat();
        let retired_fetch = ["fetch_", "stock_", "news", "_in_range"].concat();
        assert!(!review.contains(&retired_provider));
        assert!(!review.contains(&retired_fetch));
    }
}

#[cfg(test)]
mod tests_flow_overlay {
    use super::{early_daily_slot, overlay_net_yi, YUAN_PER_YI};

    #[test]
    fn early_daily_slots_are_bounded_and_do_not_replace_evening_sync() {
        let slot = |h, m| early_daily_slot(chrono::NaiveTime::from_hms_opt(h, m, 0).unwrap());
        assert_eq!(slot(14, 59), None);
        assert_eq!(slot(15, 15), Some(1));
        assert_eq!(slot(15, 39), Some(1));
        assert_eq!(slot(15, 40), None);
        assert_eq!(slot(16, 5), Some(2));
        assert_eq!(slot(16, 30), None);
        assert_eq!(slot(21, 30), None);
    }

    use std::collections::HashMap;
    use stock_analysis::market_data::TopStock;

    fn stock(code: &str, main_net_yi: Option<f64>) -> TopStock {
        TopStock {
            code: code.into(),
            main_net_yi,
            ..Default::default()
        }
    }

    #[test]
    fn overlay_hit_wins_over_topstock_value() {
        let mut overlay = HashMap::new();
        overlay.insert("000001".into(), 3.2);
        assert_eq!(
            overlay_net_yi(&overlay, &stock("000001", Some(0.5))),
            Some(3.2)
        );
    }

    #[test]
    fn falls_back_to_topstock_when_overlay_misses() {
        let overlay = HashMap::new();
        assert_eq!(
            overlay_net_yi(&overlay, &stock("000002", Some(1.4))),
            Some(1.4)
        );
    }

    #[test]
    fn missing_flow_remains_absent() {
        let overlay = HashMap::new();
        assert_eq!(overlay_net_yi(&overlay, &stock("000003", None)), None);
    }

    #[test]
    fn negative_outflow_is_preserved_not_clamped() {
        let mut overlay = HashMap::new();
        overlay.insert("000004".into(), -2.7);
        assert_eq!(overlay_net_yi(&overlay, &stock("000004", None)), Some(-2.7));
    }

    #[test]
    fn observed_zero_flow_is_preserved() {
        let mut overlay = HashMap::new();
        overlay.insert("TEST_CODE_ZERO".into(), 0.0);
        assert_eq!(
            overlay_net_yi(&overlay, &stock("TEST_CODE_ZERO", None)),
            Some(0.0)
        );
    }

    #[test]
    fn yuan_to_yi_conversion_is_1e8() {
        assert_eq!(1.0 / YUAN_PER_YI, 1e-8);
    }
}

#[cfg(test)]
mod tests_br140_review_chain_isolation {
    use super::*;

    #[test]
    fn br140_r03_missing_sector_does_not_block_later_verified_stock() {
        let candidates = vec![
            ReviewLimitChainCandidate {
                code: "TEST_CODE_000001".to_string(),
                name: "测试一".to_string(),
                sector: None,
            },
            ReviewLimitChainCandidate {
                code: "TEST_CODE_000002".to_string(),
                name: "测试二".to_string(),
                sector: Some("测试产业链".to_string()),
            },
        ];

        let batch = collect_review_limit_chain_stocks_with(
            &candidates,
            |code| {
                if code.ends_with("000001") {
                    Err("TEST_CODE industry unavailable".to_string())
                } else {
                    unreachable!("complete sector must not call resolver")
                }
            },
            |_code| Ok(vec![true, false]),
        );

        assert_eq!(batch.accepted.len(), 1);
        assert_eq!(batch.accepted[0].code, "TEST_CODE_000002");
        assert_eq!(batch.rejected.len(), 1);
        assert!(!batch.source_complete());
    }

    #[test]
    fn br140_r03_kline_failure_is_isolated_per_stock() {
        let candidates = vec![
            ReviewLimitChainCandidate {
                code: "TEST_CODE_000001".to_string(),
                name: "测试一".to_string(),
                sector: Some("测试产业链".to_string()),
            },
            ReviewLimitChainCandidate {
                code: "TEST_CODE_000002".to_string(),
                name: "测试二".to_string(),
                sector: Some("测试产业链".to_string()),
            },
        ];

        let batch = collect_review_limit_chain_stocks_with(
            &candidates,
            |_code| unreachable!("complete sector must not call resolver"),
            |code| {
                if code.ends_with("000001") {
                    Err("TEST_CODE kline unavailable".to_string())
                } else {
                    Ok(vec![true, false])
                }
            },
        );

        assert_eq!(batch.accepted.len(), 1);
        assert_eq!(batch.accepted[0].code, "TEST_CODE_000002");
        assert_eq!(batch.rejected.len(), 1);
        assert!(batch.rejected[0].reason.contains("日 K 获取失败"));
        assert!(!batch.source_complete());
    }

    #[test]
    fn br140_r03_async_loader_never_nests_runtime() {
        let source = include_str!("main.rs");
        let loader = source
            .split("async fn load_review_limit_chain_stocks(")
            .nth(1)
            .expect("R-03 async loader")
            .split("async fn build_close_review_report(")
            .next()
            .expect("R-03 loader body");
        assert!(!loader.contains("block_on_async"));
        assert!(!loader.contains(".get_daily_data("));
        assert!(!loader.contains("fetch_industry_name_only"));
        assert!(loader.contains("ReviewDataGateway::new"));
        assert!(loader.contains("r03_upper_limit_pool"));
    }

    #[test]
    fn br159_r03_filters_market_pool_and_rejects_incomplete_same_batch_rows() {
        let date = chrono::NaiveDate::from_ymd_opt(2099, 1, 2).expect("test date");
        let candidates = vec![
            ReviewLimitChainCandidate {
                code: "TEST_CODE_000001".to_string(),
                name: "测试一".to_string(),
                sector: None,
            },
            ReviewLimitChainCandidate {
                code: "TEST_CODE_000002".to_string(),
                name: "测试二".to_string(),
                sector: None,
            },
        ];
        let evidence = stock_analysis::data_gateway::BatchEvidence {
            provider: stock_analysis::market_domain::ProviderId::Eastmoney,
            source: "TEST_CODE_eastmoney-web".to_string(),
            source_at: Some("2099-01-02".to_string()),
            observed_at: "2099-01-02T16:00:00+08:00".to_string(),
            batch_id: "TEST_CODE_r03_batch".to_string(),
        };
        let gateway_batch = stock_analysis::data_gateway::GatewayBatch::Available {
            records: vec![
                stock_analysis::data_gateway::UpperLimitRecord {
                    code: "TEST_CODE_000001".to_string(),
                    trading_date: date,
                    theme: Some("测试题材".to_string()),
                    streak: Some(2),
                },
                stock_analysis::data_gateway::UpperLimitRecord {
                    code: "TEST_CODE_000002".to_string(),
                    trading_date: date,
                    theme: None,
                    streak: Some(1),
                },
                stock_analysis::data_gateway::UpperLimitRecord {
                    code: "TEST_CODE_OUTSIDE".to_string(),
                    trading_date: date,
                    theme: Some("范围外题材".to_string()),
                    streak: Some(3),
                },
            ],
            evidence,
        };

        let batch = map_review_limit_chain_gateway_batch(candidates, &gateway_batch, Vec::new())
            .expect("typed R-03 batch");

        assert_eq!(batch.accepted.len(), 1);
        assert_eq!(batch.accepted[0].code, "TEST_CODE_000001");
        assert_eq!(batch.accepted[0].chain, "测试题材");
        assert_eq!(batch.accepted[0].consecutive_days, 2);
        assert_eq!(batch.rejected.len(), 1);
        assert_eq!(batch.rejected[0].code, "TEST_CODE_000002");
        assert!(batch.rejected[0].reason.contains("题材证据缺失"));
    }
}

// ========================================================================
// v17.7 Task 6 Step 1: Announcement routing duplicate-prevention test
// ========================================================================

#[cfg(test)]
mod tests_v17_7_announcement_wiring {
    use super::*;
    use chrono::Local;
    use stock_analysis::announcement::{self, Announcement};

    #[test]
    fn br138_explicit_watch_audience_is_validated_independently() {
        let watch = std::collections::HashSet::from(["TEST_CODE_WATCH".to_string()]);
        let audience = validate_announcement_watch_codes(&watch).expect("valid watch audience");
        assert_eq!(audience, watch);
    }

    #[test]
    fn br138_watch_audience_rejects_blank_codes() {
        let watch = std::collections::HashSet::from(["".to_string()]);
        assert!(validate_announcement_watch_codes(&watch).is_err());
    }

    #[test]
    fn br138_watch_load_failure_remains_explicit_instead_of_empty_audience() {
        let result = collect_announcement_watch_codes(Err(
            "TEST_CODE explicit watch source unavailable".to_string(),
        ));
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn br138_unfinished_watch_load_is_never_awaited_by_outer_tick() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut task = Some(tokio::task::spawn_blocking(move || {
            release_rx
                .recv()
                .expect("test controls completion of the background watch load");
            Err("TEST_CODE watch source unavailable".to_string())
        }));

        let result = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            poll_announcement_watch_load(&mut task),
        )
        .await
        .expect("an unfinished watch load must return immediately");
        assert!(result
            .expect_err("pending watch load is explicit")
            .contains("in progress"));

        release_tx.send(()).expect("release background test task");
        let _ = task
            .take()
            .expect("unfinished task remains owned by the next tick")
            .await;
    }

    #[tokio::test]
    async fn news_concept_refresh_pending_keeps_worker_without_waiting() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut task = Some(tokio::task::spawn_blocking(move || {
            release_rx
                .recv()
                .expect("test releases the retained worker");
            Err("TEST_CODE complete membership batch rejected".to_string())
        }));
        let worker_id = task.as_ref().unwrap().id();

        for _ in 0..2 {
            let result = tokio::time::timeout(
                std::time::Duration::from_millis(50),
                poll_concept_index_refresh(&mut task),
            )
            .await
            .expect("pending concept refresh must not delay the next news tick");
            assert!(result.is_none());
            assert_eq!(task.as_ref().unwrap().id(), worker_id);
        }
        release_tx.send(()).expect("release the background worker");
        let result = task.take().unwrap().await.unwrap();
        assert!(result
            .unwrap_err()
            .contains("complete membership batch rejected"));
    }

    #[tokio::test]
    async fn news_concept_refresh_completion_is_consumed_once_with_batch_identity() {
        let codes = std::collections::HashSet::from(["TEST_CODE".to_string()]);
        let index = std::collections::HashMap::from([(
            "TEST_CONCEPT".to_string(),
            vec!["TEST_CODE".to_string()],
        )]);
        for expected in [
            Ok((codes, index)),
            Err("TEST_CODE provider failure".to_string()),
        ] {
            let completed = expected.clone();
            let mut task = Some(tokio::spawn(async move { completed }));
            let actual = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                loop {
                    if let Some(result) = poll_concept_index_refresh(&mut task).await {
                        break result;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the completed worker is collected by a later tick");
            assert_eq!(actual, expected);
            assert!(task.is_none());
            assert!(poll_concept_index_refresh(&mut task).await.is_none());
        }
    }

    #[test]
    fn br138_watch_failure_does_not_remove_independent_holding_news_codes() {
        let holding_codes = Ok(std::collections::HashSet::from([
            "TEST_CODE_HOLDING".to_string()
        ]));
        let watch_codes: Result<std::collections::HashSet<String>, String> =
            Err("TEST_CODE watch source unavailable".to_string());

        let news_codes = merge_news_monitor_codes(holding_codes, watch_codes.as_ref().ok())
            .expect("independent holding source remains usable");
        assert!(news_codes.contains("TEST_CODE_HOLDING"));
    }

    #[test]
    fn br138_watch_readiness_cannot_short_circuit_outer_tick_tail() {
        for readiness in [
            AnnouncementWatchReadiness::Pending,
            AnnouncementWatchReadiness::Failed,
        ] {
            let mut coordinator =
                NewsOuterTickCoordinator::new(AnnouncementWatchReadiness::Pending);
            let mut callback_counts = [0_u8; NewsOuterTickPhase::ALL.len()];

            for phase in [NewsOuterTickPhase::CriticalFlash] {
                if coordinator.enter(phase) {
                    callback_counts[phase as usize] += 1;
                }
            }
            coordinator.set_watch_readiness(readiness);
            for phase in [
                NewsOuterTickPhase::HoldingEarnings,
                NewsOuterTickPhase::L2,
                NewsOuterTickPhase::Announcement,
                NewsOuterTickPhase::Reset,
                NewsOuterTickPhase::Flush,
                NewsOuterTickPhase::Banner,
                NewsOuterTickPhase::Sleep,
            ] {
                if coordinator.enter(phase) {
                    callback_counts[phase as usize] += 1;
                }
            }

            coordinator
                .finish()
                .expect("pending/failed watch keeps the outer tick contract complete");
            for phase in NewsOuterTickPhase::ALL {
                let expected = u8::from(phase != NewsOuterTickPhase::Announcement);
                assert_eq!(
                    callback_counts[phase as usize],
                    expected,
                    "phase {} callback count for watch {:?}",
                    phase.label(),
                    readiness
                );
            }
        }
    }

    #[test]
    fn br138_missing_user_snapshot_keeps_watch_audience_and_stays_explicit() {
        // BR-226: 无券商且无用户确认快照时, 持仓身份显式排除, 自选受众继续
        let watch = std::collections::HashSet::from(["TEST_CODE_WATCH".to_string()]);
        let (audience, warning) = load_announcement_audience_codes(&watch);
        assert_eq!(audience, watch);
        assert!(warning
            .expect("missing position evidence must remain explicit")
            .contains("user position snapshot not provided"));
    }

    #[test]
    fn br138_stale_positions_do_not_block_independent_watch_audience() {
        let watch = std::collections::HashSet::from(["TEST_CODE_WATCH".to_string()]);
        let (audience, warning) = isolate_announcement_position_failure(
            Err("BR-138 stale position component".to_string()),
            &watch,
        );
        assert_eq!(audience, watch);
        assert!(warning.is_some());
    }

    /// Report from simulate_announcement_loop
    struct AnnouncementLoopReport {
        announcement_attempts: usize,
        /// How many times legacy push would be called for a given external_id
        legacy_attempts: std::collections::HashMap<String, usize>,
    }

    impl AnnouncementLoopReport {
        fn legacy_daily_report_attempts_for(&self, external_id: &str) -> usize {
            self.legacy_attempts.get(external_id).copied().unwrap_or(0)
        }
    }

    /// Simulates the v17.7 announcement loop logic:
    /// 1. Route announcements via the production normalized owner
    /// 2. Track normalized-owned external_ids
    /// 3. Join emitted alerts to the normalized outcome by provider input index
    async fn simulate_announcement_loop(anns: Vec<Announcement>) -> AnnouncementLoopReport {
        // Push via the production BR-137 per-announcement owner.
        let eligible_codes = anns
            .iter()
            .map(|announcement| announcement.code.clone())
            .collect();
        let routed = v17_sources::route_announcements(&anns, &eligible_codes).await;
        let report = routed.source;

        let mut monitor = stock_analysis::monitor::news_monitor::NewsMonitor::new();
        for ann in &anns {
            monitor.linker_mut().register_position(&ann.code, &ann.name);
        }
        let indexed_events =
            monitor.process_announcements_indexed(&anns, &std::collections::HashMap::new());
        for (input_index, _event) in indexed_events {
            assert_ne!(
                announcement_alert_action(input_index, &routed),
                AnnouncementAlertAction::Suppress,
                "valid routed announcement should reach normalized downstream"
            );
        }
        let legacy_attempts = std::collections::HashMap::new();

        AnnouncementLoopReport {
            announcement_attempts: report.pushed,
            legacy_attempts,
        }
    }

    /// Helper to create a test announcement with external_id
    fn test_important_announcement(external_id: &str, code: &str) -> Announcement {
        Announcement {
            code: code.to_string(),
            name: "测试公司".to_string(),
            title: "关于回购股份方案的公告".to_string(),
            date: Local::now().date_naive().format("%Y-%m-%d").to_string(),
            summary: "回购".to_string(),
            content: String::new(),
            level: announcement::AnnLevel::Important,
            reason: "标题含'回购'".to_string(),
            external_id: Some(external_id.to_string()),
            url: Some("https://example.invalid/ann".to_string()),
        }
    }

    /// v17.7 §6 Step 2: Test should FAIL because current news_monitor_loop
    /// directly processes and pushes the same announcement through the legacy path.
    #[tokio::test]
    #[serial_test::serial(cooldown_memo)]
    async fn routed_announcement_is_not_sent_again_as_daily_report() {
        // The production path initializes LATEST_BANNER before dispatch. This isolated
        // test must do the same explicitly; relying on another test's global setup is flaky.
        let _env_guard = crate::TestEnvGuard::dry_run_non_quiet();
        crate::v14_adapter::_reset_dedup_for_test();
        let report = simulate_announcement_loop(vec![test_important_announcement(
            "ann-1",
            "TEST_CODE_ANNOUNCEMENT_1",
        )])
        .await;
        assert_eq!(
            report.announcement_attempts, 1,
            "should route 1 announcement"
        );
        assert_eq!(
            report.legacy_daily_report_attempts_for("ann-1"),
            0,
            "routed announcement should not trigger legacy push"
        );
    }

    #[test]
    fn br138_filtered_normalized_alert_cannot_trigger_downstream_notifications() {
        for disposition in [
            v17_sources::AnnouncementDisposition::FilteredClassification,
            v17_sources::AnnouncementDisposition::FilteredAudience,
            v17_sources::AnnouncementDisposition::FilteredLifecycle,
            v17_sources::AnnouncementDisposition::Failed,
        ] {
            let route =
                v17_sources::AnnouncementSourceRouteReport::with_dispositions_for_test(vec![
                    disposition,
                ]);
            assert_eq!(
                announcement_alert_action(0, &route),
                AnnouncementAlertAction::Suppress
            );
        }
        let route = v17_sources::AnnouncementSourceRouteReport::with_dispositions_for_test(vec![
            v17_sources::AnnouncementDisposition::Pushed,
        ]);
        assert_eq!(
            announcement_alert_action(0, &route),
            AnnouncementAlertAction::NormalizedDownstream
        );
    }

    #[test]
    fn br138_provider_announcement_without_normalized_disposition_fails_closed() {
        let route = v17_sources::AnnouncementSourceRouteReport::default();

        assert_eq!(
            announcement_alert_action(0, &route),
            AnnouncementAlertAction::Suppress,
            "provider announcements without a normalized disposition must never use legacy delivery"
        );
    }

    #[test]
    fn br051_test_event_paths_are_physically_isolated() {
        assert_eq!(
            runtime_data_path(true, "event_bus"),
            std::path::PathBuf::from("data/test/event_bus")
        );
        assert_eq!(
            runtime_data_path(true, "replay_audit"),
            std::path::PathBuf::from("data/test/replay_audit")
        );
        assert_eq!(
            runtime_data_path(false, "event_bus"),
            std::path::PathBuf::from("data/event_bus")
        );
    }
}

#[cfg(test)]
mod tests_multi_timeframe_names {
    use super::ticket_display_label;
    use std::collections::HashMap;

    #[test]
    fn multi_timeframe_label_includes_name_and_falls_back_to_code() {
        let names = HashMap::from([("002131".to_string(), "利欧股份".to_string())]);
        assert_eq!(
            ticket_display_label("002131", &names),
            "利欧股份(002131)"
        );
        assert_eq!(ticket_display_label("603608", &names), "603608");
    }
}
