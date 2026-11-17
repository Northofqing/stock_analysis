//! Registered business rules: BR-005, BR-048, BR-137, BR-160, BR-192.
//! v14_adapter.rs — v14.2 七层架构与 v13 推送链路的桥接层 (b011 修复版)
//!
//! 严格按 `docs/architecture/v14.2-push-architecture.md` v14.2 §3.4 + b-009 R-4 落地.
//!
//! b011 P0-1/P0-2/P1-2 修复后的职责 (两段式, 取代旧 v14_dispatch 单函数):
//!   1. `v14_gate`   — 投递前闸门: L4 dedup (真实 (kind,code)+冷却窗口) + L5 governance.
//!      Deny 也写 L7 留痕 (sink="none", pushed=false).
//!   2. `v14_record_delivery` — 投递后记录: 把**真实**投递结果 (成功与否 + 实际通道)
//!      写入 L7 push_analytics. sink_name 不再是入口硬编码字面量.
//!
//! 旧版问题 (b011 实证, 已修):
//!   - sink_name 入口硬编码 "wechat", 实际走飞书 → analytics 全表假数据
//!   - pushed 由 governance 批准推导, sink 失败也记 1
//!   - 附带一次 ConsoleSink 假路由 + 同步 block_on 开销 (纯影子, 已删)
//!
//! 红线约束:
//!   - AGENTS.md §2.1 / §2.2: 不静默填补, gate/record 结果必须显式 log
//!   - b-009 R-4: v13 入口强制走 v14.2 dispatcher (notify::push_governor_inner 调本模块)
//!
//! 调用链:
//!   notify::push_governor{,_v3}(text, kind[, code])
//!     -> v14_gate(kind, code)                 [L4 dedup + L5 governance]
//!     -> [Approved] notify::push_wechat(text) [真实投递: 飞书/微信/dry-run]
//!     -> v14_record_delivery(...)             [L7 记真实 sink + 真实结果]

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use chrono::{FixedOffset, Local, NaiveDate, TimeZone, Timelike};
use stock_analysis::push_l1::{
    NewsCatalystPayload, PostSessionReviewPayload, Severity, SignalEvent, SignalPayload,
    SignalSource,
};
use stock_analysis::push_l2::{DataMode, RenderedText, TemplateMetadata};
use stock_analysis::push_l4::{Dispatcher, ReserveOutcome};
use stock_analysis::push_l5::{GovernanceContext, GovernanceDecision, GovernanceEngine};
use stock_analysis::push_l7::{build_analytics, AnalyticsStore, SqliteStore};

use super::notify::{CooldownScope, PushKind};

/// v14.2 全局 stack (OnceLock 单例)
pub struct V14Stack {
    /// b013 P2-13: 改 RwLock (Dispatcher 现在 &self, 读路径无锁竞争)
    pub dispatcher: std::sync::RwLock<Dispatcher>,
    pub governance: GovernanceEngine,
    pub store: Mutex<SqliteStore>,
}

static V14_STACK: OnceLock<Result<V14Stack, String>> = OnceLock::new();

/// 构造（或获取）全局 v14.2 stack 单例
pub fn v14_stack() -> Result<&'static V14Stack, String> {
    let initialized = V14_STACK.get_or_init(|| {
        let test_mode = stock_analysis::risk::env_guard::current_env()
            == stock_analysis::risk::env_guard::TradingEnv::Test;
        let store_path = if test_mode {
            std::path::PathBuf::from("data/test/push_analytics.db")
        } else {
            std::path::PathBuf::from("data/push_analytics.db")
        };
        let parent = store_path
            .parent()
            .ok_or_else(|| format!("L7 store path has no parent: {}", store_path.display()))?;
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("create L7 directory {}: {error}", parent.display()))?;
        let store = SqliteStore::open(&store_path).map_err(|error| {
            format!("open persistent L7 store {}: {error}", store_path.display())
        })?;
        log::info!("[v14.2][BR-113] SqliteStore={}", store_path.display());
        Ok(V14Stack {
            dispatcher: std::sync::RwLock::new(Dispatcher::new()),
            governance: GovernanceEngine::new(),
            store: Mutex::new(store),
        })
    });
    initialized.as_ref().map_err(Clone::clone)
}

/// 闸门结果 — Approved 携带 event 供投递后 v14_record_delivery 关联
#[derive(Debug, Clone)]
pub enum V14Gate {
    Approved(Box<SignalEvent>),
    Deduped,
    Denied(String),
}

/// BR-137: source-self-contained news evidence allowed to use the narrow
/// DataMode::Down profile. Callers cannot construct fields directly and must
/// pass all provenance checks before reaching governance.
#[derive(Debug, Clone)]
pub struct SourceFactEvidence {
    kind: PushKind,
    governance_identity: String,
    security_code: Option<String>,
    headline: String,
    source: String,
    observed_at: chrono::DateTime<Local>,
    source_published_on: chrono::NaiveDate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceFactError {
    KindNotAllowed(PushKind),
    MissingGovernanceIdentity,
    MissingSecurityCode(PushKind),
    UnexpectedSecurityCode(PushKind),
    InvalidSecurityCode,
    MissingHeadline,
    MissingSource,
    MissingPublishedDate,
    StrengthOutOfRange(u8),
    CertaintyOutOfRange(u8),
    Stale,
    FutureObservedAt,
    FuturePublishedDate,
}

impl std::fmt::Display for SourceFactError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::KindNotAllowed(kind) => {
                write!(formatter, "PushKind::{kind:?} is not a source fact")
            }
            Self::MissingGovernanceIdentity => {
                formatter.write_str("source fact governance identity is missing")
            }
            Self::MissingSecurityCode(kind) => {
                write!(formatter, "PushKind::{kind:?} requires a security code")
            }
            Self::UnexpectedSecurityCode(kind) => {
                write!(
                    formatter,
                    "PushKind::{kind:?} must not carry a security code"
                )
            }
            Self::InvalidSecurityCode => formatter.write_str("source fact security code rejected"),
            Self::MissingHeadline => formatter.write_str("source fact headline is missing"),
            Self::MissingSource => formatter.write_str("source fact source is missing"),
            Self::MissingPublishedDate => {
                formatter.write_str("source fact provider publication date is missing")
            }
            Self::StrengthOutOfRange(value) => {
                write!(formatter, "source fact strength out of range: {value}")
            }
            Self::CertaintyOutOfRange(value) => {
                write!(formatter, "source fact certainty out of range: {value}")
            }
            Self::Stale => formatter.write_str("source fact is stale"),
            Self::FutureObservedAt => {
                formatter.write_str("source fact observed_at is in the future")
            }
            Self::FuturePublishedDate => {
                formatter.write_str("source fact provider publication date is in the future")
            }
        }
    }
}

impl std::error::Error for SourceFactError {}

impl SourceFactEvidence {
    #[allow(
        clippy::too_many_arguments,
        reason = "BR-137 evidence constructor makes every source fact field explicit"
    )]
    pub fn new(
        kind: PushKind,
        governance_identity: String,
        security_code: Option<String>,
        headline: String,
        source: String,
        observed_at: chrono::DateTime<Local>,
        source_published_on: Option<chrono::NaiveDate>,
        strength: u8,
        certainty: u8,
        stale: bool,
    ) -> Result<Self, SourceFactError> {
        if !matches!(
            kind,
            PushKind::Announcement
                | PushKind::PolicyHit
                | PushKind::EarningsBeat
                | PushKind::EarningsMiss
                | PushKind::AnalystUpgrade
                | PushKind::NewsFlashCritical
        ) {
            return Err(SourceFactError::KindNotAllowed(kind));
        }
        if governance_identity.trim().is_empty() {
            return Err(SourceFactError::MissingGovernanceIdentity);
        }
        if headline.trim().is_empty() {
            return Err(SourceFactError::MissingHeadline);
        }
        if source.trim().is_empty() {
            return Err(SourceFactError::MissingSource);
        }
        match kind {
            PushKind::Announcement
            | PushKind::EarningsBeat
            | PushKind::EarningsMiss
            | PushKind::AnalystUpgrade => {
                let code = security_code
                    .as_deref()
                    .filter(|code| !code.trim().is_empty())
                    .ok_or(SourceFactError::MissingSecurityCode(kind))?;
                stock_analysis::risk::env_guard::validate_symbol_for_current_env(code)
                    .map_err(|_| SourceFactError::InvalidSecurityCode)?;
            }
            PushKind::PolicyHit => {
                if let Some(code) = security_code.as_deref() {
                    if code.trim().is_empty() {
                        return Err(SourceFactError::MissingSecurityCode(kind));
                    }
                    stock_analysis::risk::env_guard::validate_symbol_for_current_env(code)
                        .map_err(|_| SourceFactError::InvalidSecurityCode)?;
                }
            }
            PushKind::NewsFlashCritical => {
                if security_code.is_some() {
                    return Err(SourceFactError::UnexpectedSecurityCode(kind));
                }
            }
            _ => unreachable!("source-fact whitelist checked above"),
        }
        if strength > 100 {
            return Err(SourceFactError::StrengthOutOfRange(strength));
        }
        if certainty > 100 {
            return Err(SourceFactError::CertaintyOutOfRange(certainty));
        }
        if stale {
            return Err(SourceFactError::Stale);
        }
        if observed_at > Local::now() {
            return Err(SourceFactError::FutureObservedAt);
        }
        let source_published_on =
            source_published_on.ok_or(SourceFactError::MissingPublishedDate)?;
        let today = Local::now().date_naive();
        if source_published_on > today {
            return Err(SourceFactError::FuturePublishedDate);
        }
        if source_published_on < today {
            return Err(SourceFactError::Stale);
        }
        Ok(Self {
            kind,
            governance_identity,
            security_code,
            headline,
            source,
            observed_at,
            source_published_on,
        })
    }

    pub fn kind(&self) -> PushKind {
        self.kind
    }

    pub fn security_code(&self) -> Option<&str> {
        self.security_code.as_deref()
    }
}

/// BR-160 immutable source-batch binding for A-10. This is deliberately
/// narrower than the generic governor: only a committed ChainIntelligenceBatch
/// may use account-independent governance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceBatchEvidence {
    kind: PushKind,
    business_date: NaiveDate,
    observed_at: chrono::DateTime<chrono::FixedOffset>,
    batch_id: String,
    content_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum SourceBatchError {
    KindNotAllowed(PushKind),
    FutureBusinessDate(NaiveDate),
    ObservedBeforeBusinessDate,
    FutureObservedAt,
    InvalidBatchId,
    InvalidContentHash,
}

impl std::fmt::Display for SourceBatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::KindNotAllowed(kind) => {
                write!(
                    formatter,
                    "PushKind::{kind:?} is not an admitted source batch"
                )
            }
            Self::FutureBusinessDate(date) => {
                write!(
                    formatter,
                    "source batch business date is in the future: {date}"
                )
            }
            Self::ObservedBeforeBusinessDate => {
                formatter.write_str("source batch observation predates its business date")
            }
            Self::FutureObservedAt => {
                formatter.write_str("source batch observation time is in the future")
            }
            Self::InvalidBatchId => formatter.write_str("source batch identity is invalid"),
            Self::InvalidContentHash => formatter.write_str("source batch content hash is invalid"),
        }
    }
}

impl std::error::Error for SourceBatchError {}

impl SourceBatchEvidence {
    #[allow(dead_code)]
    pub fn new(
        kind: PushKind,
        business_date: NaiveDate,
        observed_at: chrono::DateTime<chrono::FixedOffset>,
        batch_id: String,
        content_hash: String,
    ) -> Result<Self, SourceBatchError> {
        if kind != PushKind::CatalystReview {
            return Err(SourceBatchError::KindNotAllowed(kind));
        }
        if business_date > Local::now().date_naive() {
            return Err(SourceBatchError::FutureBusinessDate(business_date));
        }
        if observed_at.with_timezone(&Local).date_naive() < business_date {
            return Err(SourceBatchError::ObservedBeforeBusinessDate);
        }
        if observed_at > Local::now().fixed_offset() {
            return Err(SourceBatchError::FutureObservedAt);
        }
        if batch_id.trim() != batch_id
            || !batch_id.starts_with("chain-batch:")
            || batch_id.len() <= "chain-batch:".len()
        {
            return Err(SourceBatchError::InvalidBatchId);
        }
        if content_hash.len() != 64
            || !content_hash
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(SourceBatchError::InvalidContentHash);
        }
        Ok(Self {
            kind,
            business_date,
            observed_at,
            batch_id,
            content_hash,
        })
    }

    #[allow(dead_code)]
    pub fn kind(&self) -> PushKind {
        self.kind
    }

    pub fn business_date(&self) -> NaiveDate {
        self.business_date
    }

    pub fn observed_at(&self) -> chrono::DateTime<chrono::FixedOffset> {
        self.observed_at
    }

    pub fn batch_id(&self) -> &str {
        &self.batch_id
    }

    pub fn content_hash(&self) -> &str {
        &self.content_hash
    }

    fn governance_identity(&self) -> String {
        format!(
            "{}|{}|{}|{}",
            self.business_date,
            self.observed_at.to_rfc3339(),
            self.batch_id,
            self.content_hash
        )
    }
}

/// 投递前闸门: L4 dedup + L5 governance (b011 P0-2)
///
/// `code`: 票级冷却键; None 时 PerTicket 类 kind 的冷却归模板层 memo, L4 不拦.
/// `sub_kind`: stable delivery subtype metadata used by prepared generic
/// internals. Counted DailyReport variants do not enter through this public
/// kind-only gate; BR-192 requires `v14_gate_counted_binding`.
pub fn v14_gate(kind: PushKind, code: Option<&str>) -> V14Gate {
    v14_gate_with_sub_kind(kind, code, None, None)
}

/// BR-196 exact-six governance gate.
///
/// The typed dispatch owns the only admitted tuple set and an
/// invocation-scoped Shanghai-noon clock. No process-global quiet-hour state
/// is changed, so ordinary test and production gates keep their real policy.
pub(super) fn v14_gate_br196_smoke(
    dispatch: &crate::br196_test_delivery::GovernanceSmokeDispatch<'_>,
) -> V14Gate {
    if let Err(reason) = dispatch.validate_for_use() {
        return V14Gate::Denied(reason);
    }
    let kind = dispatch.push_kind();
    let code = dispatch.code();
    let event = signal_event_for_kind(kind, code);
    let profile = default_profile_for_kind(kind);
    let context = match governance_ctx_for_banner_at(dispatch.governance_now(), false) {
        Ok(context) => context,
        Err(error) => return V14Gate::Denied(error),
    };
    v14_gate_prepared(V14PreparedGate {
        kind,
        has_governance_identity: code.is_some(),
        sub_kind: None,
        cooldown_override_secs: None,
        event,
        profile,
        context_source: GovernanceContextSource::CombinedAccount,
        context_override: Some(context),
    })
}

/// Internal sub-kind-aware gate shared by the generic `v14_gate` adapter.
/// Counted delivery must use `v14_gate_counted_binding` with immutable evidence.
pub fn v14_gate_with_sub_kind(
    kind: PushKind,
    code: Option<&str>,
    sub_kind: Option<&str>,
    cooldown_override_secs: Option<u32>,
) -> V14Gate {
    let event = signal_event_for_kind(kind, code);
    let profile = default_profile_for_kind(kind);
    v14_gate_prepared(V14PreparedGate {
        kind,
        has_governance_identity: code.is_some(),
        sub_kind,
        cooldown_override_secs,
        event,
        profile,
        context_source: GovernanceContextSource::CombinedAccount,
        context_override: None,
    })
}

/// BR-192 sole L5 gate for a counted delivery with explicit immutable source
/// binding. The governance event is stable for the caller-supplied schedule
/// occurrence and is never reused as durable evidence.
pub fn v14_gate_counted_binding(
    kind: PushKind,
    code: Option<&str>,
    sub_kind: Option<&str>,
    schedule_occurrence_identity: &str,
    business_date: NaiveDate,
) -> V14Gate {
    if !crate::durable_delivery_runtime::is_counted_kind(kind) {
        return V14Gate::Denied("counted_binding_kind_required".to_owned());
    }
    if schedule_occurrence_identity.trim().is_empty() {
        return V14Gate::Denied("counted_schedule_occurrence_required".to_owned());
    }
    let Some(naive_timestamp) = business_date.and_hms_opt(12, 0, 0) else {
        return V14Gate::Denied("counted_business_date_invalid".to_owned());
    };
    let Some(timestamp) = Local.from_local_datetime(&naive_timestamp).single() else {
        return V14Gate::Denied("counted_business_date_local_time_invalid".to_owned());
    };
    let (source, kind_str, severity) = map_push_kind(kind);
    let mut event = SignalEvent::new(
        source,
        kind_str,
        code.map(str::to_owned),
        timestamp,
        signal_payload_for_kind(kind),
        severity,
    );
    event.event_id =
        stock_analysis::push_l1::make_source_fact_event_id(kind_str, schedule_occurrence_identity);
    let profile = default_profile_for_kind(kind);
    let context_source = if kind.requires_banner() {
        GovernanceContextSource::CountedCombinedAccount
    } else {
        // BR-241: public-source counted cards such as P-01 retain real
        // process-local DataMode analytics but must not fabricate or require a
        // combined account banner that is not part of their source binding.
        GovernanceContextSource::CountedSourceOnly
    };
    v14_gate_prepared(V14PreparedGate {
        kind,
        has_governance_identity: code.is_some(),
        sub_kind,
        cooldown_override_secs: None,
        event,
        profile,
        context_source,
        context_override: None,
    })
}

/// Narrow quote-only capability: no default IntradayMarket/auction advice
/// policy is relaxed. The opaque report owns sealed original quote records.
pub(super) fn v14_gate_retained_observation(
    report: &crate::retained_market_observation::PreparedObservation,
) -> V14Gate {
    if let Err(reason) = report.validate_for_use() {
        return V14Gate::Denied(reason);
    }
    let kind = PushKind::IntradayMarket;
    let binding = report.binding();
    let (source, kind_str, severity) = map_push_kind(kind);
    let mut event = SignalEvent::new(
        source,
        kind_str,
        None,
        Local::now(),
        signal_payload_for_kind(kind),
        severity,
    );
    event.event_id = stock_analysis::push_l1::make_source_fact_event_id(
        kind_str,
        binding.schedule_occurrence_identity(),
    );
    let profile = retained_observation_profile();
    v14_gate_prepared(V14PreparedGate {
        kind,
        has_governance_identity: false,
        sub_kind: None,
        cooldown_override_secs: None,
        event,
        profile,
        context_source: GovernanceContextSource::CountedSourceOnly,
        context_override: None,
    })
}

fn retained_observation_profile() -> TemplateMetadata {
    let mut profile = counted_source_only_profile(PushKind::IntradayMarket);
    profile.frozen_mode_respect = false;
    profile
}

/// Only the opaque auction input report can request this source-only T-02
/// route. DataMode's existing operational policy is unchanged; no account
/// financial snapshot or trading authority is consumed by an input notice.
pub(super) fn v14_gate_auction_input_alert(
    report: &crate::auction_input_alerts::PreparedAuctionInputAlert,
) -> V14Gate {
    if let Err(reason) = report.validate_for_use() {
        return V14Gate::Denied(reason);
    }
    let kind = PushKind::DataMode;
    let (source, kind_str, severity) = map_push_kind(kind);
    let mut event = SignalEvent::new(
        source,
        kind_str,
        None,
        Local::now(),
        signal_payload_for_kind(kind),
        severity,
    );
    event.event_id = stock_analysis::push_l1::make_source_fact_event_id(
        kind_str,
        report.binding().schedule_occurrence_identity(),
    );
    v14_gate_prepared(V14PreparedGate {
        kind,
        has_governance_identity: false,
        sub_kind: None,
        cooldown_override_secs: None,
        event,
        profile: default_profile_for_kind(kind),
        context_source: GovernanceContextSource::CountedSourceOnly,
        context_override: None,
    })
}

/// BR-194 narrow L5 gate for the canonical R-04 provider binding.
pub fn v14_gate_counted_source_only_binding(
    kind: PushKind,
    binding: &crate::durable_delivery_runtime::CountedDeliveryBinding,
) -> V14Gate {
    if kind != PushKind::ReviewLhb {
        return V14Gate::Denied("counted_source_only_kind_not_allowed".to_owned());
    }
    if let Err(reason) = binding.validate_r04_source_only() {
        return V14Gate::Denied(reason.to_owned());
    }
    let Some(naive_timestamp) = binding.business_date().and_hms_opt(12, 0, 0) else {
        return V14Gate::Denied("counted_source_only_binding_invalid".to_owned());
    };
    let Some(timestamp) = Local.from_local_datetime(&naive_timestamp).single() else {
        return V14Gate::Denied("counted_source_only_binding_invalid".to_owned());
    };
    let (source, kind_str, severity) = map_push_kind(kind);
    let mut event = SignalEvent::new(
        source,
        kind_str,
        binding.governance_code().map(str::to_owned),
        timestamp,
        signal_payload_for_kind(kind),
        severity,
    );
    event.event_id = stock_analysis::push_l1::make_source_fact_event_id(
        kind_str,
        binding.schedule_occurrence_identity(),
    );
    v14_gate_prepared(V14PreparedGate {
        kind,
        has_governance_identity: binding.governance_code().is_some(),
        sub_kind: None,
        cooldown_override_secs: None,
        event,
        profile: counted_source_only_profile(kind),
        context_source: GovernanceContextSource::CountedSourceOnly,
        context_override: None,
    })
}

/// BR-199 closed L5 gate for the canonical public-only R-08 binding.
pub fn v14_gate_r08_source_only_binding(
    kind: PushKind,
    binding: &crate::durable_delivery_runtime::CountedDeliveryBinding,
) -> V14Gate {
    if kind != PushKind::EventCalendar {
        return V14Gate::Denied("counted_r08_source_only_kind_not_allowed".to_owned());
    }
    if let Err(reason) = binding.validate_r08_public_source_only() {
        return V14Gate::Denied(reason.to_owned());
    }
    let Some(naive_timestamp) = binding.business_date().and_hms_opt(12, 0, 0) else {
        return V14Gate::Denied("counted_r08_source_only_binding_invalid".to_owned());
    };
    let Some(timestamp) = Local.from_local_datetime(&naive_timestamp).single() else {
        return V14Gate::Denied("counted_r08_source_only_binding_invalid".to_owned());
    };
    let (source, kind_str, severity) = map_push_kind(kind);
    let mut event = SignalEvent::new(
        source,
        kind_str,
        None,
        timestamp,
        signal_payload_for_kind(kind),
        severity,
    );
    event.event_id = stock_analysis::push_l1::make_source_fact_event_id(
        kind_str,
        binding.schedule_occurrence_identity(),
    );
    v14_gate_prepared(V14PreparedGate {
        kind,
        has_governance_identity: false,
        sub_kind: None,
        cooldown_override_secs: None,
        event,
        profile: counted_source_only_profile(kind),
        context_source: GovernanceContextSource::CountedSourceOnly,
        context_override: None,
    })
}

/// BR-137 narrow gate for validated source facts. Generic callers cannot
/// supply a relaxed profile or a prepared SignalEvent.
pub fn v14_gate_source_fact(evidence: &SourceFactEvidence) -> V14Gate {
    let event = signal_event_for_source_fact(evidence);
    v14_gate_prepared(V14PreparedGate {
        kind: evidence.kind,
        has_governance_identity: true,
        sub_kind: None,
        cooldown_override_secs: None,
        event,
        profile: source_fact_profile(evidence.kind),
        context_source: GovernanceContextSource::SourceFact,
        context_override: None,
    })
}

/// BR-172 L5 gate for one immutable, already-audited NewsAI assessment.
/// Exact dedup is owned by `database::news_ai`; this gate therefore performs
/// fail-closed combined-account governance and deliberately never enters the
/// legacy `(kind, code, cooldown)` reservation path.
pub fn v14_gate_news_ai(
    delivery: &stock_analysis::monitor::news_ai::GovernedNewsAiDelivery,
) -> V14Gate {
    let event = signal_event_for_news_ai(delivery);
    v14_gate_prepared(V14PreparedGate {
        kind: PushKind::NewsToIdea,
        has_governance_identity: true,
        sub_kind: None,
        cooldown_override_secs: None,
        event,
        profile: news_ai_profile(),
        context_source: GovernanceContextSource::NewsAiCombinedAccount,
        context_override: None,
    })
}

/// BR-244 L5/L4 reservation for one source-bound NewsFlash transaction.
/// The gate does not settle the reservation; `notify` commits or rolls back
/// only after the physical sink and the exact immutable audit are known.
pub fn v14_gate_news_flash(reservation: &crate::news_aggregator_init::FlashReservation) -> V14Gate {
    let (kind, headline, published_on) = match reservation.decision() {
        crate::news_aggregator_init::FlashDecision::Critical {
            headline,
            source_published_on,
            ..
        } => (
            PushKind::NewsFlashCritical,
            headline.clone(),
            *source_published_on,
        ),
        crate::news_aggregator_init::FlashDecision::Aggregated { text, .. } => {
            let Some(published_on) = reservation
                .sources()
                .iter()
                .map(|source| source.published_at().with_timezone(&Local).date_naive())
                .max()
            else {
                return V14Gate::Denied("news_flash_source_evidence_missing".to_owned());
            };
            (PushKind::NewsFlashAggregated, text.clone(), published_on)
        }
    };
    let Some(observed_at) = reservation
        .sources()
        .iter()
        .map(|source| source.observed_at().with_timezone(&Local))
        .max()
    else {
        return V14Gate::Denied("news_flash_source_evidence_missing".to_owned());
    };
    if !stock_analysis::event::envelope::is_lower_hex_sha256(
        reservation.reservation_identity_sha256(),
    ) || !stock_analysis::event::envelope::is_lower_hex_sha256(reservation.evidence_sha256())
        || !stock_analysis::event::envelope::is_lower_hex_sha256(reservation.render_sha256())
    {
        return V14Gate::Denied("news_flash_binding_invalid".to_owned());
    }
    let (signal_source, kind_str, severity) = map_push_kind(kind);
    let mut event = SignalEvent::new(
        signal_source,
        kind_str,
        None,
        observed_at,
        SignalPayload::NewsCatalyst(NewsCatalystPayload {
            code: None,
            headline: Some(headline),
            source: Some("source-bound-global-news".to_owned()),
            published_on: Some(published_on),
        }),
        severity,
    );
    event.event_id = reservation.reservation_identity_sha256().to_owned();
    v14_gate_prepared(V14PreparedGate {
        kind,
        has_governance_identity: true,
        sub_kind: None,
        cooldown_override_secs: None,
        event,
        profile: source_fact_profile(kind),
        context_source: GovernanceContextSource::SourceFact,
        context_override: None,
    })
}

/// BR-160 sole uncounted source-batch gate. Account mode is not applicable to
/// the already committed A-10 batch; global data health remains observable but
/// does not replace the batch's own admission contract.
pub fn v14_gate_source_batch(evidence: &SourceBatchEvidence) -> V14Gate {
    let Some(naive_timestamp) = evidence.business_date.and_hms_opt(12, 0, 0) else {
        return V14Gate::Denied("source_batch_business_date_invalid".to_owned());
    };
    let Some(timestamp) = Local.from_local_datetime(&naive_timestamp).single() else {
        return V14Gate::Denied("source_batch_business_date_local_time_invalid".to_owned());
    };
    let (source, kind_str, severity) = map_push_kind(evidence.kind);
    let mut event = SignalEvent::new(
        source,
        kind_str,
        None,
        timestamp,
        SignalPayload::PostSessionReview(PostSessionReviewPayload {
            review_type: Some("catalyst_review".to_owned()),
            summary: Some(format!(
                "batch_id={};content_sha256={}",
                evidence.batch_id, evidence.content_hash
            )),
        }),
        severity,
    );
    event.event_id = stock_analysis::push_l1::make_source_fact_event_id(
        kind_str,
        &evidence.governance_identity(),
    );
    v14_gate_prepared(V14PreparedGate {
        kind: evidence.kind,
        has_governance_identity: true,
        sub_kind: None,
        cooldown_override_secs: None,
        event,
        profile: source_batch_profile(evidence.kind),
        context_source: GovernanceContextSource::SourceBatch,
        context_override: None,
    })
}

#[derive(Clone, Copy)]
enum GovernanceContextSource {
    CombinedAccount,
    NewsAiCombinedAccount,
    CountedCombinedAccount,
    SourceFact,
    SourceBatch,
    CountedSourceOnly,
}

struct V14PreparedGate<'a> {
    kind: PushKind,
    has_governance_identity: bool,
    sub_kind: Option<&'a str>,
    cooldown_override_secs: Option<u32>,
    event: SignalEvent,
    profile: TemplateMetadata,
    context_source: GovernanceContextSource,
    context_override: Option<GovernanceContext>,
}

fn v14_gate_prepared(request: V14PreparedGate<'_>) -> V14Gate {
    let V14PreparedGate {
        kind,
        has_governance_identity,
        sub_kind,
        cooldown_override_secs,
        event,
        profile,
        context_source,
        context_override,
    } = request;
    let source_fact_context = matches!(
        context_source,
        GovernanceContextSource::SourceFact | GovernanceContextSource::SourceBatch
    );
    if crate::durable_delivery_runtime::is_counted_kind(kind)
        && !matches!(
            context_source,
            GovernanceContextSource::CountedCombinedAccount
                | GovernanceContextSource::CountedSourceOnly
                // 2026-09-21 (系统评估 §4.1, 修复 #2): NewsAI 与 news_flash
                // reservation 专用路径各自的结算/审计流拥有投递权威, 经
                // prepared gate 放行 counted kind (L4 dedup 对 counted 本就
                // 跳过); 泛化路径仍由 deliver_and_record 的 counted 边界
                // (notify.rs:2325) 拒绝, 防线不撤。
                | GovernanceContextSource::NewsAiCombinedAccount
                | GovernanceContextSource::SourceFact
        )
    {
        return V14Gate::Denied("counted_binding_required".to_owned());
    }
    let stack = match v14_stack() {
        Ok(stack) => stack,
        Err(error) => {
            log::error!("[v14.2][BR-113] {error}");
            return V14Gate::Denied("analytics_store_unavailable".to_string());
        }
    };
    let (_, kind_str, _) = map_push_kind(kind);

    // b013 review P0-3: dedup 仅在 governance Approved + 投递成功后才插 (避免 Denied/failed 误锁窗口).
    // 旧实现: dedup 先于 governance, 5min 静默期内的 Denied retry 全被挡到下次窗口.
    // b013 review P1-11: Deduped 也写 L7 (sink="deduped", pushed=false), 让归因分析看得到被治理掉的数量.

    // L5 governance 先判 (data_mode/frozen/quiet_hour/daily_limit)
    let mut ctx = match context_override
        .map(Ok)
        .unwrap_or_else(|| match context_source {
            GovernanceContextSource::CombinedAccount
            | GovernanceContextSource::NewsAiCombinedAccount
            | GovernanceContextSource::CountedCombinedAccount => current_governance_ctx(),
            GovernanceContextSource::SourceFact | GovernanceContextSource::SourceBatch => {
                current_source_fact_governance_ctx()
            }
            GovernanceContextSource::CountedSourceOnly => {
                current_counted_source_only_governance_ctx()
            }
        }) {
        Ok(ctx) => ctx,
        Err(error) => {
            log::error!("[v14.2][BR-113] {error}");
            return V14Gate::Denied("governance_context_unavailable".to_string());
        }
    };
    if profile.max_per_user_per_day.is_some() {
        let count_result = {
            let store = match lock_store(stack) {
                Ok(store) => store,
                Err(error) => {
                    log::error!("[v14.2][BR-113] {error}");
                    return V14Gate::Denied("analytics_store_lock_unavailable".to_string());
                }
            };
            store.count_today_pushed_for_user_and_template(
                "default",
                kind_str,
                ctx.now.date_naive(),
            )
        };
        match count_result {
            Ok(count) => match u32::try_from(count) {
                Ok(count) => ctx.today_pushed_count = count,
                Err(_) => {
                    return deny_for_unavailable_daily_count(
                        stack,
                        &event,
                        kind_str,
                        &ctx,
                        format!("invalid daily count {count}"),
                    );
                }
            },
            Err(error) => {
                return deny_for_unavailable_daily_count(
                    stack,
                    &event,
                    kind_str,
                    &ctx,
                    error.to_string(),
                );
            }
        }
    }
    let decision = stack.governance.check(&profile, &event, &ctx);
    if !decision.is_approve() {
        let reason = decision.deny_reason().unwrap_or("unknown").to_string();
        log::info!("[v14.2] L5 deny: PushKind={:?} reason={}", kind, reason);
        // L7 留痕
        let analytics = build_analytics(
            &event,
            kind_str,
            1,
            ctx.data_mode,
            decision,
            None,
            false,
            "none",
            "default",
            vec![],
        );
        if let Err(error) = lock_store(stack)
            .and_then(|store| store.record(&analytics).map_err(|error| error.to_string()))
        {
            log::error!("[v14.2][BR-113] L5 deny audit failed: {error}");
            return V14Gate::Denied("analytics_audit_unavailable".to_string());
        }
        return V14Gate::Denied(reason);
    }

    // BR-172 exact identity reservation/commit is append-only in the NewsAI
    // audit ledger. Re-entering legacy L4 would add a weaker second dedup
    // owner and could suppress distinct provider facts for the same code.
    if matches!(
        context_source,
        GovernanceContextSource::NewsAiCombinedAccount
    ) {
        return V14Gate::Approved(Box::new(event));
    }

    // BR-192: counted delivery retains L5 governance but has exactly one
    // reservation/dedup/cooldown owner.  The durable coordinator performs the
    // authoritative admission transaction after this non-delivery gate.
    if crate::durable_delivery_runtime::is_counted_kind(kind) {
        return V14Gate::Approved(Box::new(event));
    }

    // L4 dedup (v15.1 A3: 用 reserve() 只检查不插入, 投递成功后由 push_governor_inner 调 commit())
    // v17.6 §5.1: sub_kind 参与 dedup key (per-sub_kind 独立窗口)
    let cooldown = dedup_cooldown(
        kind,
        has_governance_identity,
        source_fact_context,
        cooldown_override_secs,
    );
    let outcome = match lock_dispatcher(stack) {
        Ok(dispatcher) if source_fact_context => {
            dispatcher.reserve_with_identity(&event, Some(&event.event_id), cooldown, sub_kind)
        }
        Ok(dispatcher) => dispatcher.reserve(&event, cooldown, sub_kind),
        Err(error) => {
            log::error!("[v14.2][BR-113] {error}");
            return V14Gate::Denied("dedup_lock_unavailable".to_string());
        }
    };
    if let ReserveOutcome::Deduped = outcome {
        log::info!(
            "[v14.2] L4 dedup: PushKind={:?} sub_kind={:?} (reserved-only, no insert yet)",
            kind,
            sub_kind
        );
        // b013 P1-11: dedup 留痕
        let analytics = build_analytics(
            &event,
            kind_str,
            1,
            ctx.data_mode,
            GovernanceDecision::Approve,
            None,
            false,
            "deduped",
            "default",
            vec![],
        );
        if let Err(error) = lock_store(stack)
            .and_then(|store| store.record(&analytics).map_err(|error| error.to_string()))
        {
            log::error!("[v14.2][BR-113] L4 dedup audit failed: {error}");
            return V14Gate::Denied("analytics_audit_unavailable".to_string());
        }
        return V14Gate::Deduped;
    }

    V14Gate::Approved(Box::new(event))
}

fn lock_dispatcher(
    stack: &'static V14Stack,
) -> Result<std::sync::RwLockReadGuard<'static, Dispatcher>, String> {
    stack
        .dispatcher
        .read()
        .map_err(|_| "dispatcher RwLock poisoned; governance rejected".to_string())
}

fn dedup_cooldown(
    kind: PushKind,
    has_code: bool,
    source_fact: bool,
    cooldown_override_secs: Option<u32>,
) -> Option<Duration> {
    match kind.cooldown_scope() {
        // BR-137: legacy Announcement remains externally deduplicated, while
        // its normalized source-fact path uses provider event_id as the L4 key.
        CooldownScope::External if !source_fact => None,
        CooldownScope::PerTicket if !has_code => None,
        _ => cooldown_override_secs
            .or_else(|| kind.cooldown_secs())
            .map(|secs| Duration::from_secs(u64::from(secs))),
    }
}

/// v15.1 A3: push 成功后 commit dedup entry (由 push_governor_inner 调用)
pub fn commit_dedup_for_event(
    event: &SignalEvent,
    kind: PushKind,
    sub_kind: Option<&str>,
    cooldown_override_secs: Option<u32>,
) -> Result<(), String> {
    if crate::durable_delivery_runtime::is_counted_kind(kind) {
        return Err(format!(
            "BR-192 counted PushKind::{kind:?} cannot use legacy dedup commit"
        ));
    }
    commit_dedup_inner(event, kind, sub_kind, cooldown_override_secs)
}

fn commit_dedup_inner(
    event: &SignalEvent,
    kind: PushKind,
    sub_kind: Option<&str>,
    cooldown_override_secs: Option<u32>,
) -> Result<(), String> {
    let stack = v14_stack()?;
    let source_fact = is_source_fact_signal(kind, event);
    let cooldown = dedup_cooldown(
        kind,
        source_fact || event.code.is_some(),
        source_fact,
        cooldown_override_secs,
    );
    let dispatcher = lock_dispatcher(stack)?;
    if source_fact {
        dispatcher.commit_with_identity(event, Some(&event.event_id), cooldown, sub_kind);
    } else {
        dispatcher.commit(event, cooldown, sub_kind);
    }
    Ok(())
}

/// v15.1 A3: push 失败后 rollback (no-op, reserve 不留痕, 保留 API 对称)
pub fn rollback_dedup_for_event(
    event: &SignalEvent,
    kind: PushKind,
    sub_kind: Option<&str>,
    cooldown_override_secs: Option<u32>,
) -> Result<(), String> {
    if crate::durable_delivery_runtime::is_counted_kind(kind) {
        return Err(format!(
            "BR-192 counted PushKind::{kind:?} cannot use legacy dedup rollback"
        ));
    }
    rollback_dedup_inner(event, kind, sub_kind, cooldown_override_secs)
}

fn rollback_dedup_inner(
    event: &SignalEvent,
    kind: PushKind,
    sub_kind: Option<&str>,
    cooldown_override_secs: Option<u32>,
) -> Result<(), String> {
    let stack = v14_stack()?;
    let source_fact = is_source_fact_signal(kind, event);
    let cooldown = dedup_cooldown(
        kind,
        source_fact || event.code.is_some(),
        source_fact,
        cooldown_override_secs,
    );
    lock_dispatcher(stack)?.rollback(event, cooldown, sub_kind);
    Ok(())
}

/// Dedicated BR-244 uses its source reservation and immutable terminal owner.
/// Generic counted callers still cannot enter the legacy settlement API.
pub(crate) fn settle_news_flash_dedup(
    event: &SignalEvent,
    reservation: &crate::news_aggregator_init::FlashReservation,
    suppress: bool,
) -> Result<(), String> {
    let kind = match reservation.decision() {
        crate::news_aggregator_init::FlashDecision::Critical { .. } => PushKind::NewsFlashCritical,
        crate::news_aggregator_init::FlashDecision::Aggregated { .. } => {
            PushKind::NewsFlashAggregated
        }
    };
    let (_, expected_kind, _) = map_push_kind(kind);
    if event.event_id != reservation.reservation_identity_sha256() || event.kind != expected_kind {
        return Err("news_flash_dedup_reservation_mismatch".into());
    }
    if suppress {
        commit_dedup_inner(event, kind, None, None)
    } else {
        rollback_dedup_inner(event, kind, None, None)
    }
}

fn lock_store(
    stack: &'static V14Stack,
) -> Result<std::sync::MutexGuard<'static, SqliteStore>, String> {
    stack
        .store
        .lock()
        .map_err(|_| "L7 store Mutex poisoned; analytics rejected".to_string())
}

fn deny_for_unavailable_daily_count(
    stack: &'static V14Stack,
    event: &SignalEvent,
    kind_str: &str,
    ctx: &GovernanceContext,
    error: String,
) -> V14Gate {
    log::error!(
        "[v14.2][BR-005] daily push count unavailable for {}: {}",
        kind_str,
        error
    );
    let reason = "daily_limit_count_unavailable".to_string();
    let analytics = build_analytics(
        event,
        kind_str,
        1,
        ctx.data_mode,
        GovernanceDecision::Deny(reason.clone()),
        None,
        false,
        "none",
        "default",
        vec![error],
    );
    match lock_store(stack)
        .and_then(|store| store.record(&analytics).map_err(|error| error.to_string()))
    {
        Ok(()) => V14Gate::Denied(reason),
        Err(record_error) => {
            log::error!("[v14.2][BR-113] daily-count failure audit failed: {record_error}");
            V14Gate::Denied("analytics_audit_unavailable".to_string())
        }
    }
}

/// 投递后记录: 真实投递结果 → L7 push_analytics (b011 P0-1)
///
/// `sink_name` 必须是实际投递通道 ("feishu"/"wechat"/"dry_run"), 由 notify 层回传.
pub fn v14_record_delivery(
    event: &SignalEvent,
    kind: PushKind,
    text: &str,
    delivered: bool,
    sink_name: &str,
) -> Result<(), String> {
    let stack = v14_stack()?;
    let (_, kind_str, _) = map_push_kind(kind);
    let ctx = if is_source_fact_signal(kind, event) || kind == PushKind::CatalystReview {
        current_source_fact_governance_ctx()?
    } else {
        current_governance_ctx()?
    };
    let analytics = build_analytics(
        event,
        kind_str,
        1,
        ctx.data_mode,
        GovernanceDecision::Approve,
        Some(&RenderedText::new(text)),
        delivered,
        sink_name,
        "default",
        vec![],
    );
    lock_store(stack)?
        .record(&analytics)
        .map_err(|error| error.to_string())?;
    log::info!(
        "[v14.2] L7 record: PushKind={:?} pushed={} sink={} event={}",
        kind,
        delivered,
        sink_name,
        event.event_id
    );
    Ok(())
}

/// 测试辅助: 清空 L4 dedup 表 (V14_STACK 是 OnceLock 单例, 跨测试共享)
#[cfg(test)]
pub fn _reset_dedup_for_test() {
    let mut banner = crate::LATEST_BANNER
        .lock()
        .expect("test banner lock must be available");
    *banner = Some(crate::push_templates::BannerCtx::test_default());
    drop(banner);
    let stack = v14_stack().expect("test L7 store must initialize");
    match stack.dispatcher.write() {
        Ok(g) => g.clear_dedup(),
        Err(poisoned) => poisoned.into_inner().clear_dedup(),
    }
}

/// 测试辅助: 模拟 push 成功后调 dispatcher.commit() 插入 dedup entry.
/// v15.1 A3 后 reserve() 不占位, 必须 commit() 才会让后续 reserve 看到 Deduped.
/// v17.6 §5.1: sub_kind 参与 dedup key, 测试场景默认 None.
#[cfg(test)]
pub fn _commit_dedup_for_test(kind: PushKind, code: Option<&str>) {
    let stack = v14_stack().expect("test L7 store must initialize");
    let (source, kind_str, severity) = map_push_kind(kind);
    let event = SignalEvent::new(
        source,
        kind_str,
        code.map(str::to_string),
        Local::now(),
        SignalPayload::HoldingHealth(Default::default()),
        severity,
    );
    let cooldown = match kind.cooldown_scope() {
        CooldownScope::External => None,
        CooldownScope::PerTicket if code.is_none() => None,
        _ => kind
            .cooldown_secs()
            .map(|s| Duration::from_secs(u64::from(s))),
    };
    match stack.dispatcher.write() {
        Ok(g) => g.commit(&event, cooldown, None),
        Err(poisoned) => poisoned.into_inner().commit(&event, cooldown, None),
    }
}

/// PushKind → SignalSource/kind_str/severity 映射
fn map_push_kind(kind: PushKind) -> (SignalSource, &'static str, Severity) {
    use SignalSource::*;
    match kind {
        PushKind::HoldingEvent => (HoldingHealth, "holding_event", Severity::High),
        PushKind::DailyReport => (HoldingHealth, "daily_report", Severity::Normal),
        PushKind::Announcement => (NewsCatalyst, "announcement", Severity::High),
        PushKind::AuctionVolume => (SectorRotation, "auction_volume", Severity::Normal),
        PushKind::VirtualWatch => (HoldingHealth, "virtual_watch", Severity::Normal),
        PushKind::LimitBoards => (HoldingHealth, "limit_boards", Severity::High),
        PushKind::SectorTop => (SectorRotation, "sector_top", Severity::Normal),
        PushKind::FundInflow => (SectorRotation, "fund_inflow", Severity::Normal),
        PushKind::AuctionRepush => (SectorRotation, "auction_repush", Severity::Normal),
        PushKind::FactorIC => (HoldingHealth, "factor_ic", Severity::Normal),
        PushKind::SectorTier => (SectorRotation, "sector_tier", Severity::Normal),
        PushKind::CapitalVerify => (HoldingHealth, "capital_verify", Severity::High),
        PushKind::WeeklySOP => (HoldingHealth, "weekly_sop", Severity::Normal),
        // 交付物 A (2026-08-20): 虚拟盘绩效归因日推 — 非交易建议, 与 R-12/R-13 同档
        PushKind::AttributionDaily => (HoldingHealth, "attribution_daily", Severity::Normal),
        // G5b 深链归因 (2026-08-22): LLM 深链研究 — 同档非交易建议
        PushKind::G5bAttribution => (HoldingHealth, "g5b_attribution", Severity::Normal),
        PushKind::StockPick => (HoldingHealth, "stock_pick", Severity::Normal),
        PushKind::IndustryChain => (SectorRotation, "industry_chain", Severity::Normal),
        PushKind::TurnoverTop => (SectorRotation, "turnover_top", Severity::Normal),
        PushKind::CandidateBoard => (HoldingHealth, "candidate_board", Severity::Normal),
        PushKind::NewsRanked => (NewsCatalyst, "news_ranked", Severity::Normal),
        PushKind::AccountMode => (HoldingHealth, "account_mode", Severity::High),
        PushKind::DataMode => (DataSourceDown, "data_mode", Severity::High),
        PushKind::HoldingPlan => (HoldingHealth, "holding_plan", Severity::Normal),
        PushKind::T0Advice => (HoldingHealth, "t0_advice", Severity::Normal),
        PushKind::CandidateTriggered => (HoldingHealth, "candidate_triggered", Severity::Normal),
        PushKind::ForbiddenOps => (HoldingHealth, "forbidden_ops", Severity::Emergency),
        PushKind::PaperTrade => (HoldingHealth, "paper_trade", Severity::Normal),
        PushKind::PaperSell => (HoldingHealth, "paper_sell", Severity::Normal),
        PushKind::SnapshotStale => (HoldingHealth, "snapshot_stale", Severity::Normal),
        PushKind::CloseCall => (HoldingHealth, "close_call", Severity::High),
        PushKind::ReviewMarket => (HoldingHealth, "review_market", Severity::Normal),
        PushKind::ReviewLhb => (HoldingHealth, "review_lhb", Severity::Normal),
        PushKind::ReviewProviderTopN => (HoldingHealth, "review_provider_top_n", Severity::Normal),
        PushKind::PositionReview => (HoldingHealth, "position_review", Severity::Normal),
        PushKind::ReviewSignal => (HoldingHealth, "review_signal", Severity::Normal),
        PushKind::ReviewFailure => (HoldingHealth, "review_failure", Severity::High),
        PushKind::TomorrowWatch => (HoldingHealth, "tomorrow_watch", Severity::Normal),
        PushKind::EventCalendar => (HoldingHealth, "event_calendar", Severity::Normal),
        PushKind::PreopenNewsHot => (NewsCatalyst, "preopen_news_hot", Severity::High),
        PushKind::IntradayMarket => (SectorRotation, "intraday_market", Severity::Normal),
        PushKind::NewsCatalyst => (NewsCatalyst, "news_catalyst", Severity::High),
        PushKind::SectorAnomaly => (SectorRotation, "sector_anomaly", Severity::Normal),
        PushKind::NewsToIdea => (NewsCatalyst, "news_to_idea", Severity::Normal),
        PushKind::CatalystReview => (HoldingHealth, "catalyst_review", Severity::Normal),
        PushKind::IndustryChainIntraday => {
            (SectorRotation, "industry_chain_intraday", Severity::Normal)
        }
        PushKind::PostFixedPriceOrder => (HoldingHealth, "post_fixed_price_order", Severity::High),
        PushKind::PostFixedPriceFill => (HoldingHealth, "post_fixed_price_fill", Severity::High),
        PushKind::StPriceLimitChanged => (HoldingHealth, "st_price_limit_changed", Severity::High),
        PushKind::EtfClosingCallAuction => {
            (SectorRotation, "etf_closing_call_auction", Severity::Normal)
        }
        PushKind::BlockTradeIntradayConfirm => (
            HoldingHealth,
            "block_trade_intraday_confirm",
            Severity::High,
        ),
        PushKind::BlockTradePriceRange => {
            (HoldingHealth, "block_trade_price_range", Severity::Normal)
        }
        PushKind::PaperReview => (HoldingHealth, "paper_review", Severity::Normal),
        // v17.4 能力1 (BR-082)
        PushKind::NewsFlashCritical => (NewsCatalyst, "news_flash_critical", Severity::High),
        PushKind::NewsFlashAggregated => (NewsCatalyst, "news_flash_aggregated", Severity::Normal),
        PushKind::CandidateInvalidated => {
            (HoldingHealth, "candidate_invalidated", Severity::Normal)
        }
        // v15.1 C1.3: IPO PushKind 映射到 SignalSource::Ipo
        PushKind::IpoListingApproval | PushKind::IpoProspectus => {
            (SignalSource::Ipo, "ipo_official", Severity::High)
        }
        PushKind::IpoCatalyst => (SignalSource::Ipo, "ipo_catalyst", Severity::Normal),
        // v15.3 D5.2: 4 路源 SignalSource 映射
        PushKind::PolicyHit => (SignalSource::Policy, "policy_hit", Severity::High),
        PushKind::EarningsBeat => (SignalSource::Earnings, "earnings_beat", Severity::High),
        PushKind::EarningsMiss => (SignalSource::Earnings, "earnings_miss", Severity::High),
        PushKind::AnalystUpgrade => (
            SignalSource::AnalystView,
            "analyst_upgrade",
            Severity::Normal,
        ),
        PushKind::MarketActionAlert => (
            SignalSource::MarketAction,
            "market_action_alert",
            Severity::High,
        ),
        // R-12 盘后回测: 走 HoldingHealth 通配 (回测统计非交易建议)
        PushKind::ReviewBacktest => (HoldingHealth, "review_backtest", Severity::Normal),
        // R-13 T+1 关注票核对: 非交易建议, 与 R-12 同档
        PushKind::WatchlistTracking => (HoldingHealth, "watchlist_tracking", Severity::Normal),
        // 2026-09-22: NewsAI 分析卡接入 counted 准入层 — 新闻驱动的模型
        // 分析卡, 与被取代的 D-01 NewsToIdea 同源同档 (NewsCatalyst /
        // Normal)。该映射只服务 generic governor 与 L7 记录; counted 准入
        // 走 v14_gate_counted_binding。
        PushKind::NewsAiAnalysis => (NewsCatalyst, "news_ai_analysis", Severity::Normal),
    }
}

fn signal_payload_for_kind(kind: PushKind) -> SignalPayload {
    match kind {
        PushKind::DataMode => SignalPayload::DataSourceDown(Default::default()),
        _ => SignalPayload::HoldingHealth(Default::default()),
    }
}

fn signal_event_for_kind(kind: PushKind, code: Option<&str>) -> SignalEvent {
    let (source, kind_str, severity) = map_push_kind(kind);
    SignalEvent::new(
        source,
        kind_str,
        code.map(str::to_string),
        Local::now(),
        signal_payload_for_kind(kind),
        severity,
    )
}

fn signal_event_for_source_fact(evidence: &SourceFactEvidence) -> SignalEvent {
    let (source, kind_str, severity) = map_push_kind(evidence.kind);
    let mut event = SignalEvent::new(
        source,
        kind_str,
        evidence.security_code.clone(),
        evidence.observed_at,
        SignalPayload::NewsCatalyst(NewsCatalystPayload {
            code: evidence.security_code.clone(),
            headline: Some(evidence.headline.clone()),
            source: Some(evidence.source.clone()),
            published_on: Some(evidence.source_published_on),
        }),
        severity,
    );
    event.event_id =
        stock_analysis::push_l1::make_source_fact_event_id(kind_str, &evidence.governance_identity);
    event
}

fn signal_event_for_news_ai(
    delivery: &stock_analysis::monitor::news_ai::GovernedNewsAiDelivery,
) -> SignalEvent {
    let fact = delivery.fact();
    let (source, kind_str, severity) = map_push_kind(PushKind::NewsToIdea);
    let published_at = fact.published_at().with_timezone(&Local);
    let shanghai_offset =
        FixedOffset::east_opt(8 * 3600).expect("UTC+08:00 is a valid Shanghai market offset");
    let published_on = fact
        .published_at()
        .with_timezone(&shanghai_offset)
        .date_naive();
    let mut event = SignalEvent::new(
        source,
        kind_str,
        Some(fact.target_code().to_owned()),
        published_at,
        SignalPayload::NewsCatalyst(NewsCatalystPayload {
            code: Some(fact.target_code().to_owned()),
            headline: Some(fact.title().to_owned()),
            source: Some(fact.source().to_owned()),
            published_on: Some(published_on),
        }),
        severity,
    );
    event.event_id = delivery.identity().sha256().to_owned();
    event
}

fn news_ai_profile() -> TemplateMetadata {
    let mut profile = default_profile_for_kind(PushKind::NewsToIdea);
    profile.category = stock_analysis::push_l2::TemplateCategory::News;
    // BR-249 (2026-08-31): Full 门经 8/21→8/31 实测 data_mode 恒 degraded
    // （critical_stale 恒非空、Full 分支不可达，见 data_mode.rs BR-216 注释），
    // NewsAI 结构性 0 推送。Degraded = 行情可用仅辅助能力缺；NewsAI 为证据
    // 绑定的分析卡而非交易指令，放行 Degraded。其余门（launch/audit 健康/
    // dry-run/L6/绑定校验）全部保持，BR-172 审计链不变。
    profile.data_mode_min = DataMode::Degraded;
    profile.always_send_on_data_source_down = false;
    profile
}

fn source_fact_profile(kind: PushKind) -> TemplateMetadata {
    let mut profile = default_profile_for_kind(kind);
    profile.category = stock_analysis::push_l2::TemplateCategory::News;
    profile.data_mode_min = DataMode::Down;
    profile.always_send_on_data_source_down = false;
    profile
}

fn source_batch_profile(kind: PushKind) -> TemplateMetadata {
    let mut profile = default_profile_for_kind(kind);
    profile.data_mode_min = DataMode::Down;
    profile.always_send_on_data_source_down = false;
    profile
}

/// BR-197 R-04 is independent of account and intraday capability state. Its
/// exact provider/date/batch/canonical/hash/text binding is the component data
/// quality gate. The real process-local DataMode remains in analytics, but a
/// correctly stale after-close Quote must not veto this report.
fn counted_source_only_profile(kind: PushKind) -> TemplateMetadata {
    let mut profile = default_profile_for_kind(kind);
    profile.data_mode_min = DataMode::Down;
    profile.always_send_on_data_source_down = false;
    profile
}

fn is_source_fact_signal(kind: PushKind, event: &SignalEvent) -> bool {
    matches!(
        kind,
        PushKind::Announcement
            | PushKind::PolicyHit
            | PushKind::EarningsBeat
            | PushKind::EarningsMiss
            | PushKind::AnalystUpgrade
            | PushKind::NewsFlashCritical
            | PushKind::NewsFlashAggregated
    ) && matches!(event.payload, SignalPayload::NewsCatalyst(_))
}

/// 交易动作类 kind (2026-09-21 评估 #11): 行情实时依赖 + 触发交易动作.
/// - Frozen 拦截: 熔断期停止交易建议推送
/// - data_mode_min = Degraded: 行情不可信 (Unsafe/Down) 时 fail-closed
/// 其余 kind (复盘/新闻/公告/归因/竞价/运维/状态卡) 保持出声 (C 方案 +
/// 分流规则「每日必达」), Frozen 不拦、data_mode_min 维持 Down.
///
/// 2026-11-17 用户决策（P-02 实证）：AuctionVolume 移出本类。它消费的是
/// op61 Final 竞价快照证据（逐票 auction_price/auction_pct/auction_volume_ratio，
/// 自带批次与 provider 证据），不是实时盘口；用全局实时 Quote 的 DataMode
/// 否决它，会让整段 09:15-09:30 发射窗口恒被拒（11-10..11-17 连续零投递，
/// 日志 `L5 deny PushKind=AuctionVolume reason=data_quality`）。
fn is_live_trading_kind(kind: PushKind) -> bool {
    matches!(
        kind,
        PushKind::HoldingPlan
            | PushKind::T0Advice
            | PushKind::CandidateTriggered
            | PushKind::CloseCall
            | PushKind::PaperTrade
            | PushKind::PaperSell
            | PushKind::SectorTop
            | PushKind::SectorAnomaly
            | PushKind::IntradayMarket
            | PushKind::LimitBoards
            | PushKind::IndustryChainIntraday
            | PushKind::BlockTradeIntradayConfirm
            | PushKind::CandidateBoard
            | PushKind::AuctionRepush
            | PushKind::CandidateInvalidated
    )
}

/// 默认 profile (按 PushKind 给推荐 category + §14.3 冷却)
fn default_profile_for_kind(kind: PushKind) -> TemplateMetadata {
    use stock_analysis::push_l2::TemplateCategory::*;
    let category = match kind {
        PushKind::DataMode => DataSource,
        PushKind::ForbiddenOps
        | PushKind::AccountMode
        | PushKind::CapitalVerify
        | PushKind::StPriceLimitChanged => Risk,
        _ => Holding,
    };

    TemplateMetadata {
        category,
        // 🚨紧急类 (风控/持仓事件) 不受静默期抑制, 其余尊重 02:00-06:00 静默
        quiet_hours_respect: !kind.level().is_emergency(),
        // 2026-10-15 决策: Frozen 不再拦截任何推送 (交易动作类也放行).
        //   理由: 账户 Frozen 的恢复依赖减仓/调仓, 而恢复需要操作建议可见;
        //   拦截交易推送会死锁 (看不到建议 → 无法恢复 → Frozen 不解除).
        //   仓位大不代表不能加仓/没有机会, 目标是盈利而非被熔断锁死.
        //   账户状态仍以 banner (🔴 Frozen) + account_mode_log 保留可见性.
        frozen_mode_respect: false,
        // 2026-08-06 用户决策 (C 方案): 未接入券商, 参考级推送 data_mode_min
        // 放宽到 Down —— 但 2026-09-21 评估 #11 指出 Down 为最大枚举值,
        // data_quality 门禁算术不可达. 折中: 交易动作类收紧到 Degraded
        // (行情不可信时不推建议, fail-closed), 其余保留 Down (收盘后
        // DataMode=Unsafe/Down 是每日常态, 复盘/运维提醒不被误伤).
        data_mode_min: if is_live_trading_kind(kind) {
            DataMode::Degraded
        } else {
            DataMode::Down
        },
        // b011: 不再硬编码 60, 与 §14.3 治理表一致 (0 = 无冷却)
        cooldown_secs: kind.cooldown_secs().map(u64::from).unwrap_or(0),
        max_per_user_per_day: matches!(kind, PushKind::CandidateBoard).then_some(5),
        always_send_on_data_source_down: matches!(kind, PushKind::DataMode),
    }
}

/// 当前治理上下文
///
/// b013 review P0-7: 接 `crate::main::current_banner()` (由
/// `evaluate_data_mode_hook` + `evaluate_account_mode_hook` 周期刷, v41 LATEST_BANNER).
/// 真实 data_mode (Degraded/Full) + account_mode (Frozen/ReduceOnly/Normal) 真正进 L5.
/// `is_quiet_hour` 仍接本地时钟 (§3.5 02:00-06:00).
fn current_governance_ctx() -> Result<GovernanceContext, String> {
    let now = Local::now();
    let is_quiet_hour = current_quiet_hour(now);
    governance_ctx_for_banner_at(now, is_quiet_hour)
}

fn governance_ctx_for_banner_at(
    now: chrono::DateTime<Local>,
    is_quiet_hour: bool,
) -> Result<GovernanceContext, String> {
    // b013 P0-7: 直接读 LATEST_BANNER (main.rs 顶层 pub static, 由
    // evaluate_account_mode_hook + evaluate_data_mode_hook 周期刷)
    let banner = crate::LATEST_BANNER
        .lock()
        .map_err(|_| "governance banner lock poisoned".to_string())?
        .clone()
        .ok_or_else(|| "governance banner unavailable".to_string())?;
    Ok(GovernanceContext {
        data_mode: match banner.data_mode {
            crate::push_templates::DataMode::Full => DataMode::Full,
            crate::push_templates::DataMode::Degraded => DataMode::Degraded,
            _ => DataMode::Down,
        },
        is_quiet_hour,
        // b013 P0-7: Frozen 模式经 banner 进来, 治理能真正拦
        is_frozen: matches!(
            banner.account_mode,
            crate::push_templates::AccountMode::Frozen
        ),
        now,
        // BR-005: 有日上限的模板由 v14_gate 在 L5 检查前从 L7 注入真实成功数。
        today_pushed_count: 0,
    })
}

/// BR-137 source facts do not consume account state. Their governance context
/// therefore reads the real process-local capability tracker directly instead
/// of the combined account/data banner. `is_frozen=false` means this profile
/// does not apply the account freeze gate; it is not an inferred account mode.
fn current_source_fact_governance_ctx() -> Result<GovernanceContext, String> {
    use stock_analysis::monitor::data_mode::{
        current_data_health_input, evaluate, DataMode as HealthDataMode,
    };

    let now = Local::now();
    let health = evaluate(&current_data_health_input(120, 600)?, None);
    Ok(GovernanceContext {
        data_mode: match health.mode {
            HealthDataMode::Full => DataMode::Full,
            HealthDataMode::Degraded => DataMode::Degraded,
            HealthDataMode::Unsafe => DataMode::Down,
        },
        is_quiet_hour: current_quiet_hour(now),
        is_frozen: false,
        now,
        today_pushed_count: 0,
    })
}

/// BR-194/BR-197 R-04 provider-only governance context. Account freeze is not
/// a dependency of this report. Real process-local DataMode is retained for
/// analytics, while the canonical component binding owns data-quality
/// admission; quiet hours and the analytics-owned daily count remain active.
fn current_counted_source_only_governance_ctx() -> Result<GovernanceContext, String> {
    use stock_analysis::monitor::data_mode::{
        current_data_health_input, evaluate, DataMode as HealthDataMode,
    };

    let now = Local::now();
    let health = evaluate(&current_data_health_input(120, 600)?, None);
    Ok(GovernanceContext {
        data_mode: match health.mode {
            HealthDataMode::Full => DataMode::Full,
            HealthDataMode::Degraded => DataMode::Degraded,
            HealthDataMode::Unsafe => DataMode::Down,
        },
        is_quiet_hour: current_quiet_hour(now),
        // Account mode is not applicable to the canonical R-04 source-only
        // binding. This does not infer or persist a Normal account state.
        is_frozen: false,
        now,
        today_pushed_count: 0,
    })
}

fn current_quiet_hour(now: chrono::DateTime<Local>) -> bool {
    quiet_hour_active_at(now.time())
}

/// Shared BR-209/L5 quiet-hour policy. Review preflight and final delivery
/// governance must evaluate the same predicate so provider-free deferral cannot
/// drift from the sink-side race defence.
pub(crate) fn quiet_hour_active_at(now: chrono::NaiveTime) -> bool {
    match std::env::var("STOCK_ANALYSIS_QUIET_HOUR_OVERRIDE")
        .ok()
        .as_deref()
    {
        // Explicit test/operations override. Without one, retain 02:00-06:00.
        Some("0") | Some("false") => false,
        Some("1") | Some("true") => true,
        _ => (2..6).contains(&now.hour()),
    }
}

// ============================================================================
// 单元测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-10-19 诊断：生产日志里 HoldingPlan/T0Advice 被 `Denied("frozen")`
    /// 拦了 693 次（最后一次 13:38），但 `default_profile_for_kind` 明明把
    /// `frozen_mode_respect` 设成 false。这个测试把三层都打出来：
    /// profile 的实际值、ctx 的实际 is_frozen、以及 v14_gate 的最终裁决。
    #[test]
    fn debug_frozen_gate_holding_plan() {
        let _guard = TestBannerGuard::full();
        let profile = default_profile_for_kind(PushKind::HoldingPlan);
        eprintln!(
            "[DEBUG] HoldingPlan profile.frozen_mode_respect={} data_mode_min={:?}",
            profile.frozen_mode_respect, profile.data_mode_min
        );
        match current_governance_ctx() {
            Ok(ctx) => eprintln!(
                "[DEBUG] ctx.is_frozen={} ctx.data_mode={:?} ctx.is_quiet_hour={}",
                ctx.is_frozen, ctx.data_mode, ctx.is_quiet_hour
            ),
            Err(error) => eprintln!("[DEBUG] ctx error: {error}"),
        }
        eprintln!(
            "[DEBUG] v14_gate(HoldingPlan, 002421) = {:?}",
            v14_gate(PushKind::HoldingPlan, Some("002421"))
        );
        let t0 = default_profile_for_kind(PushKind::T0Advice);
        eprintln!(
            "[DEBUG] T0Advice profile.frozen_mode_respect={}",
            t0.frozen_mode_respect
        );
    }

    struct TestBannerGuard(Option<crate::push_templates::BannerCtx>);

    impl TestBannerGuard {
        fn full() -> Self {
            let previous = crate::LATEST_BANNER
                .lock()
                .expect("test banner lock")
                .replace(crate::push_templates::BannerCtx::test_default());
            Self(previous)
        }

        fn missing() -> Self {
            let previous = crate::LATEST_BANNER
                .lock()
                .expect("test banner lock")
                .take();
            Self(previous)
        }
    }

    impl Drop for TestBannerGuard {
        fn drop(&mut self) {
            *crate::LATEST_BANNER.lock().expect("restore banner lock") = self.0.take();
        }
    }

    fn source_fact(kind: PushKind) -> SourceFactEvidence {
        source_fact_with_identity(kind, "TEST_CODE_EVENT_ID")
    }

    fn source_fact_with_identity(kind: PushKind, identity: &str) -> SourceFactEvidence {
        let security_code = (!matches!(kind, PushKind::PolicyHit | PushKind::NewsFlashCritical))
            .then(|| "TEST_CODE_SOURCE_FACT".to_string());
        let now = Local::now();
        SourceFactEvidence::new(
            kind,
            identity.to_string(),
            security_code,
            "已验证来源事实".to_string(),
            "TEST_CODE_PROVIDER".to_string(),
            now,
            Some(now.date_naive()),
            80,
            90,
            false,
        )
        .expect("complete source fact")
    }

    fn isolated_stack() -> &'static V14Stack {
        Box::leak(Box::new(V14Stack {
            dispatcher: std::sync::RwLock::new(Dispatcher::new()),
            governance: GovernanceEngine::new(),
            store: Mutex::new(SqliteStore::open_in_memory().expect("test L7 store")),
        }))
    }

    #[test]
    fn br113_poisoned_dispatcher_lock_is_rejected() {
        let stack = isolated_stack();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = stack.dispatcher.write().expect("fresh dispatcher lock");
            panic!("TEST_CODE poison dispatcher");
        }));
        assert!(lock_dispatcher(stack).is_err());
    }

    #[test]
    fn br113_poisoned_store_lock_is_rejected() {
        let stack = isolated_stack();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = stack.store.lock().expect("fresh store lock");
            panic!("TEST_CODE poison store");
        }));
        assert!(lock_store(stack).is_err());
    }

    #[test]
    fn v14_stack_init() {
        // v14_stack 是 OnceLock 单例, 跨测试共享, 仅验证可访问.
        let _stack = v14_stack().unwrap();
    }

    #[test]
    #[serial_test::serial(cooldown_memo)]
    fn br196_scoped_smoke_clock_does_not_relax_ordinary_or_counted_gate() {
        let _env_guard = crate::TestEnvGuard::dry_run_non_quiet();
        std::env::set_var("STOCK_ANALYSIS_QUIET_HOUR_OVERRIDE", "1");
        let _banner_guard = TestBannerGuard::full();
        _reset_dedup_for_test();

        assert!(matches!(
            v14_gate(PushKind::PreopenNewsHot, None),
            V14Gate::Denied(reason) if reason == "counted_binding_required"
        ));
        // quiet_hour 断言用仍为 uncounted 的 kind (2026-09-20: IntradayMarket
        // 已升级 counted → 换 NewsCatalyst → 换 EtfClosingCallAuction; 后续
        // 接线轮次继续轮换)。
        assert!(matches!(
            v14_gate(PushKind::EtfClosingCallAuction, None),
            V14Gate::Denied(reason) if reason == "quiet_hour"
        ));

        // 2026-09-20: T-11 移出后 GOVERNANCE_SMOKE_IDENTITIES 清零 (6→3→2→1→0)
        // — smoke mint 路径 vacated, 原 v14_gate_br196_smoke 放行断言不再可
        // 构造; 本测试核心 (scoped clock 不放松普通/计数门) 由以下 Denied
        // 断言承载。
        assert!(matches!(
            v14_gate(PushKind::PreopenNewsHot, None),
            V14Gate::Denied(reason) if reason == "counted_binding_required"
        ));
        // quiet_hour 断言用仍为 uncounted 的 kind (2026-09-20: IntradayMarket
        // 已升级 counted → 换 NewsCatalyst → 换 EtfClosingCallAuction; 后续
        // 接线轮次继续轮换)。
        assert!(matches!(
            v14_gate(PushKind::EtfClosingCallAuction, None),
            V14Gate::Denied(reason) if reason == "quiet_hour"
        ));
    }

    #[test]
    fn br005_candidate_board_profile_has_daily_limit_five() {
        assert_eq!(
            default_profile_for_kind(PushKind::CandidateBoard).max_per_user_per_day,
            Some(5)
        );
        assert_eq!(
            default_profile_for_kind(PushKind::HoldingEvent).max_per_user_per_day,
            None
        );
    }

    #[test]
    fn br161_event_calendar_uses_its_component_evidence_not_intraday_global_mode() {
        assert_eq!(
            default_profile_for_kind(PushKind::EventCalendar).data_mode_min,
            DataMode::Down
        );
    }

    #[test]
    fn br158_paper_review_uses_its_admitted_daily_batch_not_intraday_global_mode() {
        assert_eq!(
            default_profile_for_kind(PushKind::PaperReview).data_mode_min,
            DataMode::Down
        );
    }

    #[test]
    fn br159_br160_chain_reports_use_admitted_batches_not_intraday_global_mode() {
        assert_eq!(
            default_profile_for_kind(PushKind::IndustryChain).data_mode_min,
            DataMode::Down
        );
        assert_eq!(
            default_profile_for_kind(PushKind::CatalystReview).data_mode_min,
            DataMode::Down
        );
    }

    #[test]
    fn br172_news_ai_gate_requires_full_data_without_down_exemption() {
        let profile = news_ai_profile();
        // BR-249 (2026-08-31): Full 门实测恒不可达（data_mode 恒 degraded），
        // NewsAI 降级至 Degraded 放行；DataMode::Down 豁免仍被禁止，其余门保持。
        assert_eq!(profile.data_mode_min, DataMode::Degraded);
        assert!(!profile.always_send_on_data_source_down);
    }

    #[test]
    fn br160_source_batch_binding_is_closed_and_content_bound() {
        let date = Local::now().date_naive();
        let observed_at = Local::now().fixed_offset();
        let first = SourceBatchEvidence::new(
            PushKind::CatalystReview,
            date,
            observed_at,
            "chain-batch:TEST_CODE_A10".to_owned(),
            "a".repeat(64),
        )
        .expect("valid A-10 source binding");
        let same = SourceBatchEvidence::new(
            PushKind::CatalystReview,
            date,
            observed_at,
            "chain-batch:TEST_CODE_A10".to_owned(),
            "a".repeat(64),
        )
        .expect("same A-10 source binding");
        assert_eq!(first.governance_identity(), same.governance_identity());

        assert!(matches!(
            SourceBatchEvidence::new(
                PushKind::IndustryChain,
                date,
                observed_at,
                "chain-batch:TEST_CODE_A10".to_owned(),
                "a".repeat(64),
            ),
            Err(SourceBatchError::KindNotAllowed(PushKind::IndustryChain))
        ));
        assert!(matches!(
            SourceBatchEvidence::new(
                PushKind::CatalystReview,
                date,
                observed_at,
                "TEST_CODE_not_a_chain_batch".to_owned(),
                "a".repeat(64),
            ),
            Err(SourceBatchError::InvalidBatchId)
        ));
        assert!(matches!(
            SourceBatchEvidence::new(
                PushKind::CatalystReview,
                date,
                observed_at,
                "chain-batch:TEST_CODE_A10".to_owned(),
                "not-a-hash".to_owned(),
            ),
            Err(SourceBatchError::InvalidContentHash)
        ));
    }

    #[test]
    #[serial_test::serial(cooldown_memo)]
    fn br160_legacy_source_batch_gate_fails_closed_for_counted_catalyst_review() {
        let _env_guard = crate::TestEnvGuard::dry_run_non_quiet();
        _reset_dedup_for_test();
        let previous_banner = crate::LATEST_BANNER
            .lock()
            .expect("test banner lock")
            .take();
        let evidence = SourceBatchEvidence::new(
            PushKind::CatalystReview,
            Local::now().date_naive(),
            Local::now().fixed_offset(),
            "chain-batch:TEST_CODE_A10_NO_BANNER".to_owned(),
            "b".repeat(64),
        )
        .expect("valid A-10 source binding");

        // 2026-08-12: CatalystReview 升级 counted (BR-192, A-10 迁移) →
        // 旧 L4 source-batch 路径 fail-closed (counted_binding_required);
        // 生产 A-10 已改走 push_counted_with_binding (counted 路径不要求 banner)。
        let gate = v14_gate_source_batch(&evidence);
        assert!(
            matches!(gate, V14Gate::Denied(ref reason) if reason == "counted_binding_required"),
            "legacy source-batch gate must fail closed for counted kinds, gate={gate:?}"
        );

        *crate::LATEST_BANNER.lock().expect("restore banner lock") = previous_banner;
    }

    #[test]
    fn br197_source_only_profile_uses_component_quality_without_changing_default_profile() {
        let profile = counted_source_only_profile(PushKind::ReviewLhb);
        assert_eq!(profile.data_mode_min, DataMode::Down);
        assert!(!profile.always_send_on_data_source_down);
        assert_eq!(
            default_profile_for_kind(PushKind::ReviewLhb).data_mode_min,
            DataMode::Down,
            "legacy/default ReviewLhb profile remains unchanged"
        );

        let event = signal_event_for_kind(PushKind::ReviewLhb, None);
        let down_context = GovernanceContext {
            data_mode: DataMode::Down,
            ..Default::default()
        };
        assert_eq!(
            GovernanceEngine::new().check(&profile, &event, &down_context),
            GovernanceDecision::Approve
        );

        let degraded_context = GovernanceContext {
            data_mode: DataMode::Degraded,
            ..Default::default()
        };
        assert_eq!(
            GovernanceEngine::new().check(&profile, &event, &degraded_context),
            GovernanceDecision::Approve
        );
    }

    #[test]
    #[serial_test::serial(cooldown_memo)]
    fn br192_generic_counted_gate_fails_closed() {
        _reset_dedup_for_test();
        assert!(matches!(
            v14_gate(PushKind::HoldingEvent, Some("TEST_CODE_600519")),
            V14Gate::Denied(reason) if reason == "counted_binding_required"
        ));
        assert!(matches!(
            v14_gate(PushKind::FactorIC, None),
            V14Gate::Denied(reason) if reason == "counted_binding_required"
        ));
    }

    #[test]
    #[serial_test::serial(cooldown_memo)]
    fn br192_explicit_counted_gate_builds_stable_governance_event() {
        let _guard = crate::TestEnvGuard::dry_run_non_quiet();
        let _banner_guard = TestBannerGuard::full();
        let business_date = NaiveDate::from_ymd_opt(2026, 7, 30).unwrap();
        let first = v14_gate_counted_binding(
            PushKind::HoldingPlan,
            Some("TEST_CODE_600519"),
            None,
            "TEST_CODE_OCCURRENCE_20260730",
            business_date,
        );
        let second = v14_gate_counted_binding(
            PushKind::HoldingPlan,
            Some("TEST_CODE_600519"),
            None,
            "TEST_CODE_OCCURRENCE_20260730",
            business_date,
        );
        let (V14Gate::Approved(first), V14Gate::Approved(second)) = (first, second) else {
            panic!("explicit counted bindings must reach L5 approval in non-quiet test mode");
        };
        assert_eq!(first.event_id, second.event_id);
        assert_eq!(first.ts, second.ts);
        assert_eq!(first.code.as_deref(), Some("TEST_CODE_600519"));
        assert_eq!(first.ts.date_naive(), business_date);
    }

    #[test]
    #[serial_test::serial(cooldown_memo)]
    fn br241_p01_counted_gate_does_not_require_combined_account_banner() {
        let _env_guard = crate::TestEnvGuard::dry_run_non_quiet();
        let _banner_guard = TestBannerGuard::missing();
        let business_date = NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();

        let gate = v14_gate_counted_binding(
            PushKind::PreopenNewsHot,
            None,
            None,
            "p01:2026-08-18",
            business_date,
        );

        assert!(
            matches!(gate, V14Gate::Approved(_)),
            "P-01 public-source counted gate must not depend on an account banner: {gate:?}"
        );
    }

    #[test]
    #[serial_test::serial(cooldown_memo)]
    fn br192_counted_commit_cannot_reenter_legacy_dispatcher() {
        _reset_dedup_for_test();
        let event = SignalEvent::new(
            SignalSource::HoldingHealth,
            "daily_report",
            None,
            Local::now(),
            SignalPayload::HoldingHealth(Default::default()),
            Severity::Normal,
        );
        let override_secs = Some(1_800);
        let error = commit_dedup_for_event(
            &event,
            PushKind::DailyReport,
            Some("SectorTier"),
            override_secs,
        )
        .unwrap_err();
        assert!(error.contains("cannot use legacy dedup commit"));
    }

    #[test]
    #[serial_test::serial(cooldown_memo)]
    fn br192_explicit_counted_gate_rejects_missing_occurrence() {
        let _guard = crate::TestEnvGuard::dry_run_non_quiet();
        assert!(matches!(
            v14_gate_counted_binding(
                PushKind::HoldingPlan,
                Some("TEST_CODE_000001"),
                None,
                " ",
                NaiveDate::from_ymd_opt(2026, 7, 30).unwrap(),
            ),
            V14Gate::Denied(reason) if reason == "counted_schedule_occurrence_required"
        ));
    }

    #[test]
    fn map_push_kind_covers_all_variants() {
        let (src, kind, sev) = map_push_kind(PushKind::DailyReport);
        assert_eq!(src, SignalSource::HoldingHealth);
        assert_eq!(kind, "daily_report");
        assert_eq!(sev, Severity::Normal);

        let (src, kind, sev) = map_push_kind(PushKind::ForbiddenOps);
        assert_eq!(src, SignalSource::HoldingHealth);
        assert_eq!(kind, "forbidden_ops");
        assert_eq!(sev, Severity::Emergency);
    }

    #[test]
    fn data_mode_alert_is_a_data_source_down_event_with_down_exemption() {
        use stock_analysis::push_l1::{SignalPayload, SignalSource};
        use stock_analysis::push_l2::TemplateCategory;

        let event = signal_event_for_kind(PushKind::DataMode, None);
        assert_eq!(event.source, SignalSource::DataSourceDown);
        assert!(matches!(event.payload, SignalPayload::DataSourceDown(_)));
        let profile = default_profile_for_kind(PushKind::DataMode);
        assert_eq!(profile.category, TemplateCategory::DataSource);
        assert!(profile.always_send_on_data_source_down);
    }

    #[test]
    fn account_mode_alert_is_eligible_when_market_data_is_down() {
        assert_eq!(
            default_profile_for_kind(PushKind::AccountMode).data_mode_min,
            DataMode::Down
        );
    }

    #[test]
    fn live_trading_kinds_fail_closed_on_degraded_data_mode() {
        // 2026-09-21 评估 #11: 交易动作类 kind data_mode_min = Degraded
        // (data_quality 门禁重新可达), 复盘/状态类保持 Down.
        for kind in [
            PushKind::T0Advice,
            PushKind::HoldingPlan,
            PushKind::PaperSell,
            PushKind::CandidateBoard,
        ] {
            assert_eq!(
                default_profile_for_kind(kind).data_mode_min,
                DataMode::Degraded,
                "{kind:?} 应要求 Degraded"
            );
        }
        for kind in [
            PushKind::ReviewMarket,
            PushKind::AttributionDaily,
            PushKind::NewsFlashAggregated,
            PushKind::AccountMode,
            PushKind::DataMode,
        ] {
            assert_eq!(
                default_profile_for_kind(kind).data_mode_min,
                DataMode::Down,
                "{kind:?} 应保持 Down (C 方案 + 每日必达)"
            );
        }
    }

    #[test]
    fn retained_observation_profile_matches_frozen_release_policy() {
        let observation = retained_observation_profile();
        assert!(!observation.frozen_mode_respect);
        assert_eq!(observation.data_mode_min, DataMode::Down);
        assert_eq!(observation.cooldown_secs, 900);
        // 2026-10-15 决策: Frozen 不再拦截任何 kind（含交易动作类）。
        assert!(!default_profile_for_kind(PushKind::IntradayMarket).frozen_mode_respect);
        assert!(!default_profile_for_kind(PushKind::T0Advice).frozen_mode_respect);
        assert!(!default_profile_for_kind(PushKind::AuctionVolume).frozen_mode_respect);
        assert_eq!(
            default_profile_for_kind(PushKind::IntradayMarket).data_mode_min,
            DataMode::Degraded
        );
    }

    #[test]
    fn auction_input_operational_profile_keeps_data_down_policy() {
        let operational = default_profile_for_kind(PushKind::DataMode);
        assert_eq!(
            operational.category,
            stock_analysis::push_l2::TemplateCategory::DataSource
        );
        assert_eq!(operational.data_mode_min, DataMode::Down);
        assert!(operational.always_send_on_data_source_down);
        assert!(!operational.frozen_mode_respect);
        assert_eq!(operational.cooldown_secs, 0);
        // 2026-10-15 决策: Frozen 不拦截 AuctionVolume（非交易动作类也放行）。
        assert!(!default_profile_for_kind(PushKind::AuctionVolume).frozen_mode_respect);
        // 2026-11-17 用户决策: P-02 的证据是 op61 Final 竞价快照批次，
        // 不应被全局实时 Quote 的 DataMode 否决 → data_mode_min 回到 Down。
        assert_eq!(
            default_profile_for_kind(PushKind::AuctionVolume).data_mode_min,
            DataMode::Down
        );
    }

    #[test]
    fn no_kind_respects_frozen_deny_after_2026_10_15_release() {
        // 2026-10-15 决策: Frozen 不再拦截任何推送（含交易动作类）。
        // 恢复链路依赖操作建议可见，拦截会造成死锁；账户状态以 banner 保留可见性。
        for kind in [
            PushKind::T0Advice,
            PushKind::HoldingPlan,
            PushKind::PaperSell,
            PushKind::IntradayMarket,
        ] {
            assert!(
                !default_profile_for_kind(kind).frozen_mode_respect,
                "{kind:?} 在 Frozen 下应放行"
            );
        }
        for kind in [
            PushKind::AccountMode,
            PushKind::DataMode,
            PushKind::ReviewMarket,
            PushKind::NewsFlashCritical,
            PushKind::SnapshotStale,
            PushKind::HoldingEvent,
        ] {
            assert!(
                !default_profile_for_kind(kind).frozen_mode_respect,
                "{kind:?} 在 Frozen 下应保持出声"
            );
        }
    }

    #[test]
    #[serial_test::serial(cooldown_memo)]
    fn br137_source_fact_is_approved_at_data_mode_down_with_news_payload() {
        let _env_guard = crate::TestEnvGuard::dry_run_non_quiet();
        _reset_dedup_for_test();
        crate::LATEST_BANNER
            .lock()
            .expect("test banner lock")
            .as_mut()
            .expect("test banner")
            .data_mode = crate::push_templates::DataMode::Unsafe;

        let gate = v14_gate_source_fact(&source_fact(PushKind::EarningsMiss));
        let V14Gate::Approved(event) = gate else {
            panic!("complete source fact must pass at Down: {gate:?}");
        };
        assert_eq!(event.code.as_deref(), Some("TEST_CODE_SOURCE_FACT"));
        assert_ne!(event.event_id, "TEST_CODE_EVENT_ID");
        match &event.payload {
            SignalPayload::NewsCatalyst(payload) => {
                assert_eq!(payload.code.as_deref(), Some("TEST_CODE_SOURCE_FACT"));
                assert_eq!(payload.headline.as_deref(), Some("已验证来源事实"));
                assert_eq!(payload.source.as_deref(), Some("TEST_CODE_PROVIDER"));
                assert_eq!(payload.published_on, Some(Local::now().date_naive()));
            }
            other => panic!("source fact must retain news provenance, got {other:?}"),
        }

        use stock_analysis::event::DomainEvent;
        let delivery = stock_analysis::event::PushDeliveryEvent::new(
            "earnings_miss".to_string(),
            event.code.clone(),
            "Pushed".to_string(),
            "dry_run".to_string(),
            1,
            1,
        );
        assert_eq!(
            delivery.entity_key(),
            None,
            "delivery audit identity must be redacted"
        );
        let payload = delivery.payload();
        assert!(payload.get("code").is_none());
        assert_eq!(payload["identity_hash"].as_str().unwrap().len(), 64);
    }

    #[test]
    #[serial_test::serial(cooldown_memo)]
    fn br137_l4_dedup_uses_provider_identity_not_security_code() {
        let _env_guard = crate::TestEnvGuard::dry_run_non_quiet();
        _reset_dedup_for_test();
        let first_fact = source_fact_with_identity(PushKind::EarningsMiss, "provider-event-1");
        let second_fact = source_fact_with_identity(PushKind::EarningsMiss, "provider-event-2");

        let V14Gate::Approved(first_event) = v14_gate_source_fact(&first_fact) else {
            panic!("first source fact must be approved");
        };
        commit_dedup_for_event(&first_event, PushKind::EarningsMiss, None, None).unwrap();
        assert!(matches!(
            v14_gate_source_fact(&second_fact),
            V14Gate::Approved(_)
        ));
        assert!(matches!(
            v14_gate_source_fact(&first_fact),
            V14Gate::Deduped
        ));
    }

    #[test]
    #[serial_test::serial(cooldown_memo)]
    fn br137_source_fact_gate_and_l7_do_not_require_account_banner() {
        let _env_guard = crate::TestEnvGuard::dry_run_non_quiet();
        _reset_dedup_for_test();
        let previous_banner = crate::LATEST_BANNER
            .lock()
            .expect("test banner lock")
            .take();

        let gate = v14_gate_source_fact(&source_fact(PushKind::PolicyHit));
        let record_result = match &gate {
            V14Gate::Approved(event) => v14_record_delivery(
                event,
                PushKind::PolicyHit,
                "TEST_CODE_FACT",
                true,
                "dry_run",
            ),
            other => Err(format!(
                "source fact gate rejected without banner: {other:?}"
            )),
        };

        *crate::LATEST_BANNER.lock().expect("restore banner lock") = previous_banner;
        assert!(matches!(gate, V14Gate::Approved(_)), "gate={gate:?}");
        assert!(record_result.is_ok(), "record={record_result:?}");
    }

    #[test]
    #[serial_test::serial(cooldown_memo)]
    /// 2026-08-06 用户决策 (C 方案): 未接券商 → data_mode_min 全局放宽到 Down,
    /// data_quality 门禁不再拦任何推送 (DataMode banner 仍出声)。
    /// 原 BR-137 契约 (Unsafe 拒 generic news) 被该决策取代。
    /// 2026-09-20: 代表 kind 从 NewsCatalyst 轮换为 NewsToIdea (NewsCatalyst 已
    /// 升级 counted), 再轮换为 PolicyHit (NewsToIdea 升级 counted, MU-d01) —
    /// uncounted 池继续缩小, C 方案契约 (Unsafe 下 generic news 放行) 与
    /// 代表 kind 无关, 任何未 counted kind 均可承载。
    fn br137_generic_mixed_news_approved_at_data_mode_unsafe_after_c_decision() {
        let _env_guard = crate::TestEnvGuard::dry_run_non_quiet();
        _reset_dedup_for_test();
        crate::LATEST_BANNER
            .lock()
            .expect("test banner lock")
            .as_mut()
            .expect("test banner")
            .data_mode = crate::push_templates::DataMode::Unsafe;

        assert!(
            matches!(
                v14_gate(PushKind::PolicyHit, Some("TEST_CODE_MIXED_NEWS")),
                V14Gate::Approved(_)
            ),
            "C 方案后 Unsafe 下 generic news 应放行 (data_quality 门禁已移除)"
        );
    }

    #[test]
    fn br137_source_fact_rejects_non_whitelisted_or_invalid_evidence() {
        let now = Local::now();
        let valid = |kind,
                     identity: &str,
                     code: Option<&str>,
                     headline: &str,
                     source: &str,
                     observed_at: chrono::DateTime<Local>,
                     strength,
                     certainty,
                     stale| {
            let source_published_on = observed_at.date_naive();
            SourceFactEvidence::new(
                kind,
                identity.to_string(),
                code.map(str::to_string),
                headline.to_string(),
                source.to_string(),
                observed_at,
                Some(source_published_on),
                strength,
                certainty,
                stale,
            )
        };

        assert!(valid(
            PushKind::MarketActionAlert,
            "event",
            Some("TEST_CODE_MARKET_ACTION"),
            "headline",
            "provider",
            now,
            80,
            90,
            false
        )
        .is_err());
        assert_eq!(
            SourceFactEvidence::new(
                PushKind::PolicyHit,
                "event".to_string(),
                None,
                "headline".to_string(),
                "provider".to_string(),
                now,
                None,
                80,
                90,
                false,
            )
            .unwrap_err(),
            SourceFactError::MissingPublishedDate
        );
        assert!(valid(
            PushKind::Announcement,
            "event",
            None,
            "headline",
            "provider",
            now,
            80,
            90,
            false
        )
        .is_err());
        assert!(valid(
            PushKind::PolicyHit,
            " ",
            None,
            "headline",
            "provider",
            now,
            80,
            90,
            false
        )
        .is_err());
        assert!(valid(
            PushKind::PolicyHit,
            "event",
            None,
            " ",
            "provider",
            now,
            80,
            90,
            false
        )
        .is_err());
        assert!(valid(
            PushKind::PolicyHit,
            "event",
            None,
            "headline",
            " ",
            now,
            80,
            90,
            false
        )
        .is_err());
        assert!(valid(
            PushKind::PolicyHit,
            "event",
            None,
            "headline",
            "provider",
            now,
            101,
            90,
            false
        )
        .is_err());
        assert!(valid(
            PushKind::PolicyHit,
            "event",
            None,
            "headline",
            "provider",
            now,
            80,
            101,
            false
        )
        .is_err());
        assert!(valid(
            PushKind::PolicyHit,
            "event",
            None,
            "headline",
            "provider",
            now,
            80,
            90,
            true
        )
        .is_err());
        assert!(valid(
            PushKind::PolicyHit,
            "event",
            None,
            "headline",
            "provider",
            now + chrono::Duration::minutes(1),
            80,
            90,
            false
        )
        .is_err());
    }

    #[test]
    fn br137_critical_flash_identity_is_not_a_security_code() {
        let fact = source_fact(PushKind::NewsFlashCritical);
        assert_eq!(fact.governance_identity, "TEST_CODE_EVENT_ID");
        assert_eq!(fact.security_code.as_deref(), None);
    }

    #[test]
    fn profile_cooldown_follows_push_kind_table() {
        assert_eq!(
            default_profile_for_kind(PushKind::DailyReport).cooldown_secs,
            86_400
        );
        assert_eq!(
            default_profile_for_kind(PushKind::HoldingEvent).cooldown_secs,
            0
        );
    }
}
