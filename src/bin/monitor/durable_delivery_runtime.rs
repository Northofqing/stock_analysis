//! BR-192 production adapter for counted delivery; BR-199 closes the R-08
//! public SourceOnly binding and envelope revalidation path.
//!
//! The library coordinator owns reservations, budget, cooldown, attempts,
//! fencing and immutable payloads.  This monitor adapter owns only runtime
//! composition: one typed authoritative sink, one exact-byte append port and
//! the producer-readiness barrier.

use chrono::{DateTime, NaiveDate, Utc};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use stock_analysis::durable_delivery::{
    AuthoritativeDeliveryRequest, AuthoritativeSink, AuthoritativeSinkPort,
    AuthoritativeSinkResult, CoordinatorConfig, DecisionState, DeliveryEnvelope, DeliverySubKind,
    DurableDeliveryCoordinator, ImmutableAppendPort, ManualDisposition, ManualResolutionCommand,
    P01OriginProducer,
    PushKind as DurablePushKind, ReviewTerminalReplayCompletionState, ReviewTerminalReplayInput,
    ScheduleHydration, ScheduleHydrationState, TaskBinding,
};
use stock_analysis::event::DurableDeliveryImmutableAppend;
use stock_analysis::market_domain::{AssetClass, Exchange, InstrumentId};

use crate::notify::{DailyReportSubKind, PushKind, PushOutcome};

#[path = "durable_delivery_runtime/holding_plan.rs"]
mod holding_plan;
pub(crate) use holding_plan::{
    deliver_holding_plan_candidate, prepare_holding_plan_tick, reconcile_holding_plan_candidate,
    HoldingPlanDispatchResult, HoldingPlanLocalProgress,
};

#[path = "durable_delivery_runtime/health.rs"]
mod health;
pub(crate) use health::{read_cached_delivery_status, CachedDeliveryObservation};

#[path = "durable_delivery_runtime/g5b_v2.rs"]
mod g5b_v2;
pub(crate) use g5b_v2::{
    archive_g5b_v2, claim_g5b_analysis_v2, deliver_g5b_model_dispatch_v2, freeze_g5b_analysis_v2,
    inspect_g5b_cohort_v2, inspect_g5b_dispatch_v2,
};

#[path = "durable_delivery_runtime/g5b_empty_v2.rs"]
mod g5b_empty_v2;
pub(crate) use g5b_empty_v2::{
    initialize_g5b_empty_before_input_writers, inspect_g5b_empty_tick_v2, G5bEmptyTickObservation,
};

#[path = "durable_delivery_runtime/p05_unit.rs"]
mod p05_unit;
pub(crate) use p05_unit::{
    deliver_p05_unit_child, finalize_p05_unit, initialize_p05_family_before_window,
    inspect_p05_child, inspect_unfinished_p05_units, observe_p05_batch,
    reconcile_p05_unit_observation, restore_p05_unit,
};

#[path = "durable_delivery_runtime/g5b_physical_v2.rs"]
mod g5b_physical_v2;
pub(crate) use g5b_physical_v2::{
    finalize_g5b_physical_tick_v2, inspect_g5b_physical_tick_v2, list_g5b_physical_cohort_dates_v2,
    G5bPhysicalTickObservation,
};

tokio::task_local! {
    static P01_COMPENSATION_BUSINESS_DATE: NaiveDate;
}

/// Unforgeable, date-bound authority for the one controlled compensation
/// command. Construction requires both the opaque parsed-CLI proof and the
/// normal production monitor lease.
#[derive(Debug)]
pub(super) struct P01CompensationCapability {
    business_date: NaiveDate,
    _private: (),
}

pub(super) fn authorize_p01_compensation_scope(
    lease: &super::MonitorInstanceLease,
    cli: &stock_analysis::selection::VerifiedParsedSelectionCli,
) -> Result<P01CompensationCapability, &'static str> {
    if !lease.production {
        return Err("p01_compensation_requires_production_lease");
    }
    let request = cli
        .p01_compensation_request()
        .ok_or("p01_compensation_requires_typed_cli_request")?;
    Ok(P01CompensationCapability {
        business_date: request.business_date(),
        _private: (),
    })
}

impl P01CompensationCapability {
    pub(super) fn business_date(&self) -> NaiveDate {
        self.business_date
    }
}

pub(super) async fn with_p01_compensation_scope<T>(
    capability: &P01CompensationCapability,
    future: impl std::future::Future<Output = T>,
) -> T {
    P01_COMPENSATION_BUSINESS_DATE
        .scope(capability.business_date, future)
        .await
}

fn active_p01_compensation_business_date() -> Option<NaiveDate> {
    P01_COMPENSATION_BUSINESS_DATE
        .try_with(|business_date| *business_date)
        .ok()
}

pub const BR194_REPLAY_AUTHORITY_MANIFEST_V1: &str = concat!(
    "database=data/durable_delivery.sqlite3\n",
    "durable_audit_dir=data/durable_delivery_audit/\n",
    "push_log_dir=data/push_log/\n",
    "delivery_audit_dir=data/event_audit/\n",
    "attempt_table=review_terminal_replay_attempts\n",
    "completion_table=review_terminal_replay_completions\n",
    "start_audit_kind=ReviewTerminalReplayStarted\n",
    "completion_audit_kind=ReviewTerminalReplayCompleted\n",
    "attempt_identity_domain=BR-194-terminal-replay-attempt-v1\n",
    "audit_identity_domain=delivery-critical-audit-v1\n",
    "audit_attempt_binding=NONE\n",
);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalReplayClassification {
    ExistingTerminalHydrated,
    Failed(&'static str),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalReplayEvidence {
    pub attempt_identity: String,
    pub decision_identity: String,
    pub replay_ordinal: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RuntimeNamespace {
    Production,
    Test { test_code: String },
}

impl RuntimeNamespace {
    pub(super) fn platform_features_enabled(&self) -> bool {
        matches!(self, Self::Test { .. })
    }

    pub(super) fn label(&self) -> String {
        match self {
            Self::Production => "production".to_owned(),
            Self::Test { test_code } => format!("test:{test_code}"),
        }
    }
}

struct RuntimeState {
    namespace: RuntimeNamespace,
    coordinator: Arc<DurableDeliveryCoordinator>,
    append: Arc<DurableDeliveryImmutableAppend>,
    sink: AuthoritativeSink,
    counted_delivery_critical_section: Mutex<()>,
    producer_ready: AtomicBool,
    schedule_hydrations: Mutex<Vec<ScheduleHydration>>,
    queued_schedule_hydration_ids: Mutex<std::collections::BTreeSet<String>>,
}

struct RuntimeCacheEntry<T> {
    namespace: RuntimeNamespace,
    state: Result<Arc<T>, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupReconcileEvidence {
    pub progress_count: usize,
    pub resumed_sink_calls: usize,
    pub non_progressable_foreign_attempts: Vec<String>,
    pub non_progressable_manual_reviews: Vec<String>,
    pub schedule_hydrations: Vec<ScheduleHydration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableDispatchEvidence {
    pub decision_identity: String,
    pub state: DecisionState,
    pub schedule_hydration: Option<ScheduleHydration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusinessDateOnceDispatchEvidence {
    pub decision_identity: String,
    pub state: DecisionState,
    pub sink_calls: usize,
    pub current_attempt_identity: Option<String>,
    pub authoritative_receipt_sha256: Option<String>,
    pub source_binding_mode: Option<String>,
    pub schedule_hydration: Option<ScheduleHydration>,
}

/// BR-192 typed cooldown scope supplied by a counted producer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CountedDeliveryScope {
    Global,
    Ticket { instrument: InstrumentId },
}

/// BR-192 source ownership. Provider metadata cannot be attached to an
/// internally derived decision because the metadata lives only on this enum
/// variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CountedDeliveryOrigin {
    // Designed seam for later internally persisted evidence sources. It is
    // fully tested, but no production producer has migrated into it yet.
    #[cfg_attr(not(test), allow(dead_code))]
    InternalDurable,
    Provider {
        observed_at: Option<DateTime<Utc>>,
        as_of: Option<NaiveDate>,
        ordered_batch_ids: Vec<String>,
    },
}

/// Caller-supplied immutable evidence required for every counted delivery.
///
/// The fields are private so the evidence fingerprint can never drift away
/// from the exact canonical source bytes after construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CountedDeliveryBinding {
    business_date: NaiveDate,
    schedule_occurrence_identity: String,
    source_binding_canonical: Vec<u8>,
    source_evidence_fingerprint: String,
    scope: CountedDeliveryScope,
    delivery_subject_hash: String,
    origin: CountedDeliveryOrigin,
    task_binding: Option<TaskBinding>,
    retry_authorized: bool,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct P01CanonicalSourceBinding {
    schema_version: String,
    business_date: String,
    evidence_date: String,
    template_id: String,
    schedule_occurrence_identity: String,
    render_mode: String,
    captured_observed_at: String,
    limit_pools: P01LimitPoolsBinding,
    chain_daily: P01ChainDailyBinding,
    ordered_head_codes: Vec<String>,
    security_identity: P01SecurityIdentityBinding,
    instrument_news: Vec<P01InstrumentNewsBinding>,
    excluded_limit_pool_records: Vec<P01ExcludedLimitPoolRecord>,
    rendered_content_sha256: String,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct P01LimitPoolsBinding {
    request_kind: String,
    request_trading_date: String,
    request_limit: u32,
    request_hash: String,
    provider: String,
    source: String,
    source_at: String,
    observed_at: String,
    batch_id: String,
    ordered_record_hashes: Vec<String>,
    record_count: usize,
    verified_empty: bool,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct P01ChainDailyBinding {
    source_at: String,
    limit_pool_batch_id: String,
    ordered_limit_pool_record_hashes: Vec<String>,
    ordered_row_hashes: Vec<String>,
    record_count: usize,
    persistence_receipt: String,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct P01SecurityIdentityBinding {
    requested_codes: Vec<String>,
    resolved_codes: Vec<String>,
    provider: String,
    source: String,
    source_at: Option<String>,
    observed_at: String,
    batch_id: String,
    ordered_record_hashes: Vec<String>,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct P01InstrumentNewsBinding {
    code: String,
    range_start: String,
    range_end: String,
    provider: String,
    source: String,
    source_at: Option<String>,
    observed_at: String,
    batch_id: String,
    ordered_record_hashes: Vec<String>,
    record_count: usize,
    verified_empty: bool,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct P01ExcludedLimitPoolRecord {
    record_hash: String,
    reason_code: String,
}

fn p01_verified_evidence_date(business_date: NaiveDate) -> Result<String, &'static str> {
    const CALENDAR_UNAVAILABLE: &str = "counted_p01_calendar_authority_unavailable";
    match stock_analysis::calendar::verified_a_share_trading_day(business_date) {
        Ok(true) => {}
        Ok(false) | Err(_) => return Err(CALENDAR_UNAVAILABLE),
    }
    stock_analysis::calendar::verified_prev_a_share_trading_day(business_date)
        .map(|date| date.format("%Y-%m-%d").to_string())
        .map_err(|_| CALENDAR_UNAVAILABLE)
}

impl CountedDeliveryBinding {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        business_date: NaiveDate,
        schedule_occurrence_identity: impl Into<String>,
        source_binding_canonical: Vec<u8>,
        scope: CountedDeliveryScope,
        delivery_subject_hash: impl Into<String>,
        origin: CountedDeliveryOrigin,
        task_binding: Option<TaskBinding>,
        retry_authorized: bool,
    ) -> Result<Self, String> {
        let schedule_occurrence_identity = schedule_occurrence_identity.into();
        let delivery_subject_hash = delivery_subject_hash.into();
        if schedule_occurrence_identity.trim().is_empty() {
            return Err("schedule_occurrence_identity must be non-empty".to_owned());
        }
        if source_binding_canonical.is_empty() {
            return Err("source_binding_canonical must be non-empty".to_owned());
        }
        if !is_sha256_hex(&delivery_subject_hash) {
            return Err("delivery_subject_hash must be lowercase SHA-256 hex".to_owned());
        }
        match &scope {
            CountedDeliveryScope::Global => {}
            CountedDeliveryScope::Ticket { .. } => {}
        }
        if let CountedDeliveryOrigin::Provider {
            ordered_batch_ids, ..
        } = &origin
        {
            if ordered_batch_ids
                .iter()
                .any(|batch_id| batch_id.trim().is_empty())
            {
                return Err("provider batch identities must not be empty".to_owned());
            }
        }
        let source_evidence_fingerprint = sha256_hex(&source_binding_canonical);
        Ok(Self {
            business_date,
            schedule_occurrence_identity,
            source_binding_canonical,
            source_evidence_fingerprint,
            scope,
            delivery_subject_hash,
            origin,
            task_binding,
            retry_authorized,
        })
    }

    pub fn business_date(&self) -> NaiveDate {
        self.business_date
    }

    pub fn schedule_occurrence_identity(&self) -> &str {
        &self.schedule_occurrence_identity
    }

    pub fn source_binding_canonical(&self) -> &[u8] {
        &self.source_binding_canonical
    }

    pub fn source_evidence_fingerprint(&self) -> &str {
        &self.source_evidence_fingerprint
    }

    pub fn scope(&self) -> &CountedDeliveryScope {
        &self.scope
    }

    pub fn governance_code(&self) -> Option<&str> {
        match &self.scope {
            CountedDeliveryScope::Global => None,
            CountedDeliveryScope::Ticket { instrument } => Some(instrument.code()),
        }
    }

    pub fn delivery_subject_hash(&self) -> &str {
        &self.delivery_subject_hash
    }

    pub fn origin(&self) -> &CountedDeliveryOrigin {
        &self.origin
    }

    pub fn task_binding(&self) -> Option<&TaskBinding> {
        self.task_binding.as_ref()
    }

    pub fn retry_authorized(&self) -> bool {
        self.retry_authorized
    }

    /// Fail-closed BR-241 validation of the exact composite P-01 source binding.
    pub fn validate_p01_text(&self, text: &str) -> Result<(), &'static str> {
        const INVALID: &str = "counted_p01_binding_invalid";
        let canonical: P01CanonicalSourceBinding =
            serde_json::from_slice(&self.source_binding_canonical).map_err(|_| INVALID)?;
        if serde_json::to_vec(&canonical).map_err(|_| INVALID)? != self.source_binding_canonical
            || sha256_hex(&self.source_binding_canonical) != self.source_evidence_fingerprint
            || !matches!(self.scope, CountedDeliveryScope::Global)
            || !matches!(self.origin, CountedDeliveryOrigin::InternalDurable)
            || self.task_binding.is_some()
            || self.retry_authorized
        {
            return Err(INVALID);
        }

        let business_date = self.business_date.format("%Y-%m-%d").to_string();
        let evidence_date = p01_verified_evidence_date(self.business_date)?;
        let occurrence_identity = format!("p01:{business_date}");
        let captured_observed_at =
            DateTime::parse_from_rfc3339(&canonical.captured_observed_at).map_err(|_| INVALID)?;
        if canonical.schema_version != "P01_SOURCE_BINDING_V1"
            || canonical.business_date != business_date
            || canonical.evidence_date != evidence_date
            || canonical.template_id != DurablePushKind::PreopenNewsHot.stable_template_id()
            || canonical.schedule_occurrence_identity != occurrence_identity
            || self.schedule_occurrence_identity != occurrence_identity
            || !matches!(canonical.render_mode.as_str(), "Scheduled" | "Compensation")
            || captured_observed_at.date_naive() != self.business_date
            || !is_sha256_hex(&canonical.rendered_content_sha256)
            || sha256_hex(text.as_bytes()) != canonical.rendered_content_sha256
            || p01_domain_sha256(b"P01_DELIVERY_SUBJECT_V1\0", &self.source_binding_canonical)
                != self.delivery_subject_hash
        {
            return Err(INVALID);
        }

        if !p01_limit_pools_are_exact(&canonical.limit_pools, &evidence_date)
            || !p01_chain_is_exact(
                &canonical.chain_daily,
                &canonical.limit_pools,
                &evidence_date,
            )
            || !p01_heads_are_exact(
                &canonical.ordered_head_codes,
                &canonical.security_identity,
                &canonical.instrument_news,
                &evidence_date,
                &business_date,
            )
            || !p01_exclusions_are_exact(
                &canonical.excluded_limit_pool_records,
                &canonical.limit_pools.ordered_record_hashes,
            )
        {
            return Err(INVALID);
        }
        Ok(())
    }

    pub fn validate_r04_source_only(&self) -> Result<(), &'static str> {
        let expected_task_identity = crate::review_batch::review_task_identity(
            self.business_date,
            crate::review_batch::ReviewTask::R04,
        );
        if self.schedule_occurrence_identity != expected_task_identity
            || !is_sha256_hex(&self.delivery_subject_hash)
            || sha256_hex(&self.source_binding_canonical) != self.source_evidence_fingerprint
        {
            return Err("counted_source_only_binding_invalid");
        }
        let typed_transition_basis_canonical =
            super::push_templates::validate_review_lhb_source_binding_canonical_bytes(
                &self.source_binding_canonical,
            )?;
        let task_binding = self
            .task_binding
            .as_ref()
            .ok_or("counted_source_only_binding_invalid")?;
        if task_binding.task_identity != expected_task_identity
            || sha256_hex(&task_binding.transition_basis_canonical)
                != task_binding.transition_basis_sha256
        {
            return Err("counted_source_only_binding_invalid");
        }
        let canonical: serde_json::Value = serde_json::from_slice(&self.source_binding_canonical)
            .map_err(|_| "counted_source_only_binding_invalid")?;
        let object = canonical
            .as_object()
            .ok_or("counted_source_only_binding_invalid")?;
        let business_date = self.business_date.format("%Y-%m-%d").to_string();
        if !r04_object_has_exact_keys(
            object,
            &[
                "schema_version",
                "business_date",
                "template_id",
                "review_task_identity",
                "delivery_subject_identity",
                "evidence",
                "ordered_projection",
                "rendered_content_sha256",
                "task_transition_basis",
            ],
        ) || object
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            != Some(1)
            || object
                .get("business_date")
                .and_then(serde_json::Value::as_str)
                != Some(business_date.as_str())
            || object
                .get("template_id")
                .and_then(serde_json::Value::as_str)
                != Some("review_lhb_v1")
            || object
                .get("review_task_identity")
                .and_then(serde_json::Value::as_str)
                != Some(expected_task_identity.as_str())
            || object
                .get("delivery_subject_identity")
                .and_then(serde_json::Value::as_str)
                != Some(self.delivery_subject_hash.as_str())
            || !object
                .get("rendered_content_sha256")
                .and_then(serde_json::Value::as_str)
                .is_some_and(is_sha256_hex)
        {
            return Err("counted_source_only_binding_invalid");
        }
        let transition_basis = object
            .get("task_transition_basis")
            .ok_or("counted_source_only_binding_invalid")?;
        let transition_object = transition_basis
            .as_object()
            .ok_or("counted_source_only_binding_invalid")?;
        if !r04_object_has_exact_keys(
            transition_object,
            &[
                "task_identity",
                "business_date",
                "task",
                "source",
                "source_time",
                "rule_ids",
                "snapshot_size",
                "batch_ids",
            ],
        ) || typed_transition_basis_canonical != task_binding.transition_basis_canonical
            || transition_basis
                .get("task_identity")
                .and_then(serde_json::Value::as_str)
                != Some(expected_task_identity.as_str())
            || transition_basis
                .get("business_date")
                .and_then(serde_json::Value::as_str)
                != Some(business_date.as_str())
            || transition_basis
                .get("task")
                .and_then(serde_json::Value::as_str)
                != Some("R-04")
        {
            return Err("counted_source_only_binding_invalid");
        }
        let evidence = object
            .get("evidence")
            .and_then(serde_json::Value::as_object)
            .ok_or("counted_source_only_binding_invalid")?;
        if !r04_object_has_exact_keys(
            evidence,
            &["provider", "source", "source_at", "observed_at", "batch_id"],
        ) || evidence.get("provider").and_then(serde_json::Value::as_str) != Some("Eastmoney")
            || evidence
                .get("source")
                .and_then(serde_json::Value::as_str)
                .is_none_or(|source| source.trim().is_empty())
        {
            return Err("counted_source_only_binding_invalid");
        }
        let evidence_batch_id = evidence
            .get("batch_id")
            .and_then(serde_json::Value::as_str)
            .ok_or("counted_source_only_binding_invalid")?;
        if evidence_batch_id.trim().is_empty() {
            return Err("counted_source_only_binding_invalid");
        }
        let evidence_source_at = evidence
            .get("source_at")
            .and_then(serde_json::Value::as_str)
            .ok_or("counted_source_only_binding_invalid")?;
        let evidence_observed_at = evidence
            .get("observed_at")
            .and_then(serde_json::Value::as_str)
            .and_then(|value| crate::push_templates::parse_r04_observed_at(value).ok())
            .ok_or("counted_source_only_binding_invalid")?;
        let projection = object
            .get("ordered_projection")
            .and_then(serde_json::Value::as_array)
            .filter(|rows| !rows.is_empty())
            .ok_or("counted_source_only_binding_invalid")?;
        if !r04_projection_is_exact(projection) {
            return Err("counted_source_only_binding_invalid");
        }
        let evidence_source = evidence
            .get("source")
            .and_then(serde_json::Value::as_str)
            .ok_or("counted_source_only_binding_invalid")?;
        let expected_rule_ids = ["BR-110", "BR-140", "BR-162", "BR-192", "BR-200"];
        let transition_rule_ids = transition_basis
            .get("rule_ids")
            .and_then(serde_json::Value::as_array)
            .ok_or("counted_source_only_binding_invalid")?;
        let transition_batch_ids = transition_basis
            .get("batch_ids")
            .and_then(serde_json::Value::as_array)
            .ok_or("counted_source_only_binding_invalid")?;
        if transition_basis
            .get("source")
            .and_then(serde_json::Value::as_str)
            != Some(evidence_source)
            || transition_basis
                .get("source_time")
                .and_then(serde_json::Value::as_str)
                != Some(business_date.as_str())
            || transition_basis
                .get("snapshot_size")
                .and_then(serde_json::Value::as_u64)
                != u64::try_from(projection.len()).ok()
            || transition_rule_ids.len() != expected_rule_ids.len()
            || !transition_rule_ids
                .iter()
                .zip(expected_rule_ids)
                .all(|(actual, expected)| actual.as_str() == Some(expected))
            || transition_batch_ids.len() != 1
            || transition_batch_ids[0].as_str() != Some(evidence_batch_id)
        {
            return Err("counted_source_only_binding_invalid");
        }
        match &self.origin {
            CountedDeliveryOrigin::Provider {
                observed_at: Some(observed_at),
                as_of: Some(as_of),
                ordered_batch_ids,
            } if *as_of == self.business_date
                && ordered_batch_ids.len() == 1
                && ordered_batch_ids[0] == evidence_batch_id
                && evidence_source_at == business_date
                && evidence_observed_at.with_timezone(&Utc) == *observed_at => {}
            _ => return Err("counted_source_only_binding_invalid"),
        }
        Ok(())
    }

    pub fn validate_r04_source_only_text(&self, text: &str) -> Result<(), &'static str> {
        self.validate_r04_source_only()?;
        let canonical: serde_json::Value = serde_json::from_slice(&self.source_binding_canonical)
            .map_err(|_| "counted_source_only_binding_invalid")?;
        let expected_hash = canonical
            .get("rendered_content_sha256")
            .and_then(serde_json::Value::as_str)
            .ok_or("counted_source_only_binding_invalid")?;
        if sha256_hex(text.as_bytes()) != expected_hash {
            return Err("counted_source_only_binding_invalid");
        }
        Ok(())
    }

    pub fn validate_r08_public_source_only(&self) -> Result<(), &'static str> {
        const INVALID: &str = "counted_r08_source_only_binding_invalid";
        let validated = super::push_templates::validate_r08_public_source_binding_canonical_bytes(
            &self.source_binding_canonical,
        )?;
        if self.business_date != validated.business_date
            || self.schedule_occurrence_identity != validated.task_identity
            || self.delivery_subject_hash != validated.delivery_subject_identity
            || !matches!(self.scope, CountedDeliveryScope::Global)
            || sha256_hex(&self.source_binding_canonical) != self.source_evidence_fingerprint
        {
            return Err(INVALID);
        }
        let task_binding = self.task_binding.as_ref().ok_or(INVALID)?;
        if task_binding.task_identity != validated.task_identity
            || task_binding.transition_basis_canonical != validated.transition_basis_canonical
            || sha256_hex(&task_binding.transition_basis_canonical)
                != task_binding.transition_basis_sha256
        {
            return Err(INVALID);
        }
        match &self.origin {
            CountedDeliveryOrigin::Provider {
                observed_at: Some(observed_at),
                as_of: Some(as_of),
                ordered_batch_ids,
            } if *as_of == validated.business_date
                && *observed_at == validated.max_observed_at
                && *ordered_batch_ids == validated.ordered_batch_ids => {}
            _ => return Err(INVALID),
        }
        Ok(())
    }

    pub fn validate_r08_public_source_only_text(&self, text: &str) -> Result<(), &'static str> {
        let validated = super::push_templates::validate_r08_public_source_binding_canonical_bytes(
            &self.source_binding_canonical,
        )?;
        self.validate_r08_public_source_only()?;
        if sha256_hex(text.as_bytes()) != validated.rendered_content_sha256 {
            return Err("counted_r08_source_only_binding_invalid");
        }
        Ok(())
    }
}

fn p01_limit_pools_are_exact(binding: &P01LimitPoolsBinding, evidence_date: &str) -> bool {
    #[derive(serde::Serialize)]
    struct ExactRequest<'a> {
        kind: &'static str,
        trading_date: &'a str,
        limit: u32,
    }
    let Ok(request_bytes) = serde_json::to_vec(&ExactRequest {
        kind: "Upper",
        trading_date: evidence_date,
        limit: 200,
    }) else {
        return false;
    };
    let mut request_preimage = b"P01_LIMIT_POOLS_REQUEST_V1\0".to_vec();
    request_preimage.extend_from_slice(&request_bytes);
    let expected_request_hash = sha256_hex(&request_preimage);

    binding.request_kind == "Upper"
        && binding.request_trading_date == evidence_date
        && binding.request_limit == 200
        && binding.request_hash == expected_request_hash
        && p01_nonempty_source(
            &binding.provider,
            &binding.source,
            &binding.observed_at,
            &binding.batch_id,
        )
        && binding.source_at == evidence_date
        && !binding.verified_empty
        && binding.record_count > 0
        && binding.record_count == binding.ordered_record_hashes.len()
        && binding
            .ordered_record_hashes
            .iter()
            .all(|hash| is_sha256_hex(hash))
}

fn p01_chain_is_exact(
    chain: &P01ChainDailyBinding,
    limit_pools: &P01LimitPoolsBinding,
    evidence_date: &str,
) -> bool {
    chain.source_at == evidence_date
        && chain.limit_pool_batch_id == limit_pools.batch_id
        && chain.ordered_limit_pool_record_hashes == limit_pools.ordered_record_hashes
        && chain.record_count > 0
        && chain.record_count == chain.ordered_row_hashes.len()
        && chain
            .ordered_row_hashes
            .iter()
            .all(|hash| is_sha256_hex(hash))
        && is_sha256_hex(&chain.persistence_receipt)
}

fn p01_heads_are_exact(
    head_codes: &[String],
    identities: &P01SecurityIdentityBinding,
    news: &[P01InstrumentNewsBinding],
    evidence_date: &str,
    business_date: &str,
) -> bool {
    let unique_heads = head_codes.iter().collect::<std::collections::HashSet<_>>();
    if head_codes.is_empty()
        || head_codes.len() > 3
        || unique_heads.len() != head_codes.len()
        || head_codes.iter().any(|code| !p01_code_is_valid(code))
        || identities.requested_codes != head_codes
        || identities.resolved_codes != head_codes
        || !p01_nonempty_source(
            &identities.provider,
            &identities.source,
            &identities.observed_at,
            &identities.batch_id,
        )
        || identities
            .source_at
            .as_ref()
            .is_some_and(|source_at| source_at.trim().is_empty())
        || identities.ordered_record_hashes.len() != head_codes.len()
        || identities
            .ordered_record_hashes
            .iter()
            .any(|hash| !is_sha256_hex(hash))
        || news.len() != head_codes.len()
    {
        return false;
    }

    let mut total_news_records = 0usize;
    for (expected_code, batch) in head_codes.iter().zip(news) {
        if batch.code != *expected_code
            || batch.range_start != evidence_date
            || batch.range_end != business_date
            || !p01_nonempty_source(
                &batch.provider,
                &batch.source,
                &batch.observed_at,
                &batch.batch_id,
            )
            || batch
                .source_at
                .as_ref()
                .is_some_and(|source_at| source_at.trim().is_empty())
            || batch.record_count != batch.ordered_record_hashes.len()
            || batch
                .ordered_record_hashes
                .iter()
                .any(|hash| !is_sha256_hex(hash))
            || batch.verified_empty != batch.ordered_record_hashes.is_empty()
        {
            return false;
        }
        total_news_records = total_news_records.saturating_add(batch.record_count);
    }
    total_news_records > 0
}

fn p01_exclusions_are_exact(
    exclusions: &[P01ExcludedLimitPoolRecord],
    limit_pool_record_hashes: &[String],
) -> bool {
    let mut seen = std::collections::HashSet::with_capacity(exclusions.len());
    exclusions.iter().all(|row| {
        is_sha256_hex(&row.record_hash)
            && row.reason_code == "p01_chain_classification_missing"
            && limit_pool_record_hashes.contains(&row.record_hash)
            && seen.insert(row.record_hash.as_str())
    })
}

fn p01_nonempty_source(provider: &str, source: &str, observed_at: &str, batch_id: &str) -> bool {
    [provider, source, observed_at, batch_id]
        .iter()
        .all(|value| !value.trim().is_empty())
}

fn p01_code_is_valid(code: &str) -> bool {
    #[cfg(test)]
    if let Some(code) = code.strip_prefix("TEST_CODE_") {
        return code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit());
    }
    code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit())
}

fn p01_domain_sha256(domain: &[u8], bytes: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(domain);
    digest.update(bytes);
    hex::encode(digest.finalize())
}

fn r04_object_has_exact_keys(
    object: &serde_json::Map<String, serde_json::Value>,
    expected: &[&str],
) -> bool {
    object.len() == expected.len() && expected.iter().all(|key| object.contains_key(*key))
}

fn r04_optional_finite_number(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> bool {
    object
        .get(key)
        .is_some_and(|value| value.is_null() || r04_finite_number(value).is_some())
}

fn r04_finite_number(value: &serde_json::Value) -> Option<f64> {
    value.as_f64().filter(|number| number.is_finite())
}

fn r04_projection_is_exact(projection: &[serde_json::Value]) -> bool {
    for (expected_ordinal, row) in projection.iter().enumerate() {
        let Some(row) = row.as_object() else {
            return false;
        };
        if !r04_object_has_exact_keys(
            row,
            &[
                "source_order_ordinal",
                "exchange",
                "code",
                "ranking_net_amount_yuan",
                "disclosures",
            ],
        ) || row
            .get("source_order_ordinal")
            .and_then(serde_json::Value::as_u64)
            != u64::try_from(expected_ordinal).ok()
            || !matches!(
                row.get("exchange").and_then(serde_json::Value::as_str),
                Some("SH" | "SZ" | "BJ")
            )
            || row
                .get("code")
                .and_then(serde_json::Value::as_str)
                .is_none_or(|code| code.trim().is_empty())
            || !row
                .get("ranking_net_amount_yuan")
                .and_then(r04_finite_number)
                .is_some_and(|amount| amount > 0.0)
        {
            return false;
        }
        let Some(disclosures) = row
            .get("disclosures")
            .and_then(serde_json::Value::as_array)
            .filter(|disclosures| !disclosures.is_empty())
        else {
            return false;
        };
        for disclosure in disclosures {
            let Some(disclosure) = disclosure.as_object() else {
                return false;
            };
            if !r04_object_has_exact_keys(
                disclosure,
                &[
                    "entry_id",
                    "trade_id",
                    "reason",
                    "buy_amount_yuan",
                    "sell_amount_yuan",
                    "net_amount_yuan",
                    "turnover_rate_pct",
                    "seats",
                ],
            ) || disclosure
                .get("entry_id")
                .and_then(serde_json::Value::as_str)
                .is_none_or(|entry_id| entry_id.trim().is_empty())
                || disclosure
                    .get("trade_id")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|trade_id| trade_id.trim().is_empty())
                || !disclosure.get("reason").is_some_and(|reason| {
                    reason.is_null()
                        || reason
                            .as_str()
                            .is_some_and(|reason| !reason.trim().is_empty())
                })
                || !r04_optional_finite_number(disclosure, "buy_amount_yuan")
                || !r04_optional_finite_number(disclosure, "sell_amount_yuan")
                || !r04_optional_finite_number(disclosure, "net_amount_yuan")
                || !r04_optional_finite_number(disclosure, "turnover_rate_pct")
            {
                return false;
            }
            let Some(seats) = disclosure
                .get("seats")
                .and_then(serde_json::Value::as_array)
                .filter(|seats| seats.len() == 10)
            else {
                return false;
            };
            let mut buy_ranks = [false; 5];
            let mut sell_ranks = [false; 5];
            for seat in seats {
                let Some(seat) = seat.as_object() else {
                    return false;
                };
                if !r04_object_has_exact_keys(
                    seat,
                    &[
                        "side",
                        "rank",
                        "seat_name",
                        "amount_yuan",
                        "buy_amount_yuan",
                        "sell_amount_yuan",
                        "net_amount_yuan",
                    ],
                ) || seat
                    .get("seat_name")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|seat_name| seat_name.trim().is_empty())
                    || !seat
                        .get("amount_yuan")
                        .and_then(r04_finite_number)
                        .is_some_and(|amount| amount > 0.0)
                    || !r04_optional_finite_number(seat, "buy_amount_yuan")
                    || !r04_optional_finite_number(seat, "sell_amount_yuan")
                    || !r04_optional_finite_number(seat, "net_amount_yuan")
                {
                    return false;
                }
                let Some(rank) = seat.get("rank").and_then(serde_json::Value::as_u64) else {
                    return false;
                };
                let Ok(rank_index) = usize::try_from(rank.saturating_sub(1)) else {
                    return false;
                };
                let Some(ranks) = (match seat.get("side").and_then(serde_json::Value::as_str) {
                    Some("buy") => Some(&mut buy_ranks),
                    Some("sell") => Some(&mut sell_ranks),
                    _ => None,
                }) else {
                    return false;
                };
                let Some(seen) = ranks.get_mut(rank_index) else {
                    return false;
                };
                if *seen {
                    return false;
                }
                *seen = true;
            }
            if !buy_ranks.into_iter().all(std::convert::identity)
                || !sell_ranks.into_iter().all(std::convert::identity)
            {
                return false;
            }
        }
    }
    true
}

pub(super) struct MagiclawAuthoritativeSink {
    namespace: RuntimeNamespace,
    push_log_writer: Arc<crate::notify::PinnedPushLogWriter>,
    delivery_audit: Arc<stock_analysis::event::AuditDispatcher>,
}

impl MagiclawAuthoritativeSink {
    pub(super) fn bind(namespace: RuntimeNamespace) -> Result<Self, String> {
        let push_log_writer =
            crate::notify::eager_bind_push_log_capability(&namespace).map_err(|error| {
                format!(
                    "eagerly bind BR-192 push-log namespace={}: {error}",
                    namespace.label()
                )
            })?;
        let delivery_audit = bind_counted_delivery_audit(&namespace)?;
        Ok(Self {
            namespace,
            push_log_writer,
            delivery_audit,
        })
    }

    #[cfg(test)]
    pub(super) fn from_test_artifacts(
        namespace: RuntimeNamespace,
        push_log_writer: crate::notify::PinnedPushLogWriter,
        delivery_audit: stock_analysis::event::AuditDispatcher,
    ) -> Self {
        Self {
            namespace,
            push_log_writer: Arc::new(push_log_writer),
            delivery_audit: Arc::new(delivery_audit),
        }
    }

    fn reject_namespace(error: String) -> AuthoritativeSinkResult {
        let reason_code = if error == "production configuration rejected: V10_DRY_RUN_PUSH=1" {
            "production_dry_run_configuration_rejected"
        } else if error.starts_with("BR-192 authoritative sink namespace mismatch:") {
            "delivery_runtime_namespace_mismatch"
        } else {
            "delivery_runtime_mode_rejected"
        };
        AuthoritativeSinkResult::Rejected(stock_analysis::durable_delivery::TypedRejection {
            reason_code: reason_code.to_owned(),
            evidence: error.into_bytes(),
            retry_authorized: false,
            observed_at: Utc::now(),
        })
    }
}

impl AuthoritativeSinkPort for MagiclawAuthoritativeSink {
    fn sink_identity(&self) -> &str {
        "magiclaw-cli-typed-v1"
    }

    fn deliver(&self, request: &AuthoritativeDeliveryRequest) -> AuthoritativeSinkResult {
        let current_namespace = match resolve_runtime_namespace() {
            Ok(namespace) => namespace,
            Err(error) => return Self::reject_namespace(error),
        };
        if current_namespace != self.namespace {
            return Self::reject_namespace(format!(
                "BR-192 authoritative sink namespace mismatch: bound={} current={}",
                self.namespace.label(),
                current_namespace.label()
            ));
        }
        if let Err(reason) = crate::retained_market_observation::validate_authoritative_request(
            &self.namespace,
            request,
            Utc::now(),
        ) {
            return AuthoritativeSinkResult::Rejected(
                stock_analysis::durable_delivery::TypedRejection {
                    reason_code: "retained_observation_physical_guard_rejected".to_owned(),
                    evidence: reason.into_bytes(),
                    retry_authorized: false,
                    observed_at: Utc::now(),
                },
            );
        }
        if let Err(reason) = crate::auction_input_alerts::validate_authoritative_request(
            &self.namespace,
            request,
            Utc::now(),
        ) {
            return AuthoritativeSinkResult::Rejected(
                stock_analysis::durable_delivery::TypedRejection {
                    reason_code: "auction_input_physical_guard_rejected".to_owned(),
                    evidence: reason.into_bytes(),
                    retry_authorized: false,
                    observed_at: Utc::now(),
                },
            );
        }
        crate::notify::deliver_authoritative_blocking(
            &self.namespace,
            &self.push_log_writer,
            &self.delivery_audit,
            request,
        )
    }
}

fn bind_counted_delivery_audit(
    namespace: &RuntimeNamespace,
) -> Result<Arc<stock_analysis::event::AuditDispatcher>, String> {
    let dispatcher = match namespace {
        RuntimeNamespace::Production => stock_analysis::event::bind_production_delivery_audit(),
        RuntimeNamespace::Test { test_code } => {
            stock_analysis::event::bind_test_delivery_audit(test_code)
        }
    }?;
    dispatcher.preflight().map_err(|error| {
        format!(
            "eagerly bind counted delivery audit namespace={}: {error}",
            namespace.label()
        )
    })?;
    Ok(dispatcher)
}

#[cfg(not(test))]
static RUNTIME: OnceLock<RuntimeCacheEntry<RuntimeState>> = OnceLock::new();

#[cfg(test)]
type TestRuntimeMap = Mutex<std::collections::BTreeMap<String, Result<Arc<RuntimeState>, String>>>;

#[cfg(test)]
static TEST_RUNTIMES: OnceLock<TestRuntimeMap> = OnceLock::new();

pub fn is_counted_kind(kind: PushKind) -> bool {
    durable_kind_and_sub_kind(kind).is_some()
}

/// Validate the physical runtime boundary before opening a coordinator,
/// reserving a counted decision or calling the authoritative sink.
///
/// `V10_DRY_RUN_PUSH` is a test-only transport switch. Accepting it in
/// production would let a synthetic TEST_CODE receipt become authoritative
/// production evidence, so production fails closed instead of silently
/// removing the switch and unexpectedly sending a real message.
pub fn validate_runtime_delivery_mode() -> Result<Option<String>, String> {
    match current_runtime_namespace()? {
        RuntimeNamespace::Production => Ok(None),
        RuntimeNamespace::Test { test_code } => Ok(Some(test_code)),
    }
}

pub(super) fn current_runtime_namespace() -> Result<RuntimeNamespace, String> {
    resolve_runtime_namespace()
}

/// No runtime flag can enable frozen platform work in the production store.
/// Existing isolated platform regressions retain their own Test namespace.
pub(super) fn frozen_platform_features_enabled() -> bool {
    current_runtime_namespace().is_ok_and(|namespace| namespace.platform_features_enabled())
}

fn resolve_runtime_namespace() -> Result<RuntimeNamespace, String> {
    let environment = stock_analysis::risk::env_guard::current_env();
    let dry_run_requested = std::env::var("V10_DRY_RUN_PUSH").ok().as_deref() == Some("1");
    match environment {
        stock_analysis::risk::env_guard::TradingEnv::Prod if dry_run_requested => {
            Err("production configuration rejected: V10_DRY_RUN_PUSH=1".to_owned())
        }
        stock_analysis::risk::env_guard::TradingEnv::Prod => Ok(RuntimeNamespace::Production),
        stock_analysis::risk::env_guard::TradingEnv::Test if !dry_run_requested => {
            Err("test durable delivery requires V10_DRY_RUN_PUSH=1".to_owned())
        }
        stock_analysis::risk::env_guard::TradingEnv::Test => {
            let test_code = resolve_test_code(None)?;
            Ok(RuntimeNamespace::Test { test_code })
        }
    }
}

pub async fn ensure_startup_reconciled() -> Result<StartupReconcileEvidence, String> {
    let state = runtime_state()?;
    if state.producer_ready.load(Ordering::Acquire) {
        return Ok(StartupReconcileEvidence {
            progress_count: 0,
            resumed_sink_calls: 0,
            non_progressable_foreign_attempts: Vec::new(),
            non_progressable_manual_reviews: Vec::new(),
            schedule_hydrations: pending_hydrations(state.as_ref())?,
        });
    }

    let reconcile_state = Arc::clone(&state);
    let evidence =
        tokio::task::spawn_blocking(move || reconcile_startup_blocking(reconcile_state.as_ref()))
            .await
            .map_err(|error| format!("BR-192 startup reconciliation join failed: {error}"))??;
    state.producer_ready.store(true, Ordering::Release);

    // 2026-12-13: a `Uncertain` cooldown head denies every new decision for its
    // kind/scope until a human runs `resolve_uncertain`. One unresolved Feishu
    // result on 2026-11-26 froze `IntradayMarket`/`GLOBAL` for 11 trading days
    // with zero deliveries and no alert. Resolve aged uncertain reviews here so
    // a single unconfirmed message can never silently kill a whole push line.
    //
    // Only the production namespace does this: unit tests share one immutable
    // audit directory, and an extra blocking task would only add scheduling noise
    // to already order-sensitive fixtures.
    if matches!(state.namespace, RuntimeNamespace::Production) {
        let uncertain_state = Arc::clone(&state);
        match tokio::task::spawn_blocking(move || {
            startup_uncertain_report(uncertain_state.as_ref())
        })
        .await
        .map_err(|error| format!("BR-192 startup uncertain report join failed: {error}"))?
        {
            Ok(report) => {
                if report.resolved > 0 || report.resolve_failed > 0 {
                    log::warn!(
                        "[DurableDelivery][BR-192] aged uncertain auto-resolution resolved={} failed={} threshold_hours={}",
                        report.resolved,
                        report.resolve_failed,
                        AUTO_RESOLVE_UNCERTAIN_AFTER_HOURS
                    );
                }
                if !report.blocked_heads.is_empty() {
                    log::error!(
                        "[DurableDelivery][BR-192] cooldown heads still blocking admission after startup: {:?}",
                        report.blocked_heads
                    );
                }
            }
            Err(error) => {
                log::warn!("[DurableDelivery][BR-192] startup uncertain report skipped: {error}");
            }
        }
    }
    Ok(evidence)
}

/// Bind all namespace-sensitive counted and generic file capabilities before
/// any ordinary sink/router can deliver. This performs no provider or network
/// operation.
pub fn eager_bind_runtime_artifacts() -> Result<(), String> {
    runtime_state().map(|_| ())
}

#[derive(serde::Serialize)]
#[serde(deny_unknown_fields)]
struct P01FailureAuditV1<'a> {
    schema_version: &'static str,
    rule_ids: [&'static str; 2],
    template_id: &'static str,
    execution_mode: &'a str,
    business_date: Option<String>,
    evidence_date: Option<String>,
    observed_at: String,
    reason_code: &'static str,
    retryable: bool,
    stage: &'static str,
    source_evidence_sha256: Option<&'a str>,
}

/// Append one pre-delivery P-01 failure to the existing fsync'd immutable
/// durable audit chain. Provider-specific failures remain additionally owned
/// by their acquisition audits; absence of a composed source hash stays null.
pub async fn append_p01_failure_audit(
    execution_mode: &str,
    observed_at: DateTime<chrono::Local>,
    failure: &crate::p01::P01Failure,
    source_evidence_sha256: Option<&str>,
) -> Result<String, String> {
    let canonical =
        p01_failure_audit_canonical(execution_mode, observed_at, failure, source_evidence_sha256)?;
    let canonical_sha256 = sha256_hex(&canonical);
    let identity = format!("p01-failure:{canonical_sha256}");
    let state = runtime_state()?;
    let append = Arc::clone(&state.append);
    tokio::task::spawn_blocking(move || {
        append_p01_failure_audit_exact(append.as_ref(), &identity, &canonical, &canonical_sha256)
    })
    .await
    .map_err(|error| format!("join BR-241 P-01 failure audit append: {error}"))?
}

fn append_p01_failure_audit_exact(
    append: &dyn ImmutableAppendPort,
    identity: &str,
    canonical: &[u8],
    canonical_sha256: &str,
) -> Result<String, String> {
    append
        .append_exact("P01FailureV1", identity, canonical, canonical_sha256)
        .map_err(|error| format!("append BR-241 P-01 failure audit: {error}"))
}

fn p01_failure_audit_canonical(
    execution_mode: &str,
    observed_at: DateTime<chrono::Local>,
    failure: &crate::p01::P01Failure,
    source_evidence_sha256: Option<&str>,
) -> Result<Vec<u8>, String> {
    if !matches!(execution_mode, "Scheduled" | "Compensation")
        || source_evidence_sha256.is_some_and(|hash| !is_sha256_hex(hash))
    {
        return Err("BR-241 P-01 failure audit identity invalid".to_owned());
    }
    serde_json::to_vec(&P01FailureAuditV1 {
        schema_version: "stock_analysis.p01_failure.v1",
        rule_ids: ["BR-241", "2.7"],
        template_id: "preopen_news_hot_v1",
        execution_mode,
        business_date: failure
            .business_date()
            .map(|date| date.format("%Y-%m-%d").to_string()),
        evidence_date: failure
            .evidence_date()
            .map(|date| date.format("%Y-%m-%d").to_string()),
        observed_at: observed_at.to_rfc3339(),
        reason_code: failure.reason_code(),
        retryable: failure.retryable(),
        stage: failure.stage(),
        source_evidence_sha256,
    })
    .map_err(|error| format!("serialize BR-241 P-01 failure audit: {error}"))
}

/// Read-only inspection of the existing Schema9 occurrence owner. Any stored
/// owner closes this ephemeral observation slot, including Uncertain/Rejected;
/// this producer never replays an old rendered snapshot after restart.
pub(super) fn retained_observation_occurrence_owned(
    date: NaiveDate,
    occurrence: &str,
) -> Result<bool, String> {
    if !occurrence.starts_with(&format!("retained-quote-observation:{date}:")) {
        return Err("retained_observation_occurrence_invalid".into());
    }
    let state = runtime_state()?;
    state
        .coordinator
        .inspect_exact_occurrence_owner(
            &date.to_string(),
            DurablePushKind::IntradayMarket,
            DeliverySubKind::None,
            "GLOBAL",
            occurrence,
        )
        .map(|owner| {
            if let Some(owner) = owner.as_ref() {
                log::info!(
                    "[retained-observation] existing_owner occurrence={} state={:?}; no resend",
                    occurrence,
                    owner.state
                );
            }
            owner.is_some()
        })
        .map_err(|error| error.to_string())
}

/// Source-only auction notices keep the real mode in the ordinary T-02
/// binding. Inspect all mode variants so a global mode change cannot duplicate
/// the same input episode. No mutation, resume, or retry is authorized here.
pub(super) fn auction_input_occurrence_source(
    date: NaiveDate,
    fingerprint: &str,
) -> Result<Option<Vec<u8>>, String> {
    if !is_sha256_hex(fingerprint) {
        return Err("auction_input_fingerprint_invalid".into());
    }
    let state = runtime_state()?;
    auction_input_occurrence_source_from(&state.coordinator, date, fingerprint)
}

pub(super) fn auction_input_occurrence_source_from(
    coordinator: &DurableDeliveryCoordinator,
    date: NaiveDate,
    fingerprint: &str,
) -> Result<Option<Vec<u8>>, String> {
    let mut source = None;
    for mode in ["Full", "Degraded", "Unsafe"] {
        let occurrence = format!("data-mode-v2:{date}:{mode}:{fingerprint}");
        let owner = coordinator
            .inspect_exact_occurrence_owner(
                &date.to_string(),
                DurablePushKind::DataMode,
                DeliverySubKind::None,
                "GLOBAL",
                &occurrence,
            )
            .map_err(|error| error.to_string())?;
        if let Some(owner) = owner {
            if source.is_some() {
                return Err("auction_input_multiple_mode_owners".into());
            }
            if owner.envelope.retry_authorized || owner.envelope.task_binding.is_some() {
                return Err("auction_input_original_authority_invalid".into());
            }
            source = Some(owner.envelope.source_binding_canonical);
        }
    }
    Ok(source)
}

pub fn pending_schedule_hydrations() -> Result<Vec<ScheduleHydration>, String> {
    let state = runtime_state()?;
    pending_hydrations(state.as_ref())
}

pub fn acknowledge_local_schedule_hydrations(
    transition_identities: &std::collections::BTreeSet<String>,
) -> Result<(), String> {
    if transition_identities.is_empty() {
        return Ok(());
    }
    let state = runtime_state()?;
    acknowledge_schedule_hydrations_blocking(state.as_ref(), transition_identities, Utc::now())
}

fn p01_compensation_binding_is_authorized(
    binding: &CountedDeliveryBinding,
    kind: PushKind,
    text: &str,
) -> bool {
    let Some(active_business_date) = active_p01_compensation_business_date() else {
        return false;
    };
    if kind != PushKind::PreopenNewsHot
        || binding.business_date() != active_business_date
        || binding.validate_p01_text(text).is_err()
    {
        return false;
    }
    serde_json::from_slice::<P01CanonicalSourceBinding>(binding.source_binding_canonical())
        .is_ok_and(|canonical| canonical.render_mode == "Compensation")
}

fn p01_compensation_envelope_is_authorized(envelope: &DeliveryEnvelope) -> bool {
    let Some(active_business_date) = active_p01_compensation_business_date() else {
        return false;
    };
    envelope.push_kind == DurablePushKind::PreopenNewsHot
        && envelope.business_date == active_business_date.format("%Y-%m-%d").to_string()
        && serde_json::from_slice::<P01CanonicalSourceBinding>(&envelope.source_binding_canonical)
            .is_ok_and(|canonical| canonical.render_mode == "Compensation")
}

fn p01_compensation_claim_is_authorized(
    business_date: NaiveDate,
    push_kind: DurablePushKind,
    sub_kind: DeliverySubKind,
    scope_key: &str,
    occurrence_identity: &str,
) -> bool {
    active_p01_compensation_business_date() == Some(business_date)
        && push_kind == DurablePushKind::PreopenNewsHot
        && sub_kind == DeliverySubKind::None
        && scope_key == "GLOBAL"
        && occurrence_identity == format!("p01:{business_date}")
}

pub async fn deliver_counted_binding(
    binding: CountedDeliveryBinding,
    kind: PushKind,
    text: String,
    sub_kind: Option<DailyReportSubKind>,
) -> PushOutcome {
    if !p01_compensation_binding_is_authorized(&binding, kind, &text) {
        if let Err(error) = ensure_startup_reconciled().await {
            return PushOutcome::Denied(format!("durable delivery admission frozen: {error}"));
        }
    }
    let envelope = match envelope_from_binding(binding, kind, &text, sub_kind) {
        Ok(envelope) => envelope,
        Err(error) => {
            return PushOutcome::Denied(format!("durable delivery envelope rejected: {error}"));
        }
    };
    match deliver_envelope(envelope).await {
        Ok(evidence)
            if kind == PushKind::NewsAiAnalysis
                && evidence.state == DecisionState::RejectedDurable =>
        {
            match rejected_news_ai_sink_evidence(evidence.decision_identity.clone()).await {
                Ok(Some(rejection)) => {
                    news_ai_sink_rejection_outcome(&evidence.decision_identity, &rejection)
                }
                Ok(None) => outcome_from_state(evidence.state),
                Err(error) => PushOutcome::SinkError(error),
            }
        }
        Ok(evidence) => outcome_from_state(evidence.state),
        Err(error) => PushOutcome::SinkError(error),
    }
}

/// Only a capability minted by RuntimeP01Port::push reaches this route.
/// Generic counted delivery and startup recovery continue using prepare().
pub(crate) async fn deliver_p01_origin_binding(
    binding: CountedDeliveryBinding,
    text: String,
    origin: crate::p01::P01OriginDispatch,
) -> PushOutcome {
    if validate_p01_origin_binding(&binding, &text, &origin).is_err() {
        return PushOutcome::Denied("p01_origin_binding_invalid".to_owned());
    }
    if !p01_compensation_binding_is_authorized(&binding, PushKind::PreopenNewsHot, &text) {
        if let Err(error) = ensure_startup_reconciled().await {
            return PushOutcome::Denied(format!("durable delivery admission frozen: {error}"));
        }
    }
    let envelope = match envelope_from_binding(binding, PushKind::PreopenNewsHot, &text, None) {
        Ok(envelope) => envelope,
        Err(error) => {
            return PushOutcome::Denied(format!("durable delivery envelope rejected: {error}"));
        }
    };
    match deliver_envelope_with_p01_origin(envelope, Some(origin.producer())).await {
        Ok(evidence) => outcome_from_state(evidence.state),
        Err(error) => PushOutcome::SinkError(error),
    }
}

fn validate_p01_origin_binding(
    binding: &CountedDeliveryBinding,
    text: &str,
    origin: &crate::p01::P01OriginDispatch,
) -> Result<(), &'static str> {
    const INVALID: &str = "p01_origin_binding_invalid";
    binding.validate_p01_text(text).map_err(|_| INVALID)?;
    let canonical: P01CanonicalSourceBinding =
        serde_json::from_slice(binding.source_binding_canonical()).map_err(|_| INVALID)?;
    let (expected_mode, expected_producer) = match origin.mode() {
        crate::p01::P01RenderMode::Scheduled => ("Scheduled", P01OriginProducer::Scheduled),
        crate::p01::P01RenderMode::Compensation => {
            ("Compensation", P01OriginProducer::Compensation)
        }
    };
    let business_date = origin.business_date().format("%Y-%m-%d").to_string();
    let occurrence_identity = format!("p01:{business_date}");
    if origin.producer() != expected_producer
        || binding.business_date() != origin.business_date()
        || binding.schedule_occurrence_identity() != occurrence_identity
        || origin.occurrence_identity() != occurrence_identity
        || canonical.render_mode != expected_mode
        || canonical.business_date != business_date
        || canonical.schedule_occurrence_identity != occurrence_identity
    {
        return Err(INVALID);
    }
    Ok(())
}

fn news_ai_sink_rejection_outcome(
    decision_identity: &str,
    rejection: &stock_analysis::durable_delivery::TypedRejection,
) -> PushOutcome {
    PushOutcome::SinkError(format!(
        "counted_sink_rejected reason_code={} retry_authorized={} decision={}",
        rejection.reason_code, rejection.retry_authorized, decision_identity,
    ))
}

async fn rejected_news_ai_sink_evidence(
    decision_identity: String,
) -> Result<Option<stock_analysis::durable_delivery::TypedRejection>, String> {
    let state = runtime_state()?;
    tokio::task::spawn_blocking(move || {
        state
            .coordinator
            .rejected_sink_evidence(&decision_identity)
            .map_err(|error| format!("read rejected NewsAI sink {decision_identity}: {error}"))
    })
    .await
    .map_err(|error| format!("read rejected NewsAI sink task failed: {error}"))?
}

/// BR-196 presentation-gated durable envelope entry. The descriptor token is
/// consumed here and its notification kind must map to the envelope's exact
/// durable kind/sub-kind before any persistence or sink side effect.
pub async fn deliver_presented_envelope(
    token: crate::presentation_registry::ProductionPresentationToken,
    envelope: DeliveryEnvelope,
) -> Result<DurableDispatchEvidence, String> {
    let notification_kind = token.descriptor().push_kind;
    let Some((expected_kind, expected_sub_kind)) = durable_kind_and_sub_kind(notification_kind)
    else {
        return Err("BR-196 presentation kind has no durable delivery mapping".to_string());
    };
    if envelope.push_kind != expected_kind || envelope.sub_kind != expected_sub_kind {
        return Err("BR-196 presentation token/envelope kind mismatch".to_string());
    }
    deliver_envelope(envelope).await
}

async fn deliver_envelope(envelope: DeliveryEnvelope) -> Result<DurableDispatchEvidence, String> {
    deliver_envelope_with_p01_origin(envelope, None).await
}

async fn deliver_envelope_with_p01_origin(
    envelope: DeliveryEnvelope,
    origin: Option<P01OriginProducer>,
) -> Result<DurableDispatchEvidence, String> {
    // BR-241 compensation is intentionally single-kind: its own exact claim
    // preflight/resume is authoritative and must not first resume unrelated
    // pending PushKinds through the global startup barrier.
    if !p01_compensation_envelope_is_authorized(&envelope) {
        ensure_startup_reconciled().await?;
    }
    let state = runtime_state()?;
    tokio::task::spawn_blocking(move || {
        deliver_envelope_blocking_with_p01_origin(state.as_ref(), envelope, origin)
    })
    .await
    .map_err(|error| format!("BR-192 counted delivery join failed: {error}"))?
}

/// Read the durable owner of an exact BusinessDateOnce occurrence.
///
/// BR-241 deliberately does not run startup reconciliation here because that
/// phase may resume an unrelated sink. Ordinary callers still require the
/// normal startup barrier; the exclusive P-01 compensation command may inspect
/// its own exact claim immediately after taking the production process lease.
pub async fn inspect_business_date_once_claim(
    business_date: NaiveDate,
    push_kind: stock_analysis::durable_delivery::PushKind,
    sub_kind: DeliverySubKind,
    scope_key: &str,
    occurrence_identity: &str,
) -> Result<Option<BusinessDateOnceDispatchEvidence>, String> {
    let state = runtime_state()?;
    if !state.producer_ready.load(Ordering::Acquire)
        && !p01_compensation_claim_is_authorized(
            business_date,
            push_kind,
            sub_kind,
            scope_key,
            occurrence_identity,
        )
    {
        return Err(
            "BR-241 BusinessDateOnce preflight requires completed startup reconciliation"
                .to_owned(),
        );
    }
    let query_state = Arc::clone(&state);
    let date = business_date.format("%Y-%m-%d").to_string();
    let scope_key = scope_key.to_owned();
    let occurrence_identity = occurrence_identity.to_owned();
    let evidence = tokio::task::spawn_blocking(move || {
        query_state
            .coordinator
            .inspect_business_date_once_claim(
                &date,
                push_kind,
                sub_kind,
                &scope_key,
                &occurrence_identity,
            )
            .map_err(|error| format!("inspect BR-241 BusinessDateOnce claim: {error}"))
    })
    .await
    .map_err(|error| format!("BR-241 BusinessDateOnce preflight join failed: {error}"))??;

    let Some(evidence) = evidence else {
        return Ok(None);
    };
    if let Some(hydration) = evidence.schedule_hydration.as_ref() {
        queue_hydrations(state.as_ref(), std::slice::from_ref(hydration))?;
    }
    Ok(Some(BusinessDateOnceDispatchEvidence {
        decision_identity: evidence.decision_identity,
        state: evidence.state,
        sink_calls: evidence.sink_calls,
        current_attempt_identity: evidence.current_attempt_identity,
        authoritative_receipt_sha256: evidence.authoritative_receipt_sha256,
        source_binding_mode: evidence.source_binding_mode,
        schedule_hydration: evidence.schedule_hydration,
    }))
}

/// Reconcile an existing exact BusinessDateOnce owner and resume only a
/// still-Reserved stored envelope. Provider acquisition is intentionally not
/// part of this seam.
pub async fn resume_business_date_once_claim(
    business_date: NaiveDate,
    push_kind: DurablePushKind,
    sub_kind: DeliverySubKind,
    scope_key: &str,
    occurrence_identity: &str,
) -> Result<Option<BusinessDateOnceDispatchEvidence>, String> {
    let state = runtime_state()?;
    if !state.producer_ready.load(Ordering::Acquire)
        && !p01_compensation_claim_is_authorized(
            business_date,
            push_kind,
            sub_kind,
            scope_key,
            occurrence_identity,
        )
    {
        return Err(
            "BR-241 BusinessDateOnce resume requires completed startup reconciliation".to_owned(),
        );
    }
    let resume_state = Arc::clone(&state);
    let scope_key = scope_key.to_owned();
    let occurrence_identity = occurrence_identity.to_owned();
    let evidence = tokio::task::spawn_blocking(move || {
        resume_business_date_once_claim_blocking(
            resume_state.as_ref(),
            business_date,
            push_kind,
            sub_kind,
            &scope_key,
            &occurrence_identity,
        )
    })
    .await
    .map_err(|error| format!("BR-241 BusinessDateOnce resume join failed: {error}"))??;
    if let Some(hydration) = evidence
        .as_ref()
        .and_then(|evidence| evidence.schedule_hydration.as_ref())
    {
        queue_hydrations(state.as_ref(), std::slice::from_ref(hydration))?;
    }
    Ok(evidence)
}

fn resume_business_date_once_claim_blocking(
    state: &RuntimeState,
    business_date: NaiveDate,
    push_kind: DurablePushKind,
    sub_kind: DeliverySubKind,
    scope_key: &str,
    occurrence_identity: &str,
) -> Result<Option<BusinessDateOnceDispatchEvidence>, String> {
    let _critical_section = state
        .counted_delivery_critical_section
        .lock()
        .map_err(|_| "BR-241 counted delivery critical-section mutex poisoned".to_owned())?;
    let evidence = state
        .coordinator
        .resume_business_date_once_claim(
            &business_date.format("%Y-%m-%d").to_string(),
            push_kind,
            sub_kind,
            scope_key,
            occurrence_identity,
            std::slice::from_ref(&state.sink),
            state.append.as_ref(),
            Utc::now(),
        )
        .map_err(|error| format!("resume BR-241 BusinessDateOnce claim: {error}"))?;
    Ok(evidence.map(|evidence| BusinessDateOnceDispatchEvidence {
        decision_identity: evidence.decision_identity,
        state: evidence.state,
        sink_calls: evidence.sink_calls,
        current_attempt_identity: evidence.current_attempt_identity,
        authoritative_receipt_sha256: evidence.authoritative_receipt_sha256,
        source_binding_mode: evidence.source_binding_mode,
        schedule_hydration: evidence.schedule_hydration,
    }))
}

/// Read the durable owner of an exact counted review occurrence.
///
/// BR-200 deliberately does not run startup reconciliation here: that phase
/// may resume a sink. Review producers may call this only after the normal
/// startup barrier has completed, preserving a strict read-only pre-provider
/// and pre-sink seam.
pub async fn inspect_review_task_occurrence(
    business_date: NaiveDate,
    push_kind: stock_analysis::durable_delivery::PushKind,
    task_identity: String,
) -> Result<Option<DurableDispatchEvidence>, String> {
    let review_task = match push_kind {
        DurablePushKind::ReviewLhb => crate::review_batch::ReviewTask::R04,
        DurablePushKind::EventCalendar => crate::review_batch::ReviewTask::R08,
        DurablePushKind::ReviewProviderTopN => crate::review_batch::ReviewTask::R09,
        DurablePushKind::TomorrowWatch => crate::review_batch::ReviewTask::R07,
        DurablePushKind::IndustryChain => crate::review_batch::ReviewTask::R03,
        DurablePushKind::PositionReview => crate::review_batch::ReviewTask::R11,
        DurablePushKind::ReviewBacktest => crate::review_batch::ReviewTask::R12,
        DurablePushKind::WatchlistTracking => crate::review_batch::ReviewTask::R13,
        DurablePushKind::CatalystReview => crate::review_batch::ReviewTask::A10,
        _ => {
            return Err(format!(
                "BR-200 unsupported review terminal preflight kind {push_kind}"
            ))
        }
    };
    let expected_task_identity =
        crate::review_batch::review_task_identity(business_date, review_task);
    if task_identity != expected_task_identity {
        return Err(format!(
            "BR-200 review terminal preflight identity mismatch for {}",
            review_task.label()
        ));
    }
    let policy = stock_analysis::durable_delivery::compiled_policy_catalog()
        .into_iter()
        .find(|row| row.push_kind == push_kind && row.sub_kind == DeliverySubKind::None)
        .ok_or_else(|| format!("BR-200 missing compiled review policy for {push_kind}"))?;
    if policy.window_mode == stock_analysis::durable_delivery::WindowMode::BusinessDateOnce {
        return inspect_business_date_once_claim(
            business_date,
            push_kind,
            DeliverySubKind::None,
            "GLOBAL",
            &task_identity,
        )
        .await
        .map(|evidence| {
            evidence.map(|evidence| DurableDispatchEvidence {
                decision_identity: evidence.decision_identity,
                state: evidence.state,
                schedule_hydration: evidence.schedule_hydration,
            })
        });
    }
    let state = runtime_state()?;
    if !state.producer_ready.load(Ordering::Acquire) {
        return Err(
            "BR-200 review terminal preflight requires completed startup reconciliation".to_owned(),
        );
    }
    let query_state = Arc::clone(&state);
    let date = business_date.format("%Y-%m-%d").to_string();
    let evidence = tokio::task::spawn_blocking(move || {
        query_state
            .coordinator
            .inspect_review_task_occurrence(
                &date,
                push_kind,
                DeliverySubKind::None,
                "GLOBAL",
                &task_identity,
            )
            .map_err(|error| format!("inspect BR-200 review occurrence: {error}"))
    })
    .await
    .map_err(|error| format!("BR-200 review terminal preflight join failed: {error}"))??;

    let Some(evidence) = evidence else {
        return Ok(None);
    };
    if let Some(hydration) = evidence.schedule_hydration.as_ref() {
        queue_hydrations(state.as_ref(), std::slice::from_ref(hydration))?;
    }
    Ok(Some(DurableDispatchEvidence {
        decision_identity: evidence.decision_identity,
        state: evidence.state,
        schedule_hydration: evidence.schedule_hydration,
    }))
}

/// BR-239 resumes an already-owned review occurrence exclusively from its
/// stored immutable envelope. It never prepares a replacement envelope, so a
/// producer can call it before any source/provider acquisition.
pub async fn resume_review_task_occurrence(
    business_date: NaiveDate,
    push_kind: stock_analysis::durable_delivery::PushKind,
    task_identity: String,
) -> Result<Option<DurableDispatchEvidence>, String> {
    let state = runtime_state()?;
    if !state.producer_ready.load(Ordering::Acquire) {
        return Err(
            "BR-239 review occurrence resume requires completed startup reconciliation".to_owned(),
        );
    }
    let resume_state = Arc::clone(&state);
    let evidence = tokio::task::spawn_blocking(move || {
        resume_review_task_occurrence_blocking(
            resume_state.as_ref(),
            business_date,
            push_kind,
            task_identity,
        )
    })
    .await
    .map_err(|error| format!("BR-239 review occurrence resume join failed: {error}"))??;
    if let Some(hydration) = evidence
        .as_ref()
        .and_then(|evidence| evidence.schedule_hydration.as_ref())
    {
        queue_hydrations(state.as_ref(), std::slice::from_ref(hydration))?;
    }
    Ok(evidence)
}

fn resume_review_task_occurrence_blocking(
    state: &RuntimeState,
    business_date: NaiveDate,
    push_kind: DurablePushKind,
    task_identity: String,
) -> Result<Option<DurableDispatchEvidence>, String> {
    let _critical_section = state
        .counted_delivery_critical_section
        .lock()
        .map_err(|_| "BR-239 counted delivery critical-section mutex poisoned".to_owned())?;
    let date = business_date.format("%Y-%m-%d").to_string();
    let inspect = || {
        state
            .coordinator
            .inspect_review_task_occurrence(
                &date,
                push_kind,
                DeliverySubKind::None,
                "GLOBAL",
                &task_identity,
            )
            .map_err(|error| format!("inspect BR-239 review occurrence: {error}"))
    };
    let Some(existing) = inspect()? else {
        return Ok(None);
    };

    let mut reconciled_hydrations = reconcile_current_decision(state, &existing.decision_identity)?;
    let stored_state = state
        .coordinator
        .decision_state(&existing.decision_identity)
        .map_err(|error| {
            format!(
                "read BR-239 review occurrence {}: {error}",
                existing.decision_identity
            )
        })?;
    // 2026-08-31: 补推路径对 RejectedDurable 同样尝试 resume —
    // `resume_deliverable` 内部仅对 retry_authorized 的 RejectedDurable 重开
    // attempt (`reacquire_rejected`), 未授权时安全 no-op, 不会产生副作用。
    if matches!(
        stored_state,
        DecisionState::Reserved | DecisionState::RejectedDurable
    ) {
        state
            .coordinator
            .resume_deliverable(
                &existing.decision_identity,
                std::slice::from_ref(&state.sink),
                Utc::now(),
            )
            .map_err(|error| {
                format!(
                    "resume stored BR-239 review occurrence {}: {error}",
                    existing.decision_identity
                )
            })?;
        reconciled_hydrations.extend(reconcile_current_decision(
            state,
            &existing.decision_identity,
        )?);
    }

    let Some(mut final_evidence) = inspect()? else {
        return Err(format!(
            "BR-239 review occurrence {} disappeared during reconciliation",
            existing.decision_identity
        ));
    };
    if final_evidence.schedule_hydration.is_none() {
        final_evidence.schedule_hydration = unique_hydrations(reconciled_hydrations)
            .into_iter()
            .find(|hydration| hydration.decision_identity == existing.decision_identity);
    }
    Ok(Some(DurableDispatchEvidence {
        decision_identity: final_evidence.decision_identity,
        state: final_evidence.state,
        schedule_hydration: final_evidence.schedule_hydration,
    }))
}

/// 2026-08-31: 复盘欠账补推 — 显式授权一个 RejectedDurable 复盘决策重试。
/// 仅 RejectedDurable 状态可授权; 授权后下一次 `resume_review_task_occurrence`
/// 会经 `resume_deliverable` 重开 attempt 并重投 sink。
pub async fn authorize_rejected_review_retry(decision_identity: String) -> Result<(), String> {
    let state = runtime_state()?;
    let coordinator = Arc::clone(&state.coordinator);
    tokio::task::spawn_blocking(move || {
        coordinator
            .authorize_rejected_retry(&decision_identity)
            .map_err(|error| {
                format!(
                    "authorize BR-239 review occurrence {} retry: {error}",
                    decision_identity
                )
            })
    })
    .await
    .map_err(|error| format!("authorize BR-239 review occurrence retry join failed: {error}"))?
}

/// 2026-08-31: 启动补推前探活 — 只有完成 startup reconciliation 后
/// `resume_review_task_occurrence` 才可用 (producer_ready 屏障)。
pub fn runtime_producer_ready() -> bool {
    runtime_state()
        .ok()
        .map(|state| state.producer_ready.load(Ordering::Acquire))
        .unwrap_or(false)
}

pub fn replay_terminal_envelope(
    coordinator: &DurableDeliveryCoordinator,
    input: &ReviewTerminalReplayInput,
    now: DateTime<Utc>,
) -> Result<TerminalReplayClassification, String> {
    let prepared = coordinator
        .prepare(&input.envelope, 1, now)
        .map_err(|_| "terminal_replay_identity_invalid".to_owned())?;
    if prepared.decision_identity != input.decision_identity {
        return Ok(TerminalReplayClassification::Failed(
            "terminal_replay_identity_invalid",
        ));
    }
    match prepared.state {
        DecisionState::Delivered => match prepared.schedule_hydration {
            Some(hydration) if hydration.hydration_state == ScheduleHydrationState::Applied => {
                Ok(TerminalReplayClassification::ExistingTerminalHydrated)
            }
            _ => Ok(TerminalReplayClassification::Failed(
                "terminal_replay_hydration_not_applied",
            )),
        },
        DecisionState::RejectedDurable | DecisionState::ManualResolvedRejected => Ok(
            TerminalReplayClassification::Failed("terminal_replay_not_delivered"),
        ),
        _ => Ok(TerminalReplayClassification::Failed(
            "terminal_replay_would_require_sink",
        )),
    }
}

fn run_audited_terminal_replay_with<Classify>(
    coordinator: &DurableDeliveryCoordinator,
    append: &dyn ImmutableAppendPort,
    input: &ReviewTerminalReplayInput,
    classify: Classify,
) -> Result<TerminalReplayEvidence, String>
where
    Classify: FnOnce(
        &DurableDeliveryCoordinator,
        &ReviewTerminalReplayInput,
        DateTime<Utc>,
    ) -> Result<TerminalReplayClassification, String>,
{
    let attempt = coordinator
        .begin_review_terminal_replay(input, Utc::now())
        .map_err(|error| format!("terminal replay begin failed: {error}"))?;
    coordinator
        .append_review_terminal_replay_audit(
            &attempt.start_audit_identity,
            &attempt.decision_identity,
            "ReviewTerminalReplayStarted",
            append,
        )
        .map_err(|error| format!("terminal replay start audit append failed: {error}"))?;
    if !coordinator
        .review_terminal_replay_audit_appended(
            &attempt.start_audit_identity,
            &attempt.decision_identity,
            "ReviewTerminalReplayStarted",
        )
        .map_err(|error| format!("terminal replay start audit verification failed: {error}"))?
    {
        return Err("terminal_replay_evidence_unavailable".to_owned());
    }

    let (state, reason_code) = match classify(coordinator, input, Utc::now()) {
        Ok(TerminalReplayClassification::ExistingTerminalHydrated) => (
            ReviewTerminalReplayCompletionState::Passed,
            "existing_terminal_hydrated",
        ),
        Ok(TerminalReplayClassification::Failed(reason_code)) => {
            (ReviewTerminalReplayCompletionState::Failed, reason_code)
        }
        Err(error) => {
            log::error!(
                "[BR-194] terminal replay classification failed after Started audit: {error}"
            );
            (
                ReviewTerminalReplayCompletionState::Failed,
                "terminal_replay_evidence_unavailable",
            )
        }
    };
    let completion = match coordinator.finish_review_terminal_replay(
        &attempt,
        state,
        reason_code,
        0,
        0,
        0,
        0,
        Utc::now(),
    ) {
        Ok(completion) => completion,
        Err(error) if state == ReviewTerminalReplayCompletionState::Passed => coordinator
            .finish_review_terminal_replay(
                &attempt,
                ReviewTerminalReplayCompletionState::Failed,
                "terminal_replay_watermark_changed",
                0,
                0,
                0,
                0,
                Utc::now(),
            )
            .map_err(|fallback_error| {
                format!(
                    "terminal replay completion failed: {error}; failed evidence append also failed: {fallback_error}"
                )
            })?,
        Err(error) => return Err(format!("terminal replay completion failed: {error}")),
    };
    coordinator
        .append_review_terminal_replay_audit(
            &completion.completion_audit_identity,
            &completion.decision_identity,
            "ReviewTerminalReplayCompleted",
            append,
        )
        .map_err(|error| format!("terminal replay completion audit append failed: {error}"))?;
    if !coordinator
        .review_terminal_replay_audit_appended(
            &completion.completion_audit_identity,
            &completion.decision_identity,
            "ReviewTerminalReplayCompleted",
        )
        .map_err(|error| format!("terminal replay completion audit verification failed: {error}"))?
    {
        return Err("terminal_replay_evidence_unavailable".to_owned());
    }
    if completion.state != ReviewTerminalReplayCompletionState::Passed {
        return Err(completion.reason_code);
    }
    Ok(TerminalReplayEvidence {
        attempt_identity: attempt.attempt_identity,
        decision_identity: attempt.decision_identity,
        replay_ordinal: attempt.replay_ordinal,
    })
}

pub fn run_production_audited_terminal_replay(
    business_date: NaiveDate,
    task: crate::review_batch::ReviewTask,
) -> Result<TerminalReplayEvidence, String> {
    let _fixed_authority_manifest = BR194_REPLAY_AUTHORITY_MANIFEST_V1;
    if !matches!(
        task,
        crate::review_batch::ReviewTask::R04 | crate::review_batch::ReviewTask::R09
    ) {
        return Err("terminal_replay_identity_invalid".to_owned());
    }
    if stock_analysis::risk::env_guard::current_env()
        != stock_analysis::risk::env_guard::TradingEnv::Prod
    {
        return Err("terminal_replay_identity_invalid".to_owned());
    }
    let task_identity = crate::review_batch::review_task_identity(business_date, task);
    let coordinator = DurableDeliveryCoordinator::open_existing_monitor_schema9(
        CoordinatorConfig::production(owner_instance_identity()),
    )
    .map_err(|error| format!("terminal replay coordinator open failed: {error}"))?;
    let append = DurableDeliveryImmutableAppend::for_production()
        .map_err(|error| format!("terminal replay audit binding failed: {error}"))?;
    let input = coordinator
        .load_exact_terminal_replay_input(
            &business_date.format("%Y-%m-%d").to_string(),
            task.label(),
            &task_identity,
        )
        .map_err(|error| format!("terminal replay input rejected: {error}"))?;
    run_audited_terminal_replay_with(&coordinator, &append, &input, replay_terminal_envelope)
}

#[cfg(not(test))]
fn runtime_state() -> Result<Arc<RuntimeState>, String> {
    let namespace = resolve_runtime_namespace()?;
    let state = runtime_from_cache(&RUNTIME, namespace.clone(), build_runtime_state)?;
    ensure_runtime_state_namespace(state, &namespace)
}

#[cfg(test)]
fn runtime_state() -> Result<Arc<RuntimeState>, String> {
    let namespace = resolve_runtime_namespace()?;
    let test_code = match &namespace {
        RuntimeNamespace::Production => {
            return Err("BR-192 monitor unit tests cannot open the production runtime".to_owned());
        }
        RuntimeNamespace::Test { test_code } => test_code.clone(),
    };
    let mut runtimes = TEST_RUNTIMES
        .get_or_init(|| Mutex::new(std::collections::BTreeMap::new()))
        .lock()
        .map_err(|_| "BR-192 test runtime registry mutex poisoned".to_owned())?;
    if let Some(existing) = runtimes.get(&test_code) {
        let state = existing.as_ref().map(Arc::clone).map_err(Clone::clone)?;
        return ensure_runtime_state_namespace(state, &namespace);
    }
    let built = build_runtime_state(&namespace);
    runtimes.insert(test_code, built.clone());
    built
}

fn runtime_from_cache<T>(
    cache: &OnceLock<RuntimeCacheEntry<T>>,
    requested_namespace: RuntimeNamespace,
    build: impl FnOnce(&RuntimeNamespace) -> Result<Arc<T>, String>,
) -> Result<Arc<T>, String> {
    let entry = cache.get_or_init(|| RuntimeCacheEntry {
        namespace: requested_namespace.clone(),
        state: build(&requested_namespace),
    });
    if entry.namespace != requested_namespace {
        return Err(format!(
            "BR-192 durable runtime namespace mismatch: bound={} requested={}",
            entry.namespace.label(),
            requested_namespace.label()
        ));
    }
    entry.state.as_ref().map(Arc::clone).map_err(Clone::clone)
}

fn ensure_runtime_state_namespace(
    state: Arc<RuntimeState>,
    requested_namespace: &RuntimeNamespace,
) -> Result<Arc<RuntimeState>, String> {
    if &state.namespace != requested_namespace {
        return Err(format!(
            "BR-192 durable runtime state namespace mismatch: bound={} requested={}",
            state.namespace.label(),
            requested_namespace.label()
        ));
    }
    Ok(state)
}

fn build_runtime_state(namespace: &RuntimeNamespace) -> Result<Arc<RuntimeState>, String> {
    let owner_identity = owner_instance_identity();
    let (config, append) = match namespace {
        RuntimeNamespace::Production => (
            CoordinatorConfig::production(owner_identity),
            DurableDeliveryImmutableAppend::for_production().map_err(|error| {
                format!(
                    "bind durable delivery immutable append namespace={}: {error}",
                    namespace.label()
                )
            })?,
        ),
        RuntimeNamespace::Test { test_code } => {
            log::info!("[DurableDelivery][BR-192] test namespace bound code={test_code}");
            (
                CoordinatorConfig::test(
                    std::path::PathBuf::from("data/test")
                        .join(test_code)
                        .join("durable_delivery.sqlite3"),
                    test_code.clone(),
                    owner_identity,
                ),
                DurableDeliveryImmutableAppend::for_test_code(test_code).map_err(|error| {
                    format!(
                        "bind durable delivery immutable append namespace={}: {error}",
                        namespace.label()
                    )
                })?,
            )
        }
    };
    let sink = MagiclawAuthoritativeSink::bind(namespace.clone())?;
    let coordinator = match namespace {
        RuntimeNamespace::Production => {
            DurableDeliveryCoordinator::open_existing_monitor_schema9(config)
        }
        RuntimeNamespace::Test { .. } => DurableDeliveryCoordinator::open(config),
    }
    .map_err(|error| format!("open durable delivery coordinator: {error}"))?;
    Ok(Arc::new(RuntimeState {
        namespace: namespace.clone(),
        coordinator: Arc::new(coordinator),
        append: Arc::new(append),
        sink: Arc::new(sink),
        counted_delivery_critical_section: Mutex::new(()),
        producer_ready: AtomicBool::new(false),
        schedule_hydrations: Mutex::new(Vec::new()),
        queued_schedule_hydration_ids: Mutex::new(std::collections::BTreeSet::new()),
    }))
}

fn resolve_test_code(test_code_override: Option<&str>) -> Result<String, String> {
    let test_code = test_code_override
        .map(str::to_owned)
        .or_else(|| std::env::var("DURABLE_DELIVERY_TEST_CODE").ok())
        .ok_or_else(|| {
            "BR-192 test runtime requires explicit DURABLE_DELIVERY_TEST_CODE".to_owned()
        })?;
    validate_test_code(&test_code)?;
    Ok(test_code)
}

fn validate_test_code(test_code: &str) -> Result<(), String> {
    if !test_code.starts_with("TEST_CODE")
        || !test_code
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
    {
        return Err(
            "DURABLE_DELIVERY_TEST_CODE must start with TEST_CODE and be path-safe".to_owned(),
        );
    }
    Ok(())
}

/// A `Uncertain` cooldown head denies every new decision for its kind/scope
/// (prepare admits only `Accepted` / `Released`), and the only release path is a
/// human `resolve_uncertain`. `Uncertain` means "this one card's result is
/// unknown", not "this push line is dead forever", so an aged uncertain review is
/// resolved here as `Rejected`: the old card is superseded and the head is
/// released. Rejected never resends, so the worst case is dropping one long-stale
/// card instead of losing every future card of that kind.
///
/// 2026-11-26: one `feishu_message_result_unconfirmed` froze
/// `IntradayMarket`/`GLOBAL` until 2026-12-13 — 11 trading days, zero deliveries,
/// no alert beyond an unreadable decision_identity list.
const AUTO_RESOLVE_UNCERTAIN_AFTER_HOURS: i64 = 24;

struct StartupUncertainReport {
    resolved: usize,
    resolve_failed: usize,
    blocked_heads: Vec<String>,
}

/// Resolve aged uncertain reviews and report cooldown heads that still deny
/// admission. Never fails startup: a stuck push line must not also stop the
/// process from running everything else.
fn startup_uncertain_report(state: &RuntimeState) -> Result<StartupUncertainReport, String> {
    if !matches!(state.namespace, RuntimeNamespace::Production) {
        return Ok(StartupUncertainReport {
            resolved: 0,
            resolve_failed: 0,
            blocked_heads: Vec::new(),
        });
    }
    let ledger = std::path::PathBuf::from("data/durable_delivery.sqlite3");
    let now = Utc::now();
    let cutoff = (now - chrono::Duration::hours(AUTO_RESOLVE_UNCERTAIN_AFTER_HOURS))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

    let connection =
        rusqlite::Connection::open_with_flags(&ledger, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| format!("open {} read-only failed: {error}", ledger.display()))?;

    let aged: Vec<(String, String, String)> = {
        let mut statement = connection
            .prepare(
                "SELECT decision_identity, push_kind, scope_key
                 FROM delivery_decisions
                 WHERE state='UncertainManualReview' AND updated_at <= ?1
                 ORDER BY business_date, push_kind, scope_key",
            )
            .map_err(|error| format!("prepare aged uncertain query failed: {error}"))?;
        let rows = statement
            .query_map([&cutoff], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(|error| format!("query aged uncertain failed: {error}"))?;
        rows.collect::<Result<_, _>>()
            .map_err(|error| format!("read aged uncertain row failed: {error}"))?
    };

    let blocked_heads: Vec<String> = {
        let mut statement = connection
            .prepare(
                "SELECT push_kind, scope_key FROM cooldown_heads
                 WHERE state='Uncertain' ORDER BY push_kind, scope_key",
            )
            .map_err(|error| format!("prepare blocked cooldown query failed: {error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok(format!(
                    "{}/{}",
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?
                ))
            })
            .map_err(|error| format!("query blocked cooldown failed: {error}"))?;
        rows.collect::<Result<_, _>>()
            .map_err(|error| format!("read blocked cooldown row failed: {error}"))?
    };
    drop(connection);

    let mut resolved = 0usize;
    let mut resolve_failed = 0usize;
    for (decision_identity, push_kind, scope_key) in &aged {
        let command = ManualResolutionCommand {
            decision_identity: decision_identity.clone(),
            disposition: ManualDisposition::Rejected,
            operator_identity: "monitor-startup-aged-uncertain".to_owned(),
            reason: "aged uncertain delivery superseded; release cooldown head for fresh admission"
                .to_owned(),
            external_evidence: b"aged-uncertain-auto-resolution-v1".to_vec(),
            resolved_at: now,
        };
        match state.coordinator.resolve_uncertain(&command, state.append.as_ref()) {
            Ok(_) => resolved += 1,
            Err(error) => {
                resolve_failed += 1;
                let short = decision_identity.get(..16).unwrap_or(decision_identity);
                log::warn!(
                    "[DurableDelivery][BR-192] aged uncertain {push_kind}/{scope_key} {short} not resolved: {error}"
                );
            }
        }
    }

    Ok(StartupUncertainReport {
        resolved,
        resolve_failed,
        blocked_heads,
    })
}

fn reconcile_startup_blocking(state: &RuntimeState) -> Result<StartupReconcileEvidence, String> {
    let mut progress_count = 0usize;
    let mut resumed_sink_calls = 0usize;
    let mut hydrations = Vec::new();
    let mut foreign_attempts = std::collections::BTreeSet::new();
    let mut manual_reviews = std::collections::BTreeSet::new();
    let mut resumed_decisions = std::collections::BTreeSet::new();

    for _ in 0..100 {
        let summary = state
            .coordinator
            .reconcile_all_pending(state.append.as_ref(), Utc::now())
            .map_err(|error| format!("all-date local reconcile failed: {error}"))?;
        progress_count += summary.progress_count;
        hydrations.extend(summary.schedule_hydrations);
        if !summary.locally_pending_decisions.is_empty() {
            return Err(format!(
                "local pending decisions remain after reconcile: {:?}",
                summary.locally_pending_decisions
            ));
        }
        foreign_attempts.extend(summary.non_progressable_foreign_attempts);
        manual_reviews.extend(summary.non_progressable_manual_reviews);
        if summary.deliverable_decisions.is_empty() {
            let hydrations = unique_pending_hydrations(hydrations);
            queue_hydrations(state, &hydrations)?;
            return Ok(StartupReconcileEvidence {
                progress_count,
                resumed_sink_calls,
                non_progressable_foreign_attempts: foreign_attempts.into_iter().collect(),
                non_progressable_manual_reviews: manual_reviews.into_iter().collect(),
                schedule_hydrations: hydrations,
            });
        }

        for identity in summary.deliverable_decisions {
            if !resumed_decisions.insert(identity.clone()) {
                return Err(format!(
                    "stored decision {identity} remained deliverable after one startup resume; \
                     producers stay frozen to avoid a retry loop"
                ));
            }
            if let Some(calls) = p05_unit::resume_owned_p05_at_startup(state, &identity)? {
                resumed_sink_calls += calls;
                continue;
            }
            let outcome = state
                .coordinator
                .resume_deliverable(&identity, std::slice::from_ref(&state.sink), Utc::now())
                .map_err(|error| format!("resume stored decision {identity}: {error}"))?;
            resumed_sink_calls += outcome.sink_calls;
        }
    }
    Err("startup reconcile exceeded 100 fixed-point iterations".to_owned())
}

fn deliver_envelope_blocking(
    state: &RuntimeState,
    envelope: DeliveryEnvelope,
) -> Result<DurableDispatchEvidence, String> {
    deliver_envelope_blocking_with_p01_origin(state, envelope, None)
}

fn deliver_envelope_blocking_with_p01_origin(
    state: &RuntimeState,
    envelope: DeliveryEnvelope,
    origin: Option<P01OriginProducer>,
) -> Result<DurableDispatchEvidence, String> {
    // BR-239: coordinator reconciliation consumes one process-global immutable
    // audit outbox. Keep the complete durable transition atomic within this
    // monitor while leaving provider/source acquisition outside this function.
    let _critical_section = state
        .counted_delivery_critical_section
        .lock()
        .map_err(|_| "BR-239 counted delivery critical-section mutex poisoned".to_owned())?;

    if origin.is_some()
        && (envelope.push_kind != DurablePushKind::PreopenNewsHot
            || envelope.sub_kind != DeliverySubKind::None)
    {
        return Err("P01 origin cannot prepare another durable kind".to_owned());
    }

    // DataMode cards are periodic observations of one status fact. Once the
    // first card owns a v2 occurrence, later ticks (and a restarted process)
    // must advance that frozen envelope instead of admitting newly rendered
    // HH:MM/banner bytes as another physical-send decision.
    if envelope.push_kind == DurablePushKind::DataMode
        && envelope
            .schedule_occurrence_identity
            .starts_with("data-mode-v2:")
    {
        let existing = state
            .coordinator
            .inspect_exact_occurrence_owner(
                &envelope.business_date,
                envelope.push_kind,
                envelope.sub_kind,
                &envelope.scope_key,
                &envelope.schedule_occurrence_identity,
            )
            .map_err(|error| format!("inspect frozen DataMode occurrence: {error}"))?;
        if let Some(owner) = existing {
            return advance_prepared_envelope(state, owner.envelope);
        }
    }

    let decision_identity = envelope.decision_identity.clone();
    // Correlation storage belongs to the frozen platform migration. Retained
    // production P01 still uses its original envelope and counted authority.
    let origin = if state.namespace == RuntimeNamespace::Production {
        None
    } else {
        origin
    };
    let preparation = match origin {
        Some(producer) => state
            .coordinator
            .prepare_p01_origin(&envelope, 1, Utc::now(), producer),
        None => state.coordinator.prepare(&envelope, 1, Utc::now()),
    };
    preparation
        .map_err(|error| format!("prepare counted decision {decision_identity}: {error}"))?;
    advance_prepared_envelope(state, envelope)
}

fn advance_prepared_envelope(
    state: &RuntimeState,
    envelope: DeliveryEnvelope,
) -> Result<DurableDispatchEvidence, String> {
    let resume_identity = envelope.decision_identity.clone();
    let news_ai = envelope.push_kind == DurablePushKind::NewsAiAnalysis;
    advance_prepared_envelope_with_resume(state, envelope, move |prepared_state| {
        if prepared_state == DecisionState::Reserved
            || (news_ai && prepared_state == DecisionState::RejectedDurable)
        {
            state
                .coordinator
                .resume_deliverable(
                    &resume_identity,
                    std::slice::from_ref(&state.sink),
                    Utc::now(),
                )
                .map(Some)
                .map_err(|error| format!("deliver counted decision {resume_identity}: {error}"))
        } else {
            Ok(None)
        }
    })
    .map(|(evidence, _)| evidence)
}

/// Keep one physical consumer and its local audit/hydration/terminal behavior.
/// A contextual owner can supply its private verified resume without a second
/// generic prepare. The returned count is the actual original resume result.
fn advance_prepared_envelope_with_resume(
    state: &RuntimeState,
    envelope: DeliveryEnvelope,
    resume: impl FnOnce(
        DecisionState,
    ) -> Result<Option<stock_analysis::durable_delivery::ResumeOutcome>, String>,
) -> Result<(DurableDispatchEvidence, usize), String> {
    let decision_identity = envelope.decision_identity.clone();
    let mut reconciled_hydrations = reconcile_current_decision(state, &decision_identity)?;

    let prepared_state = state
        .coordinator
        .decision_state(&decision_identity)
        .map_err(|error| format!("read prepared decision {decision_identity}: {error}"))?;
    let sink_calls = if let Some(outcome) = resume(prepared_state)? {
        reconciled_hydrations.extend(reconcile_current_decision(state, &decision_identity)?);
        outcome.sink_calls
    } else {
        0
    };

    let final_state = state
        .coordinator
        .decision_state(&decision_identity)
        .map_err(|error| format!("read final decision {decision_identity}: {error}"))?;
    let reconciled_hydrations = unique_hydrations(reconciled_hydrations);
    let schedule_hydration = reconciled_hydrations
        .iter()
        .find(|hydration| hydration.decision_identity == decision_identity)
        .cloned();
    queue_hydrations(state, &reconciled_hydrations)?;
    observe_terminal(&envelope, final_state);
    Ok((
        DurableDispatchEvidence {
            decision_identity,
            state: final_state,
            schedule_hydration,
        },
        sink_calls,
    ))
}

fn reconcile_current_decision(
    state: &RuntimeState,
    decision_identity: &str,
) -> Result<Vec<ScheduleHydration>, String> {
    reconcile_pending_with_context(state, &format!("decision {decision_identity}"))
}

fn reconcile_pending_with_context(
    state: &RuntimeState,
    context: &str,
) -> Result<Vec<ScheduleHydration>, String> {
    let mut hydrations = Vec::new();
    for _ in 0..20 {
        let summary = state
            .coordinator
            .reconcile_all_pending(state.append.as_ref(), Utc::now())
            .map_err(|error| format!("reconcile {context}: {error}"))?;
        hydrations.extend(summary.schedule_hydrations);
        if summary.progress_count == 0 {
            return Ok(hydrations);
        }
    }
    Err(format!("{context} exceeded 20 local reconcile iterations"))
}

fn envelope_from_binding(
    binding: CountedDeliveryBinding,
    kind: PushKind,
    text: &str,
    requested_sub_kind: Option<DailyReportSubKind>,
) -> Result<DeliveryEnvelope, String> {
    match kind {
        PushKind::ReviewLhb => binding
            .validate_r04_source_only_text(text)
            .map_err(str::to_owned)?,
        PushKind::EventCalendar => binding
            .validate_r08_public_source_only_text(text)
            .map_err(str::to_owned)?,
        PushKind::PreopenNewsHot => binding.validate_p01_text(text).map_err(str::to_owned)?,
        _ => {}
    }
    let (push_kind, sub_kind) =
        durable_kind_and_sub_kind_with_override(kind, requested_sub_kind)
            .ok_or_else(|| format!("PushKind::{kind:?} is not in the counted catalog"))?;
    let scope_key = match binding.scope() {
        CountedDeliveryScope::Global => "GLOBAL".to_owned(),
        CountedDeliveryScope::Ticket { instrument } => canonical_ticket_scope(instrument),
    };
    let envelope = DeliveryEnvelope::new(
        binding.business_date().format("%Y-%m-%d").to_string(),
        push_kind,
        sub_kind,
        scope_key,
        binding.schedule_occurrence_identity().to_owned(),
        binding.source_evidence_fingerprint().to_owned(),
        binding.source_binding_canonical().to_vec(),
        binding.delivery_subject_hash().to_owned(),
        text.as_bytes().to_vec(),
        binding.retry_authorized(),
        binding.task_binding().cloned(),
    )
    .map_err(|error| error.to_string())?;
    match binding.origin() {
        CountedDeliveryOrigin::InternalDurable => Ok(envelope),
        CountedDeliveryOrigin::Provider {
            observed_at,
            as_of,
            ordered_batch_ids,
        } => envelope
            .with_provider_evidence(
                observed_at.as_ref().map(|value| value.to_rfc3339()),
                as_of
                    .as_ref()
                    .map(|value| value.format("%Y-%m-%d").to_string()),
                ordered_batch_ids.clone(),
            )
            .map_err(|error| error.to_string()),
    }
}

fn canonical_ticket_scope(instrument: &InstrumentId) -> String {
    let exchange = match instrument.exchange() {
        Exchange::Shanghai => "SHANGHAI",
        Exchange::Shenzhen => "SHENZHEN",
        Exchange::Beijing => "BEIJING",
    };
    let asset_class = match instrument.asset_class() {
        AssetClass::Equity => "EQUITY",
        AssetClass::Index => "INDEX",
        AssetClass::Fund => "FUND",
        AssetClass::Bond => "BOND",
        AssetClass::Option => "OPTION",
    };
    format!("{exchange}:{asset_class}:{}", instrument.code())
}

fn durable_kind_and_sub_kind(kind: PushKind) -> Option<(DurablePushKind, DeliverySubKind)> {
    durable_kind_and_sub_kind_with_override(kind, None)
}

fn durable_kind_and_sub_kind_with_override(
    kind: PushKind,
    requested_sub_kind: Option<DailyReportSubKind>,
) -> Option<(DurablePushKind, DeliverySubKind)> {
    use DurablePushKind as D;
    use PushKind as K;
    let mapped = match kind {
        K::HoldingPlan => (D::HoldingPlan, DeliverySubKind::None),
        K::HoldingEvent => (D::HoldingEvent, DeliverySubKind::None),
        K::T0Advice => (D::T0Advice, DeliverySubKind::None),
        K::CandidateTriggered => (D::CandidateTriggered, DeliverySubKind::None),
        K::PreopenNewsHot => (D::PreopenNewsHot, DeliverySubKind::None),
        K::CloseCall => (D::CloseCall, DeliverySubKind::None),
        K::ForbiddenOps => (D::ForbiddenOps, DeliverySubKind::None),
        // 2026-09-19: T-16 ST 涨跌幅变更提醒升级 counted (MU-st-price 接线)。
        K::StPriceLimitChanged => (D::StPriceLimitChanged, DeliverySubKind::None),
        // 2026-09-20: A-12 归因日推升级 counted (MU-attribution-daily 接线)。
        K::AttributionDaily => (D::AttributionDaily, DeliverySubKind::None),
        // 2026-09-20: G5b 深链归因升级 counted (MU-g5b-attribution 接线)。
        K::G5bAttribution => (D::G5bAttribution, DeliverySubKind::None),
        // 2026-09-20: I-01 盘中轮动升级 counted (MU-intraday-market 接线)。
        K::IntradayMarket => (D::IntradayMarket, DeliverySubKind::None),
        // 2026-09-20: I-02 新闻催化映射升级 counted (MU-news-catalyst 接线)。
        K::NewsCatalyst => (D::NewsCatalyst, DeliverySubKind::None),
        // 2026-09-20: BR-033 大宗盘中确认升级 counted (MU-block-confirm 接线)。
        K::BlockTradeIntradayConfirm => (D::BlockTradeIntradayConfirm, DeliverySubKind::None),
        // 2026-09-20: A-11 IPO 阶段催化升级 counted (MU-ipo-catalyst 接线)。
        K::IpoCatalyst => (D::IpoCatalyst, DeliverySubKind::None),
        // 2026-09-20: 快照过期提醒升级 counted (MU-snapshot-stale 接线)。
        K::SnapshotStale => (D::SnapshotStale, DeliverySubKind::None),
        // 2026-09-20: 涨停板板数榜升级 counted (MU-limit-boards 接线)。
        K::LimitBoards => (D::LimitBoards, DeliverySubKind::None),
        // 2026-09-20: 数据模式变化卡升级 counted (MU-data-mode 接线)。
        K::DataMode => (D::DataMode, DeliverySubKind::None),
        // 2026-09-20: 竞价重推升级 counted (MU-auction-candidates 接线)。
        K::AuctionRepush => (D::AuctionRepush, DeliverySubKind::None),
        // 2026-09-20: 候选失效升级 counted (MU-auction-candidates 接线)。
        K::CandidateInvalidated => (D::CandidateInvalidated, DeliverySubKind::None),
        // 2026-09-20: 公告源事实升级 counted (MU-announcement 接线)。
        K::Announcement => (D::Announcement, DeliverySubKind::None),
        // 2026-09-20: 分析师上调升级 counted (MU-analyst 接线)。
        K::AnalystUpgrade => (D::AnalystUpgrade, DeliverySubKind::None),
        // 2026-09-20: 新闻到灵感升级 counted (MU-d01 接线)。
        K::NewsToIdea => (D::NewsToIdea, DeliverySubKind::None),
        // 2026-09-20: 竞价热点量能升级 counted (MU-auction-volume 接线)。
        K::AuctionVolume => (D::AuctionVolume, DeliverySubKind::None),
        // 2026-09-20: 盘中涨停扩散升级 counted (MU-industry-chain-intraday 接线)。
        K::IndustryChainIntraday => (D::IndustryChainIntraday, DeliverySubKind::None),
        // 2026-09-20: 新闻聚合升级 counted (MU-news-flash-aggregate 接线)。
        K::NewsFlashAggregated => (D::NewsFlashAggregated, DeliverySubKind::None),
        // 2026-09-20: 虚拟盘卖出升级 counted (MU-paper-sell 接线)。
        K::PaperSell => (D::PaperSell, DeliverySubKind::None),
        // 2026-09-20: 实盘异常告警升级 counted (MU-market-action-alert 接线)。
        K::MarketActionAlert => (D::MarketActionAlert, DeliverySubKind::None),
        // 2026-09-20: 账户模式卡升级 counted (MU-account-mode 接线)。
        K::AccountMode => (D::AccountMode, DeliverySubKind::None),
        // 2026-09-20: 候选台升级 counted (MU-auction-candidates 接线)。
        K::CandidateBoard => (D::CandidateBoard, DeliverySubKind::None),
        // 2026-09-22: NewsAI 分析卡接入 counted 准入层 (独立 kind, 无子段)。
        K::NewsAiAnalysis => (D::NewsAiAnalysis, DeliverySubKind::None),
        K::PaperTrade => (D::PaperTrade, DeliverySubKind::None),
        K::ReviewMarket => (D::ReviewMarket, DeliverySubKind::None),
        K::ReviewLhb => (D::ReviewLhb, DeliverySubKind::None),
        K::ReviewSignal => (D::ReviewSignal, DeliverySubKind::None),
        K::ReviewFailure => (D::ReviewFailure, DeliverySubKind::None),
        K::TomorrowWatch => (D::TomorrowWatch, DeliverySubKind::None),
        K::EventCalendar => (D::EventCalendar, DeliverySubKind::None),
        K::ReviewProviderTopN => (D::ReviewProviderTopN, DeliverySubKind::None),
        // 2026-08-07 用户决策: I-09 板块 TOP / I-09A 量价反向升级 counted
        // (板块级全局事件, scope=Global, origin=InternalDurable)。
        K::SectorTop => (D::SectorTop, DeliverySubKind::None),
        K::SectorAnomaly => (D::SectorAnomaly, DeliverySubKind::None),
        // 2026-08-12: 复盘批量 R-03/R-11/R-12/R-13/A-10 升级 counted —
        // 修复重启后错过补偿整批重跑导致 5 路重复推送 (R-13 首推验证时暴露)。
        K::IndustryChain => (D::IndustryChain, DeliverySubKind::None),
        K::PositionReview => (D::PositionReview, DeliverySubKind::None),
        K::ReviewBacktest => (D::ReviewBacktest, DeliverySubKind::None),
        K::WatchlistTracking => (D::WatchlistTracking, DeliverySubKind::None),
        K::CatalystReview => (D::CatalystReview, DeliverySubKind::None),
        K::FactorIC => (D::DailyReport, DeliverySubKind::FactorIC),
        K::SectorTier => (D::DailyReport, DeliverySubKind::SectorTier),
        K::CapitalVerify => (D::DailyReport, DeliverySubKind::CapitalVerify),
        K::DailyReport => (
            D::DailyReport,
            match requested_sub_kind {
                Some(DailyReportSubKind::FactorIC) => DeliverySubKind::FactorIC,
                Some(DailyReportSubKind::SectorTier) => DeliverySubKind::SectorTier,
                Some(DailyReportSubKind::CapitalVerify) => DeliverySubKind::CapitalVerify,
                None => DeliverySubKind::None,
            },
        ),
        _ => return None,
    };
    Some(mapped)
}

fn owner_instance_identity() -> String {
    let now = Utc::now().timestamp_nanos_opt().unwrap_or_default();
    owner_instance_identity_at(now)
}

static OWNER_INSTANCE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn owner_instance_identity_at(now: i64) -> String {
    // Wall-clock timestamps may repeat across concurrent owners. The opaque
    // identity also binds a process-local sequence so those owners never
    // compete for the same deterministic capability marker due to clock reuse.
    let sequence = OWNER_INSTANCE_SEQUENCE
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.checked_add(1)
        })
        .expect("monitor owner instance sequence exhausted");
    sha256_hex(format!("{}:{now}:{sequence}", std::process::id()).as_bytes())
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .chars()
            .all(|character| character.is_ascii_digit() || ('a'..='f').contains(&character))
}

fn pending_hydrations(state: &RuntimeState) -> Result<Vec<ScheduleHydration>, String> {
    let hydrations = state
        .schedule_hydrations
        .lock()
        .map_err(|_| "schedule hydration mutex poisoned".to_owned())?;
    Ok(hydrations.clone())
}

fn unique_hydrations(hydrations: Vec<ScheduleHydration>) -> Vec<ScheduleHydration> {
    let mut unique = std::collections::BTreeMap::new();
    for hydration in hydrations {
        unique.insert(hydration.transition_identity.clone(), hydration);
    }
    unique.into_values().collect()
}

fn unique_pending_hydrations(hydrations: Vec<ScheduleHydration>) -> Vec<ScheduleHydration> {
    unique_hydrations(hydrations)
        .into_iter()
        .filter(|hydration| hydration.hydration_state == ScheduleHydrationState::Pending)
        .collect()
}

fn queue_hydrations(state: &RuntimeState, hydrations: &[ScheduleHydration]) -> Result<(), String> {
    let mut queued_ids = state
        .queued_schedule_hydration_ids
        .lock()
        .map_err(|_| "schedule hydration identity mutex poisoned".to_owned())?;
    let mut queue = state
        .schedule_hydrations
        .lock()
        .map_err(|_| "schedule hydration mutex poisoned".to_owned())?;
    for hydration in hydrations {
        if hydration.hydration_state != ScheduleHydrationState::Pending {
            continue;
        }
        if queued_ids.insert(hydration.transition_identity.clone()) {
            queue.push(hydration.clone());
        }
    }
    Ok(())
}

fn acknowledge_schedule_hydrations_blocking(
    state: &RuntimeState,
    transition_identities: &std::collections::BTreeSet<String>,
    acknowledged_at: DateTime<Utc>,
) -> Result<(), String> {
    let requested = {
        let hydrations = state
            .schedule_hydrations
            .lock()
            .map_err(|_| "schedule hydration mutex poisoned".to_owned())?;
        let by_identity = hydrations
            .iter()
            .map(|hydration| (hydration.transition_identity.as_str(), hydration.clone()))
            .collect::<std::collections::BTreeMap<_, _>>();
        let missing = transition_identities
            .iter()
            .filter(|identity| !by_identity.contains_key(identity.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(format!(
                "BR-192 schedule hydration acknowledgement references unqueued transitions: {missing:?}"
            ));
        }
        transition_identities
            .iter()
            .map(|identity| {
                by_identity
                    .get(identity.as_str())
                    .expect("requested hydration was checked above")
                    .clone()
            })
            .collect::<Vec<_>>()
    };

    for hydration in &requested {
        state
            .coordinator
            .persist_schedule_hydration_applied(
                &hydration.transition_identity,
                &hydration.transition_sha256,
                state.append.as_ref(),
                acknowledged_at,
            )
            .map_err(|error| {
                format!(
                    "persist BR-192 schedule hydration {}: {error}",
                    hydration.transition_identity
                )
            })?;
    }

    let mut hydrations = state
        .schedule_hydrations
        .lock()
        .map_err(|_| "schedule hydration mutex poisoned".to_owned())?;
    hydrations.retain(|hydration| {
        !transition_identities.contains(hydration.transition_identity.as_str())
    });
    Ok(())
}

fn outcome_from_state(state: DecisionState) -> PushOutcome {
    match state {
        DecisionState::Delivered => PushOutcome::Pushed,
        DecisionState::RejectedDurable | DecisionState::ManualResolvedRejected => {
            PushOutcome::Denied(format!("durable delivery terminal state={state}"))
        }
        DecisionState::UncertainManualReview => PushOutcome::SinkError(
            "authoritative sink result is uncertain; manual review required".to_owned(),
        ),
        other => PushOutcome::SinkError(format!(
            "durable delivery is not terminal and will not be resent: state={other}"
        )),
    }
}

fn observe_terminal(envelope: &DeliveryEnvelope, state: DecisionState) {
    log::info!(
        "[DurableDelivery][BR-192] observer decision={} kind={} state={} bytes={}",
        envelope.decision_identity,
        envelope.push_kind,
        state,
        envelope.rendered_content.len()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    type R04JsonMutation = (&'static str, Box<dyn Fn(&mut serde_json::Value)>);

    struct ReplayAttemptAuditJoin {
        attempt_decision_identity: String,
        outbox_decision_identity: String,
        outbox_attempt_identity: Option<String>,
        audit_kind: String,
        start_canonical: Vec<u8>,
        audit_canonical: Vec<u8>,
        start_sha256: String,
        audit_sha256: String,
    }

    fn register_replay_sha256(connection: &rusqlite::Connection) {
        connection
            .create_scalar_function(
                "sha256_hex",
                1,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8
                    | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
                |context| {
                    let canonical = context.get_raw(0).as_blob()?;
                    Ok(hex::encode(Sha256::digest(canonical)))
                },
            )
            .expect("register TEST_CODE replay sha256 authority");
    }

    pub(super) struct TestNamespaceDir {
        root: std::path::PathBuf,
        retained: std::fs::File,
        device: u64,
        inode: u64,
    }

    impl TestNamespaceDir {
        pub(super) fn new(test_code: &str) -> Self {
            use std::os::unix::fs::MetadataExt;
            assert!(
                test_code.starts_with("TEST_CODE")
                    && test_code
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')),
                "test namespace must be one TEST_CODE component"
            );
            let test_parent = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("data/test");
            std::fs::create_dir_all(&test_parent).expect("create TEST_CODE parent");
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("data/test")
                .join(test_code);
            std::fs::create_dir(&root).expect("create fresh exact TEST_CODE namespace");
            let retained = std::fs::File::open(&root).expect("retain TEST_CODE namespace inode");
            let metadata = retained
                .metadata()
                .expect("inspect retained TEST_CODE inode");
            Self {
                root,
                retained,
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        }

        pub(super) fn path(&self) -> &std::path::Path {
            &self.root
        }
    }

    impl Drop for TestNamespaceDir {
        fn drop(&mut self) {
            use std::os::unix::fs::MetadataExt;
            let retained = self
                .retained
                .metadata()
                .expect("inspect retained TEST_CODE inode before cleanup");
            let current = std::fs::symlink_metadata(&self.root)
                .expect("TEST_CODE namespace must still exist before cleanup");
            assert!(
                current.file_type().is_dir()
                    && current.dev() == self.device
                    && current.ino() == self.inode
                    && retained.dev() == self.device
                    && retained.ino() == self.inode,
                "refuse to remove a replaced TEST_CODE namespace"
            );
            std::fs::remove_dir_all(&self.root).expect("remove retained exact TEST_CODE namespace");
        }
    }

    struct AcceptingHydrationTestSink;

    struct FirstCallBlockingSink {
        calls: std::sync::atomic::AtomicUsize,
        first_entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        second_entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release_first: (Mutex<bool>, std::sync::Condvar),
    }

    impl FirstCallBlockingSink {
        fn new() -> (
            Arc<Self>,
            std::sync::mpsc::Receiver<()>,
            std::sync::mpsc::Receiver<()>,
        ) {
            let (first_sender, first_receiver) = std::sync::mpsc::channel();
            let (second_sender, second_receiver) = std::sync::mpsc::channel();
            (
                Arc::new(Self {
                    calls: std::sync::atomic::AtomicUsize::new(0),
                    first_entered: Mutex::new(Some(first_sender)),
                    second_entered: Mutex::new(Some(second_sender)),
                    release_first: (Mutex::new(false), std::sync::Condvar::new()),
                }),
                first_receiver,
                second_receiver,
            )
        }

        fn release_first(&self) {
            let (released, signal) = &self.release_first;
            *released.lock().expect("release mutex") = true;
            signal.notify_all();
        }
    }

    impl AuthoritativeSinkPort for FirstCallBlockingSink {
        fn sink_identity(&self) -> &str {
            "TEST_CODE_BR239_SERIAL_SINK"
        }

        fn deliver(&self, _request: &AuthoritativeDeliveryRequest) -> AuthoritativeSinkResult {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                if let Some(sender) = self.first_entered.lock().expect("first sender").take() {
                    sender.send(()).expect("signal first sink entry");
                }
                let (released, signal) = &self.release_first;
                let mut released = released.lock().expect("release mutex");
                while !*released {
                    released = signal.wait(released).expect("release wait");
                }
            } else if let Some(sender) = self.second_entered.lock().expect("second sender").take() {
                sender.send(()).expect("signal second sink entry");
            }
            AuthoritativeSinkResult::Accepted(stock_analysis::durable_delivery::TypedReceipt {
                channel: "TEST_CODE_CHANNEL".to_owned(),
                provider: "TEST_CODE_PROVIDER".to_owned(),
                message_id: format!("TEST_CODE_MESSAGE_{call}"),
                platform_message_id: Some(format!("TEST_CODE_PLATFORM_MESSAGE_{call}")),
                accepted_at: Utc::now(),
                latency_ms: Some(1),
            })
        }
    }

    struct RejectingReplayAppend;

    impl ImmutableAppendPort for RejectingReplayAppend {
        fn append_exact(
            &self,
            _record_kind: &str,
            _identity: &str,
            _canonical_bytes: &[u8],
            _sha256: &str,
        ) -> stock_analysis::durable_delivery::Result<String> {
            Err(
                stock_analysis::durable_delivery::DurableDeliveryError::PolicyMismatch(
                    "TEST_CODE_REPLAY_APPEND_FAULT".to_owned(),
                ),
            )
        }
    }

    struct RejectingCompletionReplayAppend {
        inner: DurableDeliveryImmutableAppend,
    }

    impl ImmutableAppendPort for RejectingCompletionReplayAppend {
        fn append_exact(
            &self,
            record_kind: &str,
            identity: &str,
            canonical_bytes: &[u8],
            sha256: &str,
        ) -> stock_analysis::durable_delivery::Result<String> {
            if record_kind == "ReviewTerminalReplayCompleted" {
                return Err(
                    stock_analysis::durable_delivery::DurableDeliveryError::PolicyMismatch(
                        "TEST_CODE_REPLAY_COMPLETION_APPEND_FAULT".to_owned(),
                    ),
                );
            }
            self.inner
                .append_exact(record_kind, identity, canonical_bytes, sha256)
        }
    }

    impl AuthoritativeSinkPort for AcceptingHydrationTestSink {
        fn sink_identity(&self) -> &str {
            "TEST_CODE_HYDRATION_AUTHORITATIVE_SINK"
        }

        fn deliver(&self, _request: &AuthoritativeDeliveryRequest) -> AuthoritativeSinkResult {
            AuthoritativeSinkResult::Accepted(stock_analysis::durable_delivery::TypedReceipt {
                channel: "TEST_CODE_CHANNEL".to_owned(),
                provider: "TEST_CODE_PROVIDER".to_owned(),
                message_id: "TEST_CODE_MESSAGE".to_owned(),
                platform_message_id: Some("TEST_CODE_PLATFORM_MESSAGE".to_owned()),
                accepted_at: Utc::now(),
                latency_ms: Some(1),
            })
        }
    }

    struct UncertainCountingSink {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl AuthoritativeSinkPort for UncertainCountingSink {
        fn sink_identity(&self) -> &str {
            "TEST_CODE_DATA_MODE_UNCERTAIN_SINK"
        }

        fn deliver(&self, _request: &AuthoritativeDeliveryRequest) -> AuthoritativeSinkResult {
            self.calls.fetch_add(1, Ordering::SeqCst);
            AuthoritativeSinkResult::Uncertain(stock_analysis::durable_delivery::TypedUncertainty {
                reason_code: "TEST_CODE_DATA_MODE_UNCERTAIN".to_owned(),
                evidence: b"TEST_CODE_DATA_MODE_UNCERTAIN_EVIDENCE".to_vec(),
                observed_at: Utc::now(),
            })
        }
    }

    fn hydration_envelope(label: &str, business_date: &str) -> DeliveryEnvelope {
        DeliveryEnvelope::new(
            business_date,
            DurablePushKind::ReviewProviderTopN,
            DeliverySubKind::None,
            "GLOBAL",
            format!("TEST_CODE_OCCURRENCE_{label}"),
            format!("TEST_CODE_EVIDENCE_{label}"),
            format!("TEST_CODE_SOURCE_BINDING_{label}").into_bytes(),
            format!("TEST_CODE_SUBJECT_{label}"),
            format!("TEST_CODE_RENDERED_{label}").into_bytes(),
            true,
            Some(
                TaskBinding::new(
                    format!("TEST_CODE_TASK_{label}"),
                    format!("TEST_CODE_TRANSITION_BASIS_{label}").into_bytes(),
                )
                .expect("valid task binding"),
            ),
        )
        .expect("valid delivery envelope")
    }

    fn replay_envelope(
        business_date: NaiveDate,
        task: crate::review_batch::ReviewTask,
        label: &str,
    ) -> DeliveryEnvelope {
        let task_identity = crate::review_batch::review_task_identity(business_date, task);
        let transition_basis = serde_json::to_vec(&serde_json::json!({
            "task_identity": task_identity,
            "business_date": business_date.format("%Y-%m-%d").to_string(),
            "task": task.label(),
            "source": format!("TEST_CODE_SOURCE_{label}"),
            "rule_ids": ["BR-194"],
            "source_time": business_date.format("%Y-%m-%d").to_string(),
            "snapshot_size": 1,
            "request_hashes": [sha256_hex(label.as_bytes())],
            "batch_ids": [format!("TEST_CODE_BATCH_{label}")],
        }))
        .expect("serialize replay transition basis");
        DeliveryEnvelope::new(
            business_date.format("%Y-%m-%d").to_string(),
            match task {
                crate::review_batch::ReviewTask::R04 => DurablePushKind::ReviewLhb,
                crate::review_batch::ReviewTask::R09 => DurablePushKind::ReviewProviderTopN,
                _ => panic!("replay test supports only R-04/R-09"),
            },
            DeliverySubKind::None,
            "GLOBAL",
            format!("TEST_CODE_REPLAY_OCCURRENCE_{label}"),
            format!("TEST_CODE_REPLAY_EVIDENCE_{label}"),
            format!("TEST_CODE_REPLAY_SOURCE_{label}").into_bytes(),
            subject_hash(),
            format!("TEST_CODE_REPLAY_RENDERED_{label}").into_bytes(),
            true,
            Some(TaskBinding::new(task_identity, transition_basis).expect("valid task binding")),
        )
        .expect("valid replay envelope")
    }

    fn replay_state(test_code: &str) -> (TestNamespaceDir, Arc<RuntimeState>) {
        let namespace_dir = TestNamespaceDir::new(test_code);
        let namespace = RuntimeNamespace::Test {
            test_code: test_code.to_owned(),
        };
        let coordinator = DurableDeliveryCoordinator::open(CoordinatorConfig::test(
            std::path::PathBuf::from("data/test")
                .join(test_code)
                .join("durable_delivery.sqlite3"),
            test_code,
            owner_instance_identity(),
        ))
        .expect("open replay test coordinator");
        let append = DurableDeliveryImmutableAppend::for_test_code(test_code)
            .expect("bind replay test append");
        let state = Arc::new(RuntimeState {
            namespace,
            coordinator: Arc::new(coordinator),
            append: Arc::new(append),
            sink: Arc::new(AcceptingHydrationTestSink),
            counted_delivery_critical_section: Mutex::new(()),
            producer_ready: AtomicBool::new(false),
            schedule_hydrations: Mutex::new(Vec::new()),
            queued_schedule_hydration_ids: Mutex::new(std::collections::BTreeSet::new()),
        });
        (namespace_dir, state)
    }

    #[test]
    fn retained_monitor_scope_startup_skips_missing_platform_owner_storage() {
        let test_code = format!(
            "TEST_CODE_RETAINED_SCOPE_{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        );
        let (anchor, state) = replay_state(&test_code);
        let mut state = Arc::try_unwrap(state)
            .ok()
            .expect("sole isolated state owner");
        state.namespace = RuntimeNamespace::Production;
        let connection =
            rusqlite::Connection::open(anchor.root.join("durable_delivery.sqlite3")).unwrap();
        connection
            .execute_batch("DROP TABLE p05_s2_child_owners")
            .unwrap();
        assert_eq!(
            p05_unit::resume_owned_p05_at_startup(&state, "TEST_CODE_ORIGINAL_PENDING").unwrap(),
            None
        );
        assert!(!state.namespace.platform_features_enabled());
        assert!(RuntimeNamespace::Test { test_code }.platform_features_enabled());
    }

    #[test]
    fn owner_instance_identity_is_unique_when_clock_repeats() {
        let first = owner_instance_identity_at(1_791_342_000_000_000_000);
        let second = owner_instance_identity_at(1_791_342_000_000_000_000);
        assert!(is_sha256_hex(&first) && is_sha256_hex(&second));
        assert_ne!(
            first, second,
            "separate owners cannot share a timestamp-derived identity"
        );
    }

    #[test]
    fn owner_instance_identity_is_unique_across_concurrent_owners_with_same_clock() {
        let start = Arc::new(std::sync::Barrier::new(8));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let start = Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    owner_instance_identity_at(1_791_342_000_000_000_000)
                })
            })
            .collect();
        let identities: std::collections::BTreeSet<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        assert_eq!(identities.len(), 8);
        assert!(identities.iter().all(|identity| is_sha256_hex(identity)));
    }

    #[test]
    fn p05_unit_bin_sole_advance_preserves_real_receipt_audit_hydration_and_no_resend() {
        let test_code = format!(
            "TEST_CODE_P05_SOLE_ACCEPT_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        );
        let (_namespace, state) = replay_state(&test_code);
        let date = Utc::now()
            .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
            .date_naive()
            .to_string();
        let envelope = hydration_envelope("P05_SOLE_ACCEPT", &date);
        state.coordinator.prepare(&envelope, 1, Utc::now()).unwrap();
        let observed_states = std::cell::RefCell::new(Vec::new());
        let (evidence, calls) =
            advance_prepared_envelope_with_resume(state.as_ref(), envelope.clone(), |status| {
                observed_states.borrow_mut().push(status);
                assert_eq!(status, DecisionState::Reserved);
                state
                    .coordinator
                    .resume_deliverable(
                        &envelope.decision_identity,
                        std::slice::from_ref(&state.sink),
                        Utc::now(),
                    )
                    .map(Some)
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        assert_eq!(calls, 1, "count comes from the actual resume result");
        assert_eq!(evidence.state, DecisionState::Delivered);
        let hydration = evidence.schedule_hydration.unwrap();
        assert_eq!(
            pending_hydrations(state.as_ref()).unwrap(),
            vec![hydration.clone()]
        );
        assert!(state
            .coordinator
            .reconcile_all_pending(state.append.as_ref(), Utc::now())
            .unwrap()
            .locally_pending_decisions
            .is_empty());
        let (replayed, replay_calls) =
            advance_prepared_envelope_with_resume(state.as_ref(), envelope, |status| {
                observed_states.borrow_mut().push(status);
                assert_eq!(status, DecisionState::Delivered);
                Ok(None)
            })
            .unwrap();
        assert_eq!(replayed.state, DecisionState::Delivered);
        assert_eq!(replay_calls, 0);
        assert_eq!(
            *observed_states.borrow(),
            vec![DecisionState::Reserved, DecisionState::Delivered]
        );
        assert_eq!(pending_hydrations(state.as_ref()).unwrap(), vec![hydration]);
    }

    #[test]
    fn p05_unit_bin_sole_advance_keeps_uncertain_raw_outcome_without_second_resume() {
        let test_code = format!(
            "TEST_CODE_P05_SOLE_UNCERTAIN_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        );
        let (namespace, mut state) = replay_state(&test_code);
        let physical_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Arc::get_mut(&mut state).unwrap().sink = Arc::new(UncertainCountingSink {
            calls: Arc::clone(&physical_calls),
        });
        let date = Utc::now()
            .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
            .date_naive()
            .to_string();
        let envelope = hydration_envelope("P05_SOLE_UNCERTAIN", &date);
        state.coordinator.prepare(&envelope, 1, Utc::now()).unwrap();
        let (first, calls) =
            advance_prepared_envelope_with_resume(state.as_ref(), envelope.clone(), |status| {
                assert_eq!(status, DecisionState::Reserved);
                state
                    .coordinator
                    .resume_deliverable(
                        &envelope.decision_identity,
                        std::slice::from_ref(&state.sink),
                        Utc::now(),
                    )
                    .map(Some)
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(first.state, DecisionState::UncertainManualReview);
        let hydration = first.schedule_hydration.unwrap();
        assert_eq!(hydration.hydration_state, ScheduleHydrationState::Pending);
        assert_eq!(hydration.decision_identity, envelope.decision_identity);
        let transition: serde_json::Value =
            serde_json::from_slice(&hydration.transition_canonical).unwrap();
        assert_eq!(transition["task_disposition"], "Uncertain");
        assert_eq!(
            pending_hydrations(state.as_ref()).unwrap(),
            vec![hydration.clone()]
        );
        let (replayed, replay_calls) =
            advance_prepared_envelope_with_resume(state.as_ref(), envelope.clone(), |status| {
                assert_eq!(status, DecisionState::UncertainManualReview);
                Ok(None)
            })
            .unwrap();
        assert_eq!(replayed.state, DecisionState::UncertainManualReview);
        assert_eq!(replay_calls, 0);
        assert_eq!(physical_calls.load(Ordering::SeqCst), 1);
        assert_eq!(replayed.schedule_hydration, Some(hydration.clone()));
        assert_eq!(pending_hydrations(state.as_ref()).unwrap(), vec![hydration]);
        let connection = rusqlite::Connection::open_with_flags(
            namespace.path().join("durable_delivery.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let attempts: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM delivery_attempts WHERE decision_identity=?1",
                [&envelope.decision_identity],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(attempts, 1);
        let raw: Vec<u8> = connection
            .query_row(
                "SELECT result_canonical FROM sink_results WHERE decision_identity=?1",
                [&envelope.decision_identity],
                |r| r.get(0),
            )
            .unwrap();
        let result: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(result["kind"], "Uncertain");
        assert_eq!(
            result["uncertainty"]["evidence"],
            serde_json::json!(b"TEST_CODE_DATA_MODE_UNCERTAIN_EVIDENCE".to_vec())
        );
    }

    #[test]
    fn br239_counted_deliveries_do_not_overlap_the_durable_critical_section() {
        let test_code = format!(
            "TEST_CODE_BR239_SERIAL_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        );
        let namespace_dir = TestNamespaceDir::new(&test_code);
        let coordinator = DurableDeliveryCoordinator::open(CoordinatorConfig::test(
            namespace_dir.path().join("durable_delivery.sqlite3"),
            &test_code,
            format!("owner-{test_code}-0123456789abcdef"),
        ))
        .expect("open BR-239 coordinator");
        let append = DurableDeliveryImmutableAppend::for_test_code(&test_code)
            .expect("bind BR-239 immutable append");
        let (sink, first_entered, second_entered) = FirstCallBlockingSink::new();
        let state = Arc::new(RuntimeState {
            namespace: RuntimeNamespace::Test {
                test_code: test_code.clone(),
            },
            coordinator: Arc::new(coordinator),
            append: Arc::new(append),
            sink: sink.clone(),
            counted_delivery_critical_section: Mutex::new(()),
            producer_ready: AtomicBool::new(true),
            schedule_hydrations: Mutex::new(Vec::new()),
            queued_schedule_hydration_ids: Mutex::new(std::collections::BTreeSet::new()),
        });
        let first_state = Arc::clone(&state);
        let first = std::thread::spawn(move || {
            deliver_envelope_blocking(
                first_state.as_ref(),
                hydration_envelope("BR239_FIRST", "2026-08-16"),
            )
        });
        first_entered
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("first delivery reaches the authoritative sink");

        let second_state = Arc::clone(&state);
        let second = std::thread::spawn(move || {
            deliver_envelope_blocking(
                second_state.as_ref(),
                hydration_envelope("BR239_SECOND", "2026-08-17"),
            )
        });
        let overlapped = second_entered
            .recv_timeout(std::time::Duration::from_millis(250))
            .is_ok();
        sink.release_first();

        let first = first.join().expect("join first delivery");
        let second = second.join().expect("join second delivery");
        assert!(
            !overlapped,
            "second sink entered before the first durable delivery completed"
        );
        assert_eq!(
            first.expect("first delivery succeeds").state,
            DecisionState::Delivered
        );
        assert_eq!(
            second.expect("second delivery succeeds").state,
            DecisionState::Delivered
        );
    }

    #[test]
    fn data_mode_unknown_reuses_frozen_occurrence_without_blind_resend_after_reopen() {
        let test_code = format!(
            "TEST_CODE_DATA_MODE_FROZEN_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        );
        let namespace_dir = TestNamespaceDir::new(&test_code);
        let database_path = namespace_dir.path().join("durable_delivery.sqlite3");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let occurrence = "data-mode-v2:2026-09-26:Unsafe:TEST_CODE_FACT";
        let build = |label: &str, rendered: &str| {
            DeliveryEnvelope::new(
                "2026-09-26",
                DurablePushKind::DataMode,
                DeliverySubKind::None,
                "GLOBAL",
                occurrence,
                format!("TEST_CODE_DATA_MODE_EVIDENCE_{label}"),
                format!("TEST_CODE_DATA_MODE_SOURCE_{label}").into_bytes(),
                format!("TEST_CODE_DATA_MODE_SUBJECT_{label}"),
                rendered.as_bytes().to_vec(),
                true,
                None,
            )
            .expect("valid DataMode envelope")
        };
        let state = RuntimeState {
            namespace: RuntimeNamespace::Test {
                test_code: test_code.clone(),
            },
            coordinator: Arc::new(
                DurableDeliveryCoordinator::open(CoordinatorConfig::test(
                    &database_path,
                    &test_code,
                    format!("owner-first-{test_code}-0123456789abcdef"),
                ))
                .expect("open first DataMode coordinator"),
            ),
            append: Arc::new(
                DurableDeliveryImmutableAppend::for_test_code(&test_code)
                    .expect("bind DataMode immutable append"),
            ),
            sink: Arc::new(UncertainCountingSink {
                calls: Arc::clone(&calls),
            }),
            counted_delivery_critical_section: Mutex::new(()),
            producer_ready: AtomicBool::new(true),
            schedule_hydrations: Mutex::new(Vec::new()),
            queued_schedule_hydration_ids: Mutex::new(std::collections::BTreeSet::new()),
        };

        let first = deliver_envelope_blocking(&state, build("FIRST", "数据状态变更（10:21）"))
            .expect("first uncertain DataMode attempt is durably classified");
        assert_eq!(first.state, DecisionState::UncertainManualReview);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let same_process =
            deliver_envelope_blocking(&state, build("NEXT_MINUTE", "数据状态变更（10:22）"))
                .expect("same fact reuses the frozen occurrence");
        assert_eq!(same_process.decision_identity, first.decision_identity);
        assert_eq!(same_process.state, DecisionState::UncertainManualReview);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let restarted = RuntimeState {
            namespace: RuntimeNamespace::Test {
                test_code: test_code.clone(),
            },
            coordinator: Arc::new(
                DurableDeliveryCoordinator::open(CoordinatorConfig::test(
                    &database_path,
                    &test_code,
                    format!("owner-restart-{test_code}-0123456789abcdef"),
                ))
                .expect("reopen DataMode coordinator"),
            ),
            append: Arc::new(
                DurableDeliveryImmutableAppend::for_test_code(&test_code)
                    .expect("rebind DataMode immutable append"),
            ),
            sink: Arc::new(UncertainCountingSink {
                calls: Arc::clone(&calls),
            }),
            counted_delivery_critical_section: Mutex::new(()),
            producer_ready: AtomicBool::new(true),
            schedule_hydrations: Mutex::new(Vec::new()),
            queued_schedule_hydration_ids: Mutex::new(std::collections::BTreeSet::new()),
        };
        let after_reopen =
            deliver_envelope_blocking(&restarted, build("AFTER_REOPEN", "数据状态变更（10:23）"))
                .expect("restart reuses the frozen occurrence");
        assert_eq!(after_reopen.decision_identity, first.decision_identity);
        assert_eq!(after_reopen.state, DecisionState::UncertainManualReview);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn br239_existing_reserved_review_occurrence_resumes_from_stored_envelope() {
        let test_code = format!(
            "TEST_CODE_BR239_RESUME_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        );
        let namespace_dir = TestNamespaceDir::new(&test_code);
        let coordinator = DurableDeliveryCoordinator::open(CoordinatorConfig::test(
            namespace_dir.path().join("durable_delivery.sqlite3"),
            &test_code,
            format!("owner-{test_code}-0123456789abcdef"),
        ))
        .expect("open BR-239 resume coordinator");
        let append = DurableDeliveryImmutableAppend::for_test_code(&test_code)
            .expect("bind BR-239 resume immutable append");
        let state = RuntimeState {
            namespace: RuntimeNamespace::Test {
                test_code: test_code.clone(),
            },
            coordinator: Arc::new(coordinator),
            append: Arc::new(append),
            sink: Arc::new(AcceptingHydrationTestSink),
            counted_delivery_critical_section: Mutex::new(()),
            producer_ready: AtomicBool::new(true),
            schedule_hydrations: Mutex::new(Vec::new()),
            queued_schedule_hydration_ids: Mutex::new(std::collections::BTreeSet::new()),
        };
        let business_date = NaiveDate::from_ymd_opt(2026, 8, 17).unwrap();
        let task_identity = crate::review_batch::review_task_identity(
            business_date,
            crate::review_batch::ReviewTask::R07,
        );
        let envelope = DeliveryEnvelope::new(
            "2026-08-17",
            DurablePushKind::TomorrowWatch,
            DeliverySubKind::None,
            "GLOBAL",
            "TEST_CODE_BR239_R07_OCCURRENCE",
            "TEST_CODE_BR239_R07_EVIDENCE",
            b"TEST_CODE_BR239_R07_SOURCE".to_vec(),
            subject_hash(),
            b"TEST_CODE_BR239_R07_RENDERED".to_vec(),
            true,
            Some(
                TaskBinding::new(
                    task_identity.clone(),
                    serde_json::to_vec(&serde_json::json!({
                        "task_identity": task_identity,
                        "business_date": "2026-08-17",
                        "task": "R-07",
                        "snapshot_size": 1,
                    }))
                    .unwrap(),
                )
                .unwrap(),
            ),
        )
        .unwrap();
        state
            .coordinator
            .prepare(&envelope, 1, Utc::now())
            .expect("reserve exact R-07 occurrence");
        reconcile_current_decision(&state, &envelope.decision_identity)
            .expect("persist reservation audit");

        let evidence = resume_review_task_occurrence_blocking(
            &state,
            business_date,
            DurablePushKind::TomorrowWatch,
            crate::review_batch::review_task_identity(
                business_date,
                crate::review_batch::ReviewTask::R07,
            ),
        )
        .expect("resume stored R-07 occurrence")
        .expect("reserved occurrence exists");

        assert_eq!(evidence.decision_identity, envelope.decision_identity);
        assert_eq!(evidence.state, DecisionState::Delivered);
        assert!(evidence.schedule_hydration.is_some());
    }

    fn replay_input(
        state: &RuntimeState,
        business_date: NaiveDate,
        task: crate::review_batch::ReviewTask,
    ) -> ReviewTerminalReplayInput {
        let task_identity = crate::review_batch::review_task_identity(business_date, task);
        state
            .coordinator
            .load_exact_terminal_replay_input(
                &business_date.format("%Y-%m-%d").to_string(),
                task.label(),
                &task_identity,
            )
            .expect("load exact replay input")
    }

    fn deliver_and_hydrate_replay(state: &RuntimeState, envelope: &DeliveryEnvelope) {
        let hydration = deliver_hydration(state, envelope);
        state
            .coordinator
            .persist_schedule_hydration_applied(
                &hydration.transition_identity,
                &hydration.transition_sha256,
                state.append.as_ref(),
                Utc::now(),
            )
            .expect("apply replay schedule hydration");
    }

    fn r04_binding_from_canonical(
        business_date: NaiveDate,
        canonical: serde_json::Value,
    ) -> CountedDeliveryBinding {
        let (canonical_bytes, transition_basis) =
            crate::push_templates::canonical_review_lhb_source_binding_for_test(canonical);
        r04_binding_from_bytes_with_basis(business_date, canonical_bytes, transition_basis)
    }

    fn r04_binding_from_bytes(
        business_date: NaiveDate,
        canonical_bytes: Vec<u8>,
    ) -> CountedDeliveryBinding {
        let canonical: serde_json::Value =
            serde_json::from_slice(&canonical_bytes).expect("parse TEST_CODE R-04 binding");
        let transition_basis = serde_json::to_vec(&canonical["task_transition_basis"])
            .expect("serialize TEST_CODE transition basis");
        r04_binding_from_bytes_with_basis(business_date, canonical_bytes, transition_basis)
    }

    fn r04_binding_from_bytes_with_basis(
        business_date: NaiveDate,
        canonical_bytes: Vec<u8>,
        transition_basis: Vec<u8>,
    ) -> CountedDeliveryBinding {
        let canonical: serde_json::Value =
            serde_json::from_slice(&canonical_bytes).expect("parse TEST_CODE R-04 binding");
        let task_identity = crate::review_batch::review_task_identity(
            business_date,
            crate::review_batch::ReviewTask::R04,
        );
        CountedDeliveryBinding::new(
            business_date,
            task_identity.clone(),
            canonical_bytes,
            CountedDeliveryScope::Global,
            canonical["delivery_subject_identity"]
                .as_str()
                .expect("TEST_CODE delivery subject"),
            CountedDeliveryOrigin::Provider {
                observed_at: Some(
                    DateTime::parse_from_rfc3339(
                        canonical["evidence"]["observed_at"]
                            .as_str()
                            .expect("TEST_CODE observed_at"),
                    )
                    .expect("parse TEST_CODE observed_at")
                    .with_timezone(&Utc),
                ),
                as_of: Some(business_date),
                ordered_batch_ids: vec![canonical["evidence"]["batch_id"]
                    .as_str()
                    .expect("TEST_CODE batch")
                    .to_owned()],
            },
            Some(TaskBinding::new(task_identity, transition_basis).expect("valid task binding")),
            false,
        )
        .expect("valid TEST_CODE counted binding")
    }

    fn exact_r04_binding(text: &str) -> CountedDeliveryBinding {
        let business_date = NaiveDate::from_ymd_opt(2026, 7, 30).expect("valid TEST_CODE date");
        let business_date_text = business_date.format("%Y-%m-%d").to_string();
        let task_identity = crate::review_batch::review_task_identity(
            business_date,
            crate::review_batch::ReviewTask::R04,
        );
        let transition_basis = serde_json::json!({
            "task_identity": task_identity,
            "business_date": business_date_text,
            "task": "R-04",
            "source": "TEST_CODE_eastmoney_market_dragon_tiger",
            "source_time": business_date_text,
            "rule_ids": ["BR-110", "BR-140", "BR-162", "BR-192", "BR-200"],
            "snapshot_size": 1,
            "batch_ids": ["TEST_CODE_R04_BATCH"]
        });
        let seats = ["buy", "sell"]
            .into_iter()
            .flat_map(|side| {
                (1_u32..=5).map(move |rank| {
                    serde_json::json!({
                        "side": side,
                        "rank": rank,
                        "seat_name": format!("TEST_CODE_{side}_{rank}"),
                        "amount_yuan": 1_000_000.0 + f64::from(rank),
                        "buy_amount_yuan": if side == "buy" { Some(1_000_000.0) } else { None },
                        "sell_amount_yuan": if side == "sell" { Some(1_000_000.0) } else { None },
                        "net_amount_yuan": Some(if side == "buy" { 1_000_000.0 } else { -1_000_000.0 })
                    })
                })
            })
            .collect::<Vec<_>>();
        let canonical = serde_json::json!({
            "schema_version": 1,
            "business_date": business_date_text,
            "template_id": "review_lhb_v1",
            "review_task_identity": task_identity,
            "delivery_subject_identity": subject_hash(),
            "evidence": {
                "provider": "Eastmoney",
                "source": "TEST_CODE_eastmoney_market_dragon_tiger",
                "source_at": business_date_text,
                "observed_at": "2026-07-30T21:00:00+08:00",
                "batch_id": "TEST_CODE_R04_BATCH"
            },
            "ordered_projection": [{
                "source_order_ordinal": 0,
                "exchange": "SH",
                "code": "TEST_CODE_600396",
                "ranking_net_amount_yuan": 3_800_000.0,
                "disclosures": [{
                    "entry_id": "TEST_CODE_R04_ENTRY",
                    "trade_id": "TEST_CODE_R04_TRADE",
                    "reason": "TEST_CODE_REASON",
                    "buy_amount_yuan": 5_000_000.0,
                    "sell_amount_yuan": 1_200_000.0,
                    "net_amount_yuan": 3_800_000.0,
                    "turnover_rate_pct": 12.34,
                    "seats": seats
                }]
            }],
            "rendered_content_sha256": sha256_hex(text.as_bytes()),
            "task_transition_basis": transition_basis
        });
        r04_binding_from_canonical(business_date, canonical)
    }

    fn exact_p01_binding(text: &str) -> CountedDeliveryBinding {
        let input = crate::p01::P01InputBinding::complete_test_input();
        let mode = crate::p01::P01RenderMode::Scheduled;
        let canonical = input
            .canonical_source_bytes(mode, text)
            .expect("valid TEST_CODE P-01 canonical binding");
        p01_binding_from_bytes(input.context.business_date, canonical)
    }

    fn m0_p01_origin_binding(
        mode: crate::p01::P01RenderMode,
        text: &str,
    ) -> (CountedDeliveryBinding, crate::p01::P01OriginDispatch) {
        let input = crate::p01::P01InputBinding::complete_test_input();
        let canonical = input
            .canonical_source_bytes(mode, text)
            .expect("valid TEST_CODE P01 source bytes");
        let binding = p01_binding_from_bytes(input.context.business_date, canonical);
        let origin = crate::p01::P01OriginDispatch::from_binding_for_test(mode, &binding, text);
        (binding, origin)
    }

    fn m0_p01_count(connection: &rusqlite::Connection, table: &str) -> i64 {
        assert!(matches!(
            table,
            "delivery_decisions"
                | "delivery_correlation_observations"
                | "cooldown_reservations"
                | "business_date_once_claims"
                | "immutable_audit_outbox"
                | "delivery_attempts"
                | "sink_results"
        ));
        connection
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect("read isolated TEST_CODE P01 table count")
    }

    fn p01_binding_from_bytes(
        business_date: NaiveDate,
        canonical: Vec<u8>,
    ) -> CountedDeliveryBinding {
        CountedDeliveryBinding::new(
            business_date,
            format!("p01:{business_date}"),
            canonical.clone(),
            CountedDeliveryScope::Global,
            p01_domain_sha256(b"P01_DELIVERY_SUBJECT_V1\0", &canonical),
            CountedDeliveryOrigin::InternalDurable,
            None,
            false,
        )
        .expect("valid TEST_CODE counted P-01 binding")
    }

    fn exact_p01_binding_for_business_date(
        text: &str,
        business_date: NaiveDate,
        evidence_date: NaiveDate,
    ) -> CountedDeliveryBinding {
        #[derive(serde::Serialize)]
        struct ExactRequest<'a> {
            kind: &'static str,
            trading_date: &'a str,
            limit: u32,
        }

        let exact = exact_p01_binding(text);
        let mut canonical: P01CanonicalSourceBinding =
            serde_json::from_slice(exact.source_binding_canonical())
                .expect("parse exact TEST_CODE P-01 binding");
        let business_date_text = business_date.format("%Y-%m-%d").to_string();
        let evidence_date_text = evidence_date.format("%Y-%m-%d").to_string();
        canonical.business_date.clone_from(&business_date_text);
        canonical.evidence_date.clone_from(&evidence_date_text);
        canonical.schedule_occurrence_identity = format!("p01:{business_date_text}");
        canonical.captured_observed_at = format!("{business_date_text}T15:30:00+08:00");
        canonical
            .limit_pools
            .request_trading_date
            .clone_from(&evidence_date_text);
        canonical
            .limit_pools
            .source_at
            .clone_from(&evidence_date_text);
        let request = serde_json::to_vec(&ExactRequest {
            kind: "Upper",
            trading_date: &evidence_date_text,
            limit: 200,
        })
        .expect("serialize exact TEST_CODE P-01 request");
        canonical.limit_pools.request_hash =
            p01_domain_sha256(b"P01_LIMIT_POOLS_REQUEST_V1\0", &request);
        canonical
            .chain_daily
            .source_at
            .clone_from(&evidence_date_text);
        canonical.security_identity.source_at = Some(format!("{business_date_text}T01:00:00Z"));
        for batch in &mut canonical.instrument_news {
            batch.range_start.clone_from(&evidence_date_text);
            batch.range_end.clone_from(&business_date_text);
            batch.source_at = Some(format!("{business_date_text}T01:00:00Z"));
        }

        p01_binding_from_bytes(
            business_date,
            serde_json::to_vec(&canonical).expect("serialize exact TEST_CODE P-01 binding"),
        )
    }

    #[test]
    fn br192_review_batch_dispatchers_are_counted_kinds() {
        // 2026-08-12: R-03/R-11/R-12/R-13/A-10 复盘 dispatcher 升级 counted —
        // 重启错过补偿整批重跑时 preflight 复用, 不再重复推送 (21:13:07 首现)。
        use stock_analysis::durable_delivery::{DeliverySubKind, PushKind as DurableKind};
        for (monitor_kind, durable_kind) in [
            (PushKind::IndustryChain, DurableKind::IndustryChain),
            (PushKind::PositionReview, DurableKind::PositionReview),
            (PushKind::ReviewBacktest, DurableKind::ReviewBacktest),
            (PushKind::WatchlistTracking, DurableKind::WatchlistTracking),
            (PushKind::CatalystReview, DurableKind::CatalystReview),
        ] {
            assert_eq!(
                durable_kind_and_sub_kind(monitor_kind),
                Some((durable_kind, DeliverySubKind::None)),
                "{monitor_kind:?} must map to a durable counted kind"
            );
            assert!(
                is_counted_kind(monitor_kind),
                "{monitor_kind:?} must be counted"
            );
        }
    }

    #[test]
    fn p01_notification_kind_maps_to_durable_preopen_news_hot() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::PreopenNewsHot),
            Some((DurablePushKind::PreopenNewsHot, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::PreopenNewsHot));
    }

    #[test]
    fn t16_st_price_kind_maps_to_durable_st_price_limit_changed() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::StPriceLimitChanged),
            Some((DurablePushKind::StPriceLimitChanged, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::StPriceLimitChanged));
    }
    #[test]
    fn g5b_attribution_kind_maps_to_durable_g5b() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::G5bAttribution),
            Some((DurablePushKind::G5bAttribution, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::G5bAttribution));
    }

    #[test]
    fn a12_attribution_daily_kind_maps_to_durable_attribution_daily() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::AttributionDaily),
            Some((DurablePushKind::AttributionDaily, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::AttributionDaily));
    }

    #[test]
    fn intraday_market_kind_maps_to_durable_intraday_market() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::IntradayMarket),
            Some((DurablePushKind::IntradayMarket, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::IntradayMarket));
    }

    #[test]
    fn news_catalyst_kind_maps_to_durable_news_catalyst() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::NewsCatalyst),
            Some((DurablePushKind::NewsCatalyst, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::NewsCatalyst));
    }

    #[test]
    fn block_trade_intraday_confirm_kind_maps_to_durable_block_trade_intraday_confirm() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::BlockTradeIntradayConfirm),
            Some((
                DurablePushKind::BlockTradeIntradayConfirm,
                DeliverySubKind::None
            ))
        );
        assert!(is_counted_kind(PushKind::BlockTradeIntradayConfirm));
    }

    #[test]
    fn ipo_catalyst_kind_maps_to_durable_ipo_catalyst() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::IpoCatalyst),
            Some((DurablePushKind::IpoCatalyst, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::IpoCatalyst));
    }

    #[test]
    fn snapshot_stale_kind_maps_to_durable_snapshot_stale() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::SnapshotStale),
            Some((DurablePushKind::SnapshotStale, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::SnapshotStale));
    }

    #[test]
    fn news_ai_analysis_kind_maps_to_durable_news_ai_analysis() {
        // 2026-09-22: NewsAI 分析卡升级 counted — 新 kind (不复用 NewsToIdea,
        // 因为 D-01「新闻驱动个股」卡占用该 kind 且计入 30 槽预算), 无
        // sub_kind (不进 DailyReportSubKind 家族)。
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::NewsAiAnalysis),
            Some((DurablePushKind::NewsAiAnalysis, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::NewsAiAnalysis));
        // generic governor 对 counted kind fail-closed: 必须拿不到非 counted 路径
        assert_eq!(
            durable_kind_and_sub_kind_with_override(
                PushKind::NewsAiAnalysis,
                Some(DailyReportSubKind::FactorIC)
            ),
            Some((DurablePushKind::NewsAiAnalysis, DeliverySubKind::None)),
            "NewsAiAnalysis 不接受 DailyReport 子段覆盖"
        );
    }

    #[test]
    fn news_ai_typed_sink_rejection_is_a_failure_not_policy_denial() {
        let rejection = stock_analysis::durable_delivery::TypedRejection {
            reason_code: "magiclaw_cli_spawn_failed".to_owned(),
            evidence: b"TEST_CODE_spawn_failure".to_vec(),
            retry_authorized: true,
            observed_at: Utc::now(),
        };
        let PushOutcome::SinkError(reason) =
            news_ai_sink_rejection_outcome("TEST_CODE_DECISION", &rejection)
        else {
            panic!("typed sink rejection must count as a failure");
        };
        assert!(reason.contains("reason_code=magiclaw_cli_spawn_failed"));
        assert!(reason.contains("retry_authorized=true"));
    }

    #[test]
    fn limit_boards_kind_maps_to_durable_limit_boards() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::LimitBoards),
            Some((DurablePushKind::LimitBoards, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::LimitBoards));
    }

    #[test]
    fn data_mode_kind_maps_to_durable_data_mode() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::DataMode),
            Some((DurablePushKind::DataMode, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::DataMode));
    }

    #[test]
    fn auction_repush_kind_maps_to_durable_auction_repush() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::AuctionRepush),
            Some((DurablePushKind::AuctionRepush, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::AuctionRepush));
    }

    #[test]
    fn candidate_invalidated_kind_maps_to_durable_candidate_invalidated() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::CandidateInvalidated),
            Some((DurablePushKind::CandidateInvalidated, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::CandidateInvalidated));
    }

    #[test]
    fn announcement_kind_maps_to_durable_announcement() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::Announcement),
            Some((DurablePushKind::Announcement, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::Announcement));
    }

    #[test]
    fn analyst_upgrade_kind_maps_to_durable_analyst_upgrade() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::AnalystUpgrade),
            Some((DurablePushKind::AnalystUpgrade, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::AnalystUpgrade));
    }

    #[test]
    fn news_to_idea_kind_maps_to_durable_news_to_idea() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::NewsToIdea),
            Some((DurablePushKind::NewsToIdea, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::NewsToIdea));
    }

    #[test]
    fn auction_volume_kind_maps_to_durable_auction_volume() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::AuctionVolume),
            Some((DurablePushKind::AuctionVolume, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::AuctionVolume));
    }

    #[test]
    fn industry_chain_intraday_kind_maps_to_durable_industry_chain_intraday() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::IndustryChainIntraday),
            Some((
                DurablePushKind::IndustryChainIntraday,
                DeliverySubKind::None
            ))
        );
        assert!(is_counted_kind(PushKind::IndustryChainIntraday));
    }

    #[test]
    fn news_flash_aggregated_kind_maps_to_durable_news_flash_aggregated() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::NewsFlashAggregated),
            Some((DurablePushKind::NewsFlashAggregated, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::NewsFlashAggregated));
    }

    #[test]
    fn paper_sell_kind_maps_to_durable_paper_sell() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::PaperSell),
            Some((DurablePushKind::PaperSell, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::PaperSell));
    }

    #[test]
    fn market_action_alert_kind_maps_to_durable_market_action_alert() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::MarketActionAlert),
            Some((DurablePushKind::MarketActionAlert, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::MarketActionAlert));
    }

    #[test]
    fn account_mode_kind_maps_to_durable_account_mode() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::AccountMode),
            Some((DurablePushKind::AccountMode, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::AccountMode));
    }

    #[test]
    fn candidate_board_kind_maps_to_durable_candidate_board() {
        assert_eq!(
            durable_kind_and_sub_kind(PushKind::CandidateBoard),
            Some((DurablePushKind::CandidateBoard, DeliverySubKind::None))
        );
        assert!(is_counted_kind(PushKind::CandidateBoard));
    }

    #[tokio::test]
    async fn p01_compensation_scope_authorizes_only_its_exact_claim_and_kind() {
        let business_date = NaiveDate::from_ymd_opt(2026, 8, 18).expect("valid TEST_CODE date");
        P01_COMPENSATION_BUSINESS_DATE
            .scope(business_date, async move {
                assert!(p01_compensation_claim_is_authorized(
                    business_date,
                    DurablePushKind::PreopenNewsHot,
                    DeliverySubKind::None,
                    "GLOBAL",
                    "p01:2026-08-18",
                ));
                assert!(!p01_compensation_claim_is_authorized(
                    business_date,
                    DurablePushKind::IndustryChain,
                    DeliverySubKind::None,
                    "GLOBAL",
                    "p01:2026-08-18",
                ));
                assert!(!p01_compensation_claim_is_authorized(
                    NaiveDate::from_ymd_opt(2026, 8, 19).unwrap(),
                    DurablePushKind::PreopenNewsHot,
                    DeliverySubKind::None,
                    "GLOBAL",
                    "p01:2026-08-19",
                ));
                assert!(!p01_compensation_claim_is_authorized(
                    business_date,
                    DurablePushKind::PreopenNewsHot,
                    DeliverySubKind::None,
                    "TEST_CODE_NOT_GLOBAL",
                    "p01:2026-08-18",
                ));
            })
            .await;
    }

    #[tokio::test]
    async fn p01_compensation_scope_never_authorizes_a_scheduled_binding() {
        let text = "TEST_CODE_P01_EXACT_RENDERED_TEXT";
        let scheduled = exact_p01_binding(text);
        let input = crate::p01::P01InputBinding::complete_test_input();
        let compensation_bytes = input
            .canonical_source_bytes(crate::p01::P01RenderMode::Compensation, text)
            .expect("valid TEST_CODE compensation binding");
        let compensation = p01_binding_from_bytes(input.context.business_date, compensation_bytes);

        P01_COMPENSATION_BUSINESS_DATE
            .scope(input.context.business_date, async move {
                assert!(!p01_compensation_binding_is_authorized(
                    &scheduled,
                    PushKind::PreopenNewsHot,
                    text,
                ));
                assert!(p01_compensation_binding_is_authorized(
                    &compensation,
                    PushKind::PreopenNewsHot,
                    text,
                ));
                assert!(!p01_compensation_binding_is_authorized(
                    &compensation,
                    PushKind::IndustryChain,
                    text,
                ));
            })
            .await;
    }

    #[test]
    fn p01_failure_audit_canonical_binds_time_reason_and_optional_source_hash() {
        let context = crate::p01::P01BusinessContext::new(
            NaiveDate::from_ymd_opt(2026, 8, 18).expect("valid TEST_CODE date"),
        )
        .expect("valid TEST_CODE P-01 context");
        let failure = crate::p01::P01Failure::for_context(
            "TEST_CODE_P01_PROVIDER_FAILURE",
            true,
            "TEST_CODE_PROVIDER_STAGE",
            context,
        );
        let observed_at = DateTime::parse_from_rfc3339("2026-08-18T15:30:00+08:00")
            .expect("valid TEST_CODE observed_at")
            .with_timezone(&chrono::Local);
        let source_hash = "a".repeat(64);
        let canonical =
            p01_failure_audit_canonical("Compensation", observed_at, &failure, Some(&source_hash))
                .expect("canonical TEST_CODE P-01 failure audit");
        let value: serde_json::Value =
            serde_json::from_slice(&canonical).expect("parse TEST_CODE P-01 failure audit");

        assert_eq!(value["schema_version"], "stock_analysis.p01_failure.v1");
        assert_eq!(value["execution_mode"], "Compensation");
        assert_eq!(value["business_date"], "2026-08-18");
        assert_eq!(value["evidence_date"], "2026-08-17");
        assert_eq!(value["observed_at"], "2026-08-18T15:30:00+08:00");
        assert_eq!(value["reason_code"], "TEST_CODE_P01_PROVIDER_FAILURE");
        assert_eq!(value["retryable"], true);
        assert_eq!(value["stage"], "TEST_CODE_PROVIDER_STAGE");
        assert_eq!(value["source_evidence_sha256"], source_hash);
        assert_eq!(value.as_object().expect("audit object").len(), 11);

        assert!(p01_failure_audit_canonical("Unknown", observed_at, &failure, None).is_err());
        assert!(p01_failure_audit_canonical(
            "Scheduled",
            observed_at,
            &failure,
            Some("TEST_CODE_NOT_A_HASH"),
        )
        .is_err());
    }

    #[test]
    fn p01_failure_audit_uses_the_immutable_exact_append_contract() {
        type AppendedRecord = (String, String, Vec<u8>, String);

        #[derive(Default)]
        struct RecordingAppend {
            record: Mutex<Option<AppendedRecord>>,
        }

        impl ImmutableAppendPort for RecordingAppend {
            fn append_exact(
                &self,
                record_kind: &str,
                identity: &str,
                canonical_bytes: &[u8],
                sha256: &str,
            ) -> stock_analysis::durable_delivery::Result<String> {
                *self.record.lock().expect("TEST_CODE append record") = Some((
                    record_kind.to_owned(),
                    identity.to_owned(),
                    canonical_bytes.to_vec(),
                    sha256.to_owned(),
                ));
                Ok(sha256.to_owned())
            }
        }

        let canonical = br#"{"reason_code":"TEST_CODE_P01_FAILURE"}"#;
        let digest = sha256_hex(canonical);
        let identity = format!("p01-failure:{digest}");
        let append = RecordingAppend::default();
        let receipt = append_p01_failure_audit_exact(&append, &identity, canonical, &digest)
            .expect("append TEST_CODE P-01 failure audit");
        let record = append
            .record
            .lock()
            .expect("TEST_CODE append record")
            .clone()
            .expect("one immutable append");

        assert_eq!(receipt, digest);
        assert_eq!(record.0, "P01FailureV1");
        assert_eq!(record.1, identity);
        assert_eq!(record.2, canonical);
        assert_eq!(record.3, digest);
    }

    #[test]
    fn p01_runtime_accepts_exact_canonical_binding_and_rendered_text() {
        let text = "TEST_CODE_P01_EXACT_RENDERED_TEXT";
        let binding = exact_p01_binding(text);
        assert_eq!(binding.validate_p01_text(text), Ok(()));
    }

    #[tokio::test]
    #[serial_test::serial(cooldown_memo)]
    async fn m0_p01_origin_new_binding_delivers_both_modes_and_exact_retry_sends_once() {
        let text = "TEST_CODE_M0_P01_ORIGIN_EXACT_RENDERED_TEXT";
        for (mode, expected_producer) in [
            (crate::p01::P01RenderMode::Scheduled, "p01-scheduled"),
            (crate::p01::P01RenderMode::Compensation, "p01-compensation"),
        ] {
            let _guard = crate::TestEnvGuard::dry_run_non_quiet();
            let (binding, origin) = m0_p01_origin_binding(mode, text);
            assert_eq!(validate_p01_origin_binding(&binding, text, &origin), Ok(()));
            let first = deliver_p01_origin_binding(binding.clone(), text.to_owned(), origin).await;
            assert_eq!(first, PushOutcome::Pushed, "mode={mode:?}");

            let state = runtime_state().expect("read isolated TEST_CODE P01 runtime");
            let database_path = match &state.namespace {
                RuntimeNamespace::Test { test_code } => std::path::PathBuf::from("data/test")
                    .join(test_code)
                    .join("durable_delivery.sqlite3"),
                RuntimeNamespace::Production => panic!("P01 test must use TEST_CODE namespace"),
            };
            let connection = rusqlite::Connection::open(database_path).unwrap();
            let (producer, occurrence, observed_at): (String, String, String) = connection
                .query_row(
                    "SELECT producer_id,occurrence_identity,observed_at
                     FROM delivery_correlation_observations",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .expect("one persisted P01 Origin edge");
            assert_eq!(producer, expected_producer);
            assert_eq!(occurrence, "p01:2026-08-18");
            assert_eq!(m0_p01_count(&connection, "delivery_decisions"), 1);
            assert_eq!(m0_p01_count(&connection, "sink_results"), 1);
            drop(connection);

            let retry_origin =
                crate::p01::P01OriginDispatch::from_binding_for_test(mode, &binding, text);
            let retry = deliver_p01_origin_binding(binding, text.to_owned(), retry_origin).await;
            assert_eq!(retry, PushOutcome::Pushed, "exact retry mode={mode:?}");
            let connection = rusqlite::Connection::open(match &state.namespace {
                RuntimeNamespace::Test { test_code } => std::path::PathBuf::from("data/test")
                    .join(test_code)
                    .join("durable_delivery.sqlite3"),
                RuntimeNamespace::Production => unreachable!(),
            })
            .unwrap();
            let retry_observed_at: String = connection
                .query_row(
                    "SELECT observed_at FROM delivery_correlation_observations",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(retry_observed_at, observed_at);
            assert_eq!(
                m0_p01_count(&connection, "delivery_correlation_observations"),
                1
            );
            assert_eq!(m0_p01_count(&connection, "delivery_attempts"), 1);
            assert_eq!(m0_p01_count(&connection, "sink_results"), 1);
        }
    }

    #[test]
    fn m0_p01_origin_rejects_mismatched_mode_and_wrong_kind_before_prepare() {
        let text = "TEST_CODE_M0_P01_REJECTED_RENDERED_TEXT";
        let (scheduled, scheduled_origin) =
            m0_p01_origin_binding(crate::p01::P01RenderMode::Scheduled, text);
        let (compensation, _) =
            m0_p01_origin_binding(crate::p01::P01RenderMode::Compensation, text);
        assert!(validate_p01_origin_binding(&compensation, text, &scheduled_origin).is_err());
        assert!(validate_p01_origin_binding(
            &scheduled,
            "TEST_CODE_FORGED_TEXT",
            &scheduled_origin
        )
        .is_err());

        let test_code = format!(
            "TEST_CODE_M0_P01_REJECT_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        );
        let (namespace, state) = replay_state(&test_code);
        let wrong_kind = DeliveryEnvelope::new(
            "2026-08-18",
            DurablePushKind::IndustryChain,
            DeliverySubKind::None,
            "GLOBAL",
            "p01:2026-08-18",
            scheduled.source_evidence_fingerprint(),
            scheduled.source_binding_canonical().to_vec(),
            scheduled.delivery_subject_hash(),
            text.as_bytes().to_vec(),
            false,
            None,
        )
        .unwrap();
        assert!(deliver_envelope_blocking_with_p01_origin(
            state.as_ref(),
            wrong_kind,
            Some(scheduled_origin.producer())
        )
        .is_err());
        let connection =
            rusqlite::Connection::open(namespace.path().join("durable_delivery.sqlite3")).unwrap();
        assert_eq!(m0_p01_count(&connection, "delivery_decisions"), 0);
        assert_eq!(
            m0_p01_count(&connection, "delivery_correlation_observations"),
            0
        );
        assert_eq!(m0_p01_count(&connection, "sink_results"), 0);
    }

    #[test]
    fn m0_p01_origin_insert_fault_rolls_back_and_legacy_replay_remains_unattributed() {
        let test_code = format!(
            "TEST_CODE_M0_P01_FAULT_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        );
        let (namespace, state) = replay_state(&test_code);
        let text = "TEST_CODE_M0_P01_FAULT_RENDERED_TEXT";
        let (binding, origin) = m0_p01_origin_binding(crate::p01::P01RenderMode::Scheduled, text);
        let envelope =
            envelope_from_binding(binding, PushKind::PreopenNewsHot, text, None).unwrap();
        let connection =
            rusqlite::Connection::open(namespace.path().join("durable_delivery.sqlite3")).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER test_code_m0_reject_p01_origin
                 BEFORE INSERT ON delivery_correlation_observations
                 BEGIN SELECT RAISE(ABORT,'TEST_CODE_M0_P01_ORIGIN_INSERT_FAULT'); END;",
            )
            .unwrap();
        assert!(deliver_envelope_blocking_with_p01_origin(
            state.as_ref(),
            envelope.clone(),
            Some(origin.producer())
        )
        .is_err());
        for table in [
            "delivery_decisions",
            "delivery_correlation_observations",
            "cooldown_reservations",
            "business_date_once_claims",
            "immutable_audit_outbox",
            "delivery_attempts",
            "sink_results",
        ] {
            assert_eq!(m0_p01_count(&connection, table), 0, "table={table}");
        }
        connection
            .execute_batch("DROP TRIGGER test_code_m0_reject_p01_origin")
            .unwrap();

        state
            .coordinator
            .prepare(&envelope, 1, Utc::now())
            .expect("legacy prepare retains its old un-attributed contract");
        reconcile_startup_blocking(state.as_ref()).expect("legacy startup replay settles decision");
        assert_eq!(
            m0_p01_count(&connection, "delivery_correlation_observations"),
            0
        );
        assert_eq!(m0_p01_count(&connection, "sink_results"), 1);
        assert_eq!(m0_p01_count(&connection, "delivery_attempts"), 1);

        let exact_new_intake = deliver_envelope_blocking_with_p01_origin(
            state.as_ref(),
            envelope,
            Some(origin.producer()),
        )
        .expect("real new intake may attach one Origin to its exact existing owner");
        assert_eq!(exact_new_intake.state, DecisionState::Delivered);
        assert_eq!(
            m0_p01_count(&connection, "delivery_correlation_observations"),
            1
        );
        assert_eq!(m0_p01_count(&connection, "sink_results"), 1);
        assert_eq!(m0_p01_count(&connection, "delivery_attempts"), 1);
    }

    #[test]
    fn br241_p01_runtime_uses_fail_closed_verified_calendar_authority() {
        assert_eq!(
            p01_verified_evidence_date(
                NaiveDate::from_ymd_opt(2026, 8, 18).expect("valid TEST_CODE date")
            ),
            Ok("2026-08-17".to_owned())
        );
        assert_eq!(
            p01_verified_evidence_date(
                NaiveDate::from_ymd_opt(1900, 1, 2).expect("valid TEST_CODE date")
            ),
            Err("counted_p01_calendar_authority_unavailable")
        );
    }

    #[test]
    fn br241_p01_runtime_validator_rejects_non_trading_and_uncovered_business_dates() {
        let text = "TEST_CODE_P01_EXACT_RENDERED_TEXT";
        for (business_date, evidence_date) in [
            (
                NaiveDate::from_ymd_opt(2026, 8, 22).expect("valid TEST_CODE weekend"),
                NaiveDate::from_ymd_opt(2026, 8, 21).expect("valid TEST_CODE evidence date"),
            ),
            (
                NaiveDate::from_ymd_opt(2026, 10, 1).expect("valid TEST_CODE holiday"),
                NaiveDate::from_ymd_opt(2026, 9, 30).expect("valid TEST_CODE evidence date"),
            ),
            (
                NaiveDate::from_ymd_opt(2027, 1, 1).expect("valid TEST_CODE out-of-coverage date"),
                NaiveDate::from_ymd_opt(2026, 12, 31).expect("valid TEST_CODE evidence date"),
            ),
        ] {
            let binding = exact_p01_binding_for_business_date(text, business_date, evidence_date);
            assert_eq!(
                binding.validate_p01_text(text),
                Err("counted_p01_calendar_authority_unavailable"),
                "business_date={business_date} must fail closed before sink"
            );
        }
    }

    #[test]
    fn p01_runtime_rejects_unknown_identity_range_and_render_mutations() {
        let text = "TEST_CODE_P01_EXACT_RENDERED_TEXT";
        let business_date = NaiveDate::from_ymd_opt(2026, 8, 18).expect("valid TEST_CODE date");
        let exact = exact_p01_binding(text);
        let exact_json = String::from_utf8(exact.source_binding_canonical().to_vec())
            .expect("P-01 binding is UTF-8 JSON");
        let parsed: serde_json::Value =
            serde_json::from_str(&exact_json).expect("parse exact P-01 binding");
        let exact_request_hash = parsed["limit_pools"]["request_hash"]
            .as_str()
            .expect("exact P-01 request hash");
        let mutations = [
            exact_json.replacen(
                "{\"schema_version\"",
                "{\"unknown\":true,\"schema_version\"",
                1,
            ),
            exact_json.replacen(
                "\"resolved_codes\":[\"TEST_CODE_000001\"]",
                "\"resolved_codes\":[\"TEST_CODE_000002\"]",
                1,
            ),
            exact_json.replacen(
                "\"range_end\":\"2026-08-18\"",
                "\"range_end\":\"2026-08-17\"",
                1,
            ),
            exact_json.replacen(exact_request_hash, &"0".repeat(64), 1),
        ];
        for canonical in mutations {
            assert_eq!(
                p01_binding_from_bytes(business_date, canonical.into_bytes())
                    .validate_p01_text(text),
                Err("counted_p01_binding_invalid")
            );
        }
        assert_eq!(
            exact.validate_p01_text("TEST_CODE_P01_DIFFERENT_RENDERED_TEXT"),
            Err("counted_p01_binding_invalid")
        );
    }

    #[test]
    fn br194_r04_runtime_revalidates_exact_canonical_schema_and_rendered_text() {
        let text = "TEST_CODE_R04_EXACT_RENDERED_TEXT";
        let binding = exact_r04_binding(text);
        assert_eq!(binding.validate_r04_source_only(), Ok(()));
        assert_eq!(binding.validate_r04_source_only_text(text), Ok(()));
    }

    #[test]
    fn br194_r04_runtime_rejects_semantically_equal_noncanonical_bytes() {
        let exact = exact_r04_binding("TEST_CODE_R04_EXACT_RENDERED_TEXT");
        let value: serde_json::Value =
            serde_json::from_slice(exact.source_binding_canonical()).unwrap();
        let noncanonical = serde_json::to_vec_pretty(&value).unwrap();
        assert_ne!(noncanonical, exact.source_binding_canonical());
        let binding = r04_binding_from_bytes(exact.business_date(), noncanonical);
        assert_eq!(
            binding.validate_r04_source_only(),
            Err("counted_source_only_binding_invalid")
        );
    }

    #[test]
    fn br194_r04_runtime_rejects_schema_provider_projection_and_seat_mutations() {
        let text = "TEST_CODE_R04_EXACT_RENDERED_TEXT";
        let base = exact_r04_binding(text);
        let canonical: serde_json::Value =
            serde_json::from_slice(base.source_binding_canonical()).unwrap();
        let business_date = base.business_date();
        let mut mutations: Vec<R04JsonMutation> = vec![
            (
                "schema",
                Box::new(|value| value["schema_version"] = serde_json::json!(2)),
            ),
            (
                "provider",
                Box::new(|value| {
                    value["evidence"]["provider"] = serde_json::json!("TEST_CODE_BAD")
                }),
            ),
            (
                "source",
                Box::new(|value| value["evidence"]["source"] = serde_json::json!("")),
            ),
            (
                "ordinal",
                Box::new(|value| {
                    value["ordered_projection"][0]["source_order_ordinal"] = serde_json::json!(1)
                }),
            ),
            (
                "duplicate-seat",
                Box::new(|value| {
                    value["ordered_projection"][0]["disclosures"][0]["seats"][4]["rank"] =
                        serde_json::json!(4)
                }),
            ),
        ];
        for (label, mutation) in mutations.drain(..) {
            let mut changed = canonical.clone();
            mutation(&mut changed);
            let binding = r04_binding_from_canonical(business_date, changed);
            assert!(
                binding.validate_r04_source_only().is_err(),
                "mutation {label} must fail closed"
            );
        }
    }

    #[test]
    fn br194_r04_envelope_rejects_text_not_bound_by_canonical_hash() {
        let binding = exact_r04_binding("TEST_CODE_R04_BOUND_TEXT");
        assert!(envelope_from_binding(
            binding,
            PushKind::ReviewLhb,
            "TEST_CODE_R04_DIFFERENT_TEXT",
            None,
        )
        .unwrap_err()
        .contains("counted_source_only_binding_invalid"));
    }

    #[test]
    #[serial_test::serial(br194_replay_db)]
    fn br194_terminal_replay_passes_with_equal_authority_watermarks() {
        let business_date = NaiveDate::from_ymd_opt(2026, 7, 29).expect("valid date");
        let (_namespace, state) = replay_state("TEST_CODE_BR194_REPLAY_EQUAL_WATERMARKS");
        let envelope =
            replay_envelope(business_date, crate::review_batch::ReviewTask::R09, "EQUAL");
        deliver_and_hydrate_replay(state.as_ref(), &envelope);
        let input = replay_input(
            state.as_ref(),
            business_date,
            crate::review_batch::ReviewTask::R09,
        );
        let attempt = state
            .coordinator
            .begin_review_terminal_replay(&input, Utc::now())
            .expect("begin replay");
        state
            .coordinator
            .append_review_terminal_replay_audit(
                &attempt.start_audit_identity,
                &attempt.decision_identity,
                "ReviewTerminalReplayStarted",
                state.append.as_ref(),
            )
            .expect("append start audit");
        assert_eq!(
            replay_terminal_envelope(state.coordinator.as_ref(), &input, Utc::now())
                .expect("classify terminal envelope"),
            TerminalReplayClassification::ExistingTerminalHydrated
        );
        let completion = state
            .coordinator
            .finish_review_terminal_replay(
                &attempt,
                ReviewTerminalReplayCompletionState::Passed,
                "existing_terminal_hydrated",
                0,
                0,
                0,
                0,
                Utc::now(),
            )
            .expect("finish replay");
        assert_eq!(attempt.pre_sink_watermark, completion.post_sink_watermark);
        assert_eq!(
            attempt.pre_delivery_audit_watermark,
            completion.post_delivery_audit_watermark
        );
        assert_eq!(attempt.pre_sink_watermark.count, 1);
        assert_eq!(attempt.pre_delivery_audit_watermark.count, 1);
        state
            .coordinator
            .append_review_terminal_replay_audit(
                &completion.completion_audit_identity,
                &completion.decision_identity,
                "ReviewTerminalReplayCompleted",
                state.append.as_ref(),
            )
            .expect("append completion audit");
        assert!(state
            .coordinator
            .review_terminal_replay_audit_appended(
                &completion.completion_audit_identity,
                &completion.decision_identity,
                "ReviewTerminalReplayCompleted",
            )
            .expect("verify completion append"));
    }

    #[test]
    #[serial_test::serial(br194_replay_db)]
    fn br194_terminal_replay_sink_eligibility_fails_before_sink() {
        let business_date = NaiveDate::from_ymd_opt(2026, 7, 29).expect("valid date");
        let (_namespace, state) = replay_state("TEST_CODE_BR194_REPLAY_NO_SINK");
        let envelope = replay_envelope(
            business_date,
            crate::review_batch::ReviewTask::R09,
            "NO_SINK",
        );
        state
            .coordinator
            .prepare(&envelope, 1, Utc::now())
            .expect("reserve replay decision");
        let input = replay_input(
            state.as_ref(),
            business_date,
            crate::review_batch::ReviewTask::R09,
        );
        assert_eq!(
            replay_terminal_envelope(state.coordinator.as_ref(), &input, Utc::now())
                .expect("classify reserved decision"),
            TerminalReplayClassification::Failed("terminal_replay_would_require_sink")
        );
    }

    #[test]
    #[serial_test::serial(br194_replay_db)]
    fn br194_terminal_replay_started_or_failed_cannot_verify() {
        let business_date = NaiveDate::from_ymd_opt(2026, 7, 29).expect("valid date");
        let (namespace, state) = replay_state("TEST_CODE_BR194_STARTED_FAILED");
        let envelope = replay_envelope(
            business_date,
            crate::review_batch::ReviewTask::R09,
            "STARTED_FAILED",
        );
        deliver_and_hydrate_replay(state.as_ref(), &envelope);
        let input = replay_input(
            state.as_ref(),
            business_date,
            crate::review_batch::ReviewTask::R09,
        );
        let dangling = state
            .coordinator
            .begin_review_terminal_replay(&input, Utc::now())
            .expect("begin dangling replay");
        assert_eq!(dangling.replay_ordinal, 1);
        state
            .coordinator
            .append_review_terminal_replay_audit(
                &dangling.start_audit_identity,
                &dangling.decision_identity,
                "ReviewTerminalReplayStarted",
                state.append.as_ref(),
            )
            .expect("append dangling start audit without a completion");

        let failed = run_audited_terminal_replay_with(
            state.coordinator.as_ref(),
            state.append.as_ref(),
            &input,
            |_, _, _| {
                Ok(TerminalReplayClassification::Failed(
                    "terminal_replay_not_delivered",
                ))
            },
        )
        .expect_err("Failed replay cannot verify");
        assert_eq!(failed, "terminal_replay_not_delivered");
        drop(state);

        let connection =
            rusqlite::Connection::open(namespace.path().join("durable_delivery.sqlite3"))
                .expect("open isolated replay database");
        let (attempts, failed_completions, passed_completions): (i64, i64, i64) = connection
            .query_row(
                "SELECT
                   (SELECT COUNT(*) FROM review_terminal_replay_attempts),
                   (SELECT COUNT(*) FROM review_terminal_replay_completions WHERE state='Failed'),
                   (SELECT COUNT(*) FROM review_terminal_replay_completions WHERE state='Passed')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (attempts, failed_completions, passed_completions),
            (2, 1, 0)
        );
    }

    #[test]
    #[serial_test::serial(br194_replay_db)]
    fn br194_terminal_replay_classification_error_persists_failed_completion() {
        let business_date = NaiveDate::from_ymd_opt(2026, 7, 29).expect("valid date");
        let (namespace, state) = replay_state("TEST_CODE_BR194_CLASSIFY_ERROR");
        let envelope = replay_envelope(
            business_date,
            crate::review_batch::ReviewTask::R09,
            "CLASSIFY_ERROR",
        );
        deliver_and_hydrate_replay(state.as_ref(), &envelope);
        let input = replay_input(
            state.as_ref(),
            business_date,
            crate::review_batch::ReviewTask::R09,
        );

        let error = run_audited_terminal_replay_with(
            state.coordinator.as_ref(),
            state.append.as_ref(),
            &input,
            |_, _, _| Err("TEST_CODE classifier unavailable".to_owned()),
        )
        .expect_err("classification error must persist Failed terminal evidence");
        assert_eq!(error, "terminal_replay_evidence_unavailable");
        drop(state);

        let connection =
            rusqlite::Connection::open(namespace.path().join("durable_delivery.sqlite3"))
                .expect("open isolated replay database");
        let evidence: (i64, i64, i64) = connection
            .query_row(
                "SELECT
                   (SELECT COUNT(*) FROM review_terminal_replay_attempts),
                   (SELECT COUNT(*) FROM review_terminal_replay_completions
                     WHERE state='Failed'
                       AND reason_code='terminal_replay_evidence_unavailable'),
                   (SELECT COUNT(*) FROM immutable_audit_outbox
                     WHERE audit_kind='ReviewTerminalReplayCompleted'
                       AND append_state='Appended')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read failed terminal replay evidence");
        assert_eq!(evidence, (1, 1, 1));
    }

    #[test]
    #[serial_test::serial(br194_replay_db)]
    fn br194_terminal_replay_rejects_out_of_contract_failed_reason() {
        let business_date = NaiveDate::from_ymd_opt(2026, 7, 29).expect("valid date");
        let (_namespace, state) = replay_state("TEST_CODE_BR194_REASON_VOCABULARY");
        let envelope = replay_envelope(
            business_date,
            crate::review_batch::ReviewTask::R09,
            "REASON_VOCABULARY",
        );
        deliver_and_hydrate_replay(state.as_ref(), &envelope);
        let input = replay_input(
            state.as_ref(),
            business_date,
            crate::review_batch::ReviewTask::R09,
        );
        let attempt = state
            .coordinator
            .begin_review_terminal_replay(&input, Utc::now())
            .expect("begin replay reason validation");

        let error = state
            .coordinator
            .finish_review_terminal_replay(
                &attempt,
                ReviewTerminalReplayCompletionState::Failed,
                "terminal_replay_classification_failed",
                0,
                0,
                0,
                0,
                Utc::now(),
            )
            .expect_err("seventh replay reason must fail closed");
        assert!(matches!(
            error,
            stock_analysis::durable_delivery::DurableDeliveryError::PolicyMismatch(reason)
                if reason == "terminal_replay_evidence_unavailable"
        ));
    }

    #[test]
    #[serial_test::serial(br194_replay_db)]
    fn br194_terminal_replay_identity_and_audit_join_are_exact() {
        let business_date = NaiveDate::from_ymd_opt(2026, 7, 29).expect("valid date");
        let (namespace, state) = replay_state("TEST_CODE_BR194_EXACT_AUDIT_JOIN");
        let envelope = replay_envelope(
            business_date,
            crate::review_batch::ReviewTask::R09,
            "EXACT_AUDIT_JOIN",
        );
        deliver_and_hydrate_replay(state.as_ref(), &envelope);
        let input = replay_input(
            state.as_ref(),
            business_date,
            crate::review_batch::ReviewTask::R09,
        );
        let attempt = state
            .coordinator
            .begin_review_terminal_replay(&input, Utc::now())
            .unwrap();
        drop(state);

        let connection =
            rusqlite::Connection::open(namespace.path().join("durable_delivery.sqlite3"))
                .expect("open isolated replay database");
        let exact: ReplayAttemptAuditJoin = connection
            .query_row(
                "SELECT
                       a.decision_identity,o.decision_identity,o.attempt_identity,o.audit_kind,
                       a.start_canonical,o.audit_canonical,a.start_sha256,o.audit_sha256
                     FROM review_terminal_replay_attempts a
                     JOIN immutable_audit_outbox o
                       ON o.audit_identity=a.start_audit_identity
                     WHERE a.attempt_identity=?1",
                [&attempt.attempt_identity],
                |row| {
                    Ok(ReplayAttemptAuditJoin {
                        attempt_decision_identity: row.get(0)?,
                        outbox_decision_identity: row.get(1)?,
                        outbox_attempt_identity: row.get(2)?,
                        audit_kind: row.get(3)?,
                        start_canonical: row.get(4)?,
                        audit_canonical: row.get(5)?,
                        start_sha256: row.get(6)?,
                        audit_sha256: row.get(7)?,
                    })
                },
            )
            .unwrap();
        assert_eq!(
            exact.attempt_decision_identity,
            exact.outbox_decision_identity
        );
        assert_eq!(exact.outbox_attempt_identity, None);
        assert_eq!(exact.audit_kind, "ReviewTerminalReplayStarted");
        assert_eq!(exact.start_canonical, exact.audit_canonical);
        assert_eq!(exact.start_sha256, exact.audit_sha256);
        assert_eq!(attempt.decision_identity, exact.attempt_decision_identity);
    }

    #[test]
    #[serial_test::serial(br194_replay_db)]
    fn br194_terminal_replay_trigger_recomputes_canonical_sha256() {
        let business_date = NaiveDate::from_ymd_opt(2026, 7, 29).expect("valid date");
        let (namespace, state) = replay_state("TEST_CODE_BR194_RECOMPUTE_SHA256");
        let envelope = replay_envelope(
            business_date,
            crate::review_batch::ReviewTask::R09,
            "RECOMPUTE_SHA256",
        );
        deliver_and_hydrate_replay(state.as_ref(), &envelope);
        let input = replay_input(
            state.as_ref(),
            business_date,
            crate::review_batch::ReviewTask::R09,
        );
        state
            .coordinator
            .begin_review_terminal_replay(&input, Utc::now())
            .expect("seed exact replay authority");
        drop(state);

        let connection =
            rusqlite::Connection::open(namespace.path().join("durable_delivery.sqlite3"))
                .expect("open isolated replay database");
        register_replay_sha256(&connection);
        connection.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        let forged_hash = "0".repeat(64);
        connection
            .execute(
                "INSERT INTO immutable_audit_outbox(
                   audit_identity,decision_identity,attempt_identity,audit_kind,
                   predecessor_audit_identity,audit_canonical,audit_sha256,
                   append_state,immutable_audit_ref,created_at
                 )
                 SELECT
                   'TEST_CODE_FORGED_START_AUDIT',decision_identity,NULL,
                   'ReviewTerminalReplayStarted',NULL,X'7B7D',?1,
                   'Pending',NULL,started_at
                 FROM review_terminal_replay_attempts
                 LIMIT 1",
                [&forged_hash],
            )
            .expect("seed matching forged audit row");
        let error = connection
            .execute(
                "INSERT INTO review_terminal_replay_attempts(
                   attempt_identity,business_date,review_task,task_identity,
                   decision_identity,replay_ordinal,started_at,
                   pre_sink_count,pre_sink_set_sha256,
                   pre_delivery_audit_count,pre_delivery_audit_set_sha256,
                   provider_calls,start_canonical,start_sha256,start_audit_identity
                 )
                 SELECT
                   'TEST_CODE_FORGED_REPLAY_ATTEMPT',business_date,review_task,
                   task_identity,decision_identity,replay_ordinal+1,started_at,
                   pre_sink_count,pre_sink_set_sha256,
                   pre_delivery_audit_count,pre_delivery_audit_set_sha256,
                   0,X'7B7D',?1,'TEST_CODE_FORGED_START_AUDIT'
                 FROM review_terminal_replay_attempts
                 LIMIT 1",
                [&forged_hash],
            )
            .expect_err("matching forged hashes must not authorize replay evidence");
        match error {
            rusqlite::Error::SqliteFailure(sqlite, message) => {
                assert_eq!(
                    sqlite.extended_code,
                    rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER
                );
                assert!(message.unwrap_or_default().contains("start audit mismatch"));
            }
            other => panic!("unexpected forged-hash failure: {other}"),
        }
    }

    #[test]
    #[serial_test::serial(br194_replay_db)]
    fn br194_terminal_replay_audit_uses_none_delivery_attempt_binding() {
        let business_date = NaiveDate::from_ymd_opt(2026, 7, 29).expect("valid date");
        let (namespace, state) = replay_state("TEST_CODE_BR194_NONE_ATTEMPT_BINDING");
        let envelope = replay_envelope(
            business_date,
            crate::review_batch::ReviewTask::R09,
            "NONE_ATTEMPT_BINDING",
        );
        deliver_and_hydrate_replay(state.as_ref(), &envelope);
        let input = replay_input(
            state.as_ref(),
            business_date,
            crate::review_batch::ReviewTask::R09,
        );
        let attempt = state
            .coordinator
            .begin_review_terminal_replay(&input, Utc::now())
            .unwrap();
        drop(state);
        let connection =
            rusqlite::Connection::open(namespace.path().join("durable_delivery.sqlite3"))
                .expect("open isolated replay database");
        let binding: Option<String> = connection
            .query_row(
                "SELECT attempt_identity FROM immutable_audit_outbox
                 WHERE audit_identity=?1",
                [&attempt.start_audit_identity],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(binding, None);
    }

    #[test]
    #[serial_test::serial(br194_replay_db)]
    fn br194_terminal_replay_tables_reject_update_delete_and_second_completion() {
        let business_date = NaiveDate::from_ymd_opt(2026, 7, 29).expect("valid date");
        let (namespace, state) = replay_state("TEST_CODE_BR194_REPLAY_IMMUTABLE");
        let envelope = replay_envelope(
            business_date,
            crate::review_batch::ReviewTask::R09,
            "IMMUTABLE",
        );
        deliver_and_hydrate_replay(state.as_ref(), &envelope);
        let input = replay_input(
            state.as_ref(),
            business_date,
            crate::review_batch::ReviewTask::R09,
        );
        let attempt = state
            .coordinator
            .begin_review_terminal_replay(&input, Utc::now())
            .expect("begin replay");
        state
            .coordinator
            .finish_review_terminal_replay(
                &attempt,
                ReviewTerminalReplayCompletionState::Failed,
                "terminal_replay_evidence_unavailable",
                0,
                0,
                0,
                0,
                Utc::now(),
            )
            .expect("finish failed replay");
        drop(state);

        let connection =
            rusqlite::Connection::open(namespace.path().join("durable_delivery.sqlite3"))
                .expect("open isolated replay database");
        register_replay_sha256(&connection);
        connection
            .execute_batch("PRAGMA foreign_keys=ON;")
            .expect("enable isolated replay foreign keys");
        for statement in [
            "UPDATE review_terminal_replay_attempts SET started_at=started_at",
            "DELETE FROM review_terminal_replay_attempts",
            "UPDATE review_terminal_replay_completions SET completed_at=completed_at",
            "DELETE FROM review_terminal_replay_completions",
        ] {
            let error = connection
                .execute(statement, [])
                .expect_err("immutable replay mutation must fail");
            match error {
                rusqlite::Error::SqliteFailure(sqlite, _) => assert_eq!(
                    sqlite.extended_code,
                    rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER,
                    "wrong SQLite failure for {statement}"
                ),
                other => panic!("non-SQLite replay mutation failure for {statement}: {other}"),
            }
        }
        connection
            .execute(
                "INSERT INTO review_terminal_replay_completions
                 SELECT * FROM review_terminal_replay_completions",
                [],
            )
            .expect_err("second completion for one attempt must fail");
    }

    #[test]
    #[serial_test::serial(br194_replay_db)]
    fn br194_terminal_replay_rejects_mismatched_completion_decision_and_audit() {
        let business_date = NaiveDate::from_ymd_opt(2026, 7, 29).expect("valid date");
        let (namespace, state) = replay_state("TEST_CODE_BR194_MISMATCHED_COMPLETION");
        let envelope = replay_envelope(
            business_date,
            crate::review_batch::ReviewTask::R09,
            "MISMATCHED_COMPLETION",
        );
        deliver_and_hydrate_replay(state.as_ref(), &envelope);
        let input = replay_input(
            state.as_ref(),
            business_date,
            crate::review_batch::ReviewTask::R09,
        );
        state
            .coordinator
            .begin_review_terminal_replay(&input, Utc::now())
            .unwrap();
        drop(state);

        let connection =
            rusqlite::Connection::open(namespace.path().join("durable_delivery.sqlite3"))
                .expect("open isolated replay database");
        register_replay_sha256(&connection);
        connection.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        let error = connection
            .execute(
                "INSERT INTO review_terminal_replay_completions(
                   attempt_identity,decision_identity,state,completed_at,
                   post_sink_count,post_sink_set_sha256,post_delivery_audit_count,
                   post_delivery_audit_set_sha256,provider_calls,resume_calls,
                   sink_calls,delivery_audit_appends,reason_code,
                   completion_canonical,completion_sha256,completion_audit_identity
                 )
                 SELECT attempt_identity,decision_identity,'Failed',started_at,
                        pre_sink_count,pre_sink_set_sha256,pre_delivery_audit_count,
                        pre_delivery_audit_set_sha256,0,0,0,0,
                        'terminal_replay_evidence_unavailable',
                        start_canonical,start_sha256,start_audit_identity
                 FROM review_terminal_replay_attempts",
                [],
            )
            .expect_err("start audit cannot authorize a completion row");
        match error {
            rusqlite::Error::SqliteFailure(sqlite, message) => {
                assert_eq!(
                    sqlite.extended_code,
                    rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER
                );
                assert!(message
                    .unwrap_or_default()
                    .contains("completion audit mismatch"));
            }
            other => panic!("unexpected mismatched completion failure: {other}"),
        }
    }

    #[test]
    #[serial_test::serial(br194_replay_db)]
    fn br194_terminal_replay_start_audit_ack_failure_blocks_classification() {
        let business_date = NaiveDate::from_ymd_opt(2026, 7, 29).expect("valid date");
        let (_namespace, state) = replay_state("TEST_CODE_BR194_START_APPEND_FAULT");
        let envelope = replay_envelope(
            business_date,
            crate::review_batch::ReviewTask::R09,
            "START_APPEND_FAULT",
        );
        deliver_and_hydrate_replay(state.as_ref(), &envelope);
        let input = replay_input(
            state.as_ref(),
            business_date,
            crate::review_batch::ReviewTask::R09,
        );
        let classify_calls = std::sync::atomic::AtomicUsize::new(0);
        let error = run_audited_terminal_replay_with(
            state.coordinator.as_ref(),
            &RejectingReplayAppend,
            &input,
            |coordinator, input, now| {
                classify_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                replay_terminal_envelope(coordinator, input, now)
            },
        )
        .expect_err("start append failure must fail closed");
        assert!(error.contains("start audit append failed"));
        assert_eq!(classify_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    #[serial_test::serial(br194_replay_db)]
    fn br194_terminal_replay_completion_write_or_ack_failure_never_passes() {
        let business_date = NaiveDate::from_ymd_opt(2026, 7, 29).expect("valid date");
        let (namespace, state) = replay_state("TEST_CODE_BR194_COMPLETION_APPEND_FAULT");
        let envelope = replay_envelope(
            business_date,
            crate::review_batch::ReviewTask::R09,
            "COMPLETION_APPEND_FAULT",
        );
        deliver_and_hydrate_replay(state.as_ref(), &envelope);
        let input = replay_input(
            state.as_ref(),
            business_date,
            crate::review_batch::ReviewTask::R09,
        );
        let append = RejectingCompletionReplayAppend {
            inner: state.append.as_ref().clone(),
        };
        let error = run_audited_terminal_replay_with(
            state.coordinator.as_ref(),
            &append,
            &input,
            replay_terminal_envelope,
        )
        .expect_err("unacknowledged completion must never pass");
        assert!(error.contains("completion audit append failed"));
        drop(state);

        let connection =
            rusqlite::Connection::open(namespace.path().join("durable_delivery.sqlite3"))
                .expect("open isolated replay database");
        let evidence: (String, String) = connection
            .query_row(
                "SELECT c.state,o.append_state
                 FROM review_terminal_replay_completions c
                 JOIN immutable_audit_outbox o
                   ON o.audit_identity=c.completion_audit_identity",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(evidence, ("Passed".to_owned(), "Pending".to_owned()));
    }

    #[test]
    #[serial_test::serial(br194_replay_db)]
    fn br194_terminal_replay_ordinals_advance_after_dangling_or_failed_attempts() {
        let business_date = NaiveDate::from_ymd_opt(2026, 7, 29).expect("valid date");
        let (namespace, state) = replay_state("TEST_CODE_BR194_REPLAY_ORDINALS");
        let envelope = replay_envelope(
            business_date,
            crate::review_batch::ReviewTask::R09,
            "ORDINALS",
        );
        deliver_and_hydrate_replay(state.as_ref(), &envelope);
        let input = replay_input(
            state.as_ref(),
            business_date,
            crate::review_batch::ReviewTask::R09,
        );
        let dangling = state
            .coordinator
            .begin_review_terminal_replay(&input, Utc::now())
            .unwrap();
        let failed = state
            .coordinator
            .begin_review_terminal_replay(&input, Utc::now())
            .unwrap();
        state
            .coordinator
            .finish_review_terminal_replay(
                &failed,
                ReviewTerminalReplayCompletionState::Failed,
                "terminal_replay_evidence_unavailable",
                0,
                0,
                0,
                0,
                Utc::now(),
            )
            .unwrap();
        let next = state
            .coordinator
            .begin_review_terminal_replay(&input, Utc::now())
            .unwrap();
        assert_eq!(
            (
                dangling.replay_ordinal,
                failed.replay_ordinal,
                next.replay_ordinal
            ),
            (1, 2, 3)
        );
        drop(state);
        let connection =
            rusqlite::Connection::open(namespace.path().join("durable_delivery.sqlite3"))
                .expect("open isolated replay database");
        let retained: (i64, i64, i64) = connection
            .query_row(
                "SELECT COUNT(*),MIN(replay_ordinal),MAX(replay_ordinal)
                 FROM review_terminal_replay_attempts",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(retained, (3, 1, 3));
    }

    #[test]
    #[serial_test::serial(br194_replay_db)]
    fn br194_terminal_replay_cross_connection_contention_allocates_unique_ordinals() {
        let test_code = "TEST_CODE_BR194_REPLAY_CONTENTION";
        let business_date = NaiveDate::from_ymd_opt(2026, 7, 29).expect("valid date");
        let (_namespace, state) = replay_state(test_code);
        let envelope = replay_envelope(
            business_date,
            crate::review_batch::ReviewTask::R09,
            "CONTENTION",
        );
        deliver_and_hydrate_replay(state.as_ref(), &envelope);
        let input = replay_input(
            state.as_ref(),
            business_date,
            crate::review_batch::ReviewTask::R09,
        );
        let second = Arc::new(
            DurableDeliveryCoordinator::open(CoordinatorConfig::test(
                std::path::PathBuf::from("data/test")
                    .join(test_code)
                    .join("durable_delivery.sqlite3"),
                test_code,
                "TEST_CODE_BR194_SECOND_CONNECTION",
            ))
            .expect("open second replay coordinator connection"),
        );
        let first = Arc::clone(&state.coordinator);
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let spawn = |coordinator: Arc<DurableDeliveryCoordinator>,
                     input: ReviewTerminalReplayInput,
                     barrier: Arc<std::sync::Barrier>| {
            std::thread::spawn(move || {
                barrier.wait();
                coordinator
                    .begin_review_terminal_replay(&input, Utc::now())
                    .map(|attempt| attempt.replay_ordinal)
            })
        };
        let first_thread = spawn(first, input.clone(), barrier.clone());
        let second_thread = spawn(second, input, barrier.clone());
        barrier.wait();
        let mut ordinals = vec![
            first_thread.join().unwrap().unwrap(),
            second_thread.join().unwrap().unwrap(),
        ];
        ordinals.sort_unstable();
        assert_eq!(ordinals, [1, 2]);
    }

    fn deliver_hydration(state: &RuntimeState, envelope: &DeliveryEnvelope) -> ScheduleHydration {
        state
            .coordinator
            .prepare(envelope, 1, Utc::now())
            .expect("reserve counted decision");
        state
            .coordinator
            .reconcile_all_pending(state.append.as_ref(), Utc::now())
            .expect("append reservation audits");
        state
            .coordinator
            .resume_deliverable(
                &envelope.decision_identity,
                std::slice::from_ref(&state.sink),
                Utc::now(),
            )
            .expect("deliver counted decision");
        state
            .coordinator
            .reconcile_all_pending(state.append.as_ref(), Utc::now())
            .expect("append terminal transition")
            .schedule_hydrations
            .into_iter()
            .find(|hydration| hydration.decision_identity == envelope.decision_identity)
            .expect("pending schedule hydration")
    }

    fn subject_hash() -> String {
        "f8d53518ba6725c98450d031208450e7f8eb2dbdff2b9c71b21c14085e5d90ea".to_owned()
    }

    const FULL_CHAIN_CHILD_ENV: &str = "BR192_FULL_CHAIN_CHILD";
    const FULL_CHAIN_CHILD_ROLE_ENV: &str = "BR192_FULL_CHAIN_CHILD_ROLE";
    const FULL_CHAIN_BUSINESS_DATE_ENV: &str = "BR192_FULL_CHAIN_BUSINESS_DATE";
    const FULL_CHAIN_CHILD_TEST: &str =
        "durable_delivery_runtime::tests::TEST_CODE_br192_real_full_chain_child";

    fn full_chain_envelope(business_date: &str) -> DeliveryEnvelope {
        let source_binding = b"TEST_CODE_BR192_REAL_FULL_CHAIN_SOURCE_BINDING_V1".to_vec();
        DeliveryEnvelope::new(
            business_date,
            DurablePushKind::ReviewProviderTopN,
            DeliverySubKind::None,
            "GLOBAL",
            "TEST_CODE_BR192_REAL_FULL_CHAIN_OCCURRENCE",
            sha256_hex(&source_binding),
            source_binding,
            subject_hash(),
            b"TEST_CODE_BR192_REAL_FULL_CHAIN_RENDERED_CONTENT".to_vec(),
            true,
            None,
        )
        .expect("valid real full-chain TEST_CODE envelope")
    }

    fn domain_sha256(domain: &str, payload: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(domain.as_bytes());
        hasher.update([0]);
        hasher.update(payload);
        hex::encode(hasher.finalize())
    }

    fn collect_json_files(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        fn visit(path: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
            if !path.exists() {
                return;
            }
            for entry in std::fs::read_dir(path).expect("read TEST_CODE artifact directory") {
                let path = entry.expect("read TEST_CODE artifact entry").path();
                if path.is_dir() {
                    visit(&path, files);
                } else if path.extension().and_then(std::ffi::OsStr::to_str) == Some("json") {
                    files.push(path);
                }
            }
        }
        let mut files = Vec::new();
        visit(root, &mut files);
        files.sort();
        files
    }

    #[derive(serde::Serialize)]
    struct FullChainAppendHashMaterial<'a> {
        hash_domain: &'a str,
        record_kind: &'a str,
        identity: &'a str,
        canonical_hex: &'a str,
        canonical_sha256: &'a str,
        previous_hash: Option<&'a str>,
    }

    fn verify_real_immutable_chain(path: &std::path::Path) -> Vec<serde_json::Value> {
        let content = std::fs::read_to_string(path).expect("read real immutable append chain");
        assert!(
            content.ends_with('\n'),
            "real immutable append chain must end at a complete record"
        );
        let mut previous_hash: Option<String> = None;
        let mut identities = std::collections::BTreeSet::new();
        let mut records = Vec::new();
        for line in content.lines() {
            let record: serde_json::Value =
                serde_json::from_str(line).expect("parse immutable append record");
            assert_eq!(
                record["hash_domain"],
                "stock_analysis.durable_delivery_immutable_append.v1"
            );
            assert_eq!(
                record["previous_hash"].as_str(),
                previous_hash.as_deref(),
                "immutable append predecessor must be exact"
            );
            let record_kind = record["record_kind"].as_str().unwrap();
            let identity = record["identity"].as_str().unwrap();
            let canonical_hex = record["canonical_hex"].as_str().unwrap();
            let canonical_sha256 = record["canonical_sha256"].as_str().unwrap();
            assert!(
                identities.insert(identity.to_owned()),
                "immutable append identities must be unique"
            );
            let canonical = hex::decode(canonical_hex).expect("decode immutable canonical bytes");
            assert_eq!(sha256_hex(&canonical), canonical_sha256);
            let material = FullChainAppendHashMaterial {
                hash_domain: "stock_analysis.durable_delivery_immutable_append.v1",
                record_kind,
                identity,
                canonical_hex,
                canonical_sha256,
                previous_hash: previous_hash.as_deref(),
            };
            let expected_hash =
                sha256_hex(&serde_json::to_vec(&material).expect("serialize append hash material"));
            assert_eq!(record["record_hash"].as_str(), Some(expected_hash.as_str()));
            previous_hash = Some(expected_hash);
            records.push(record);
        }
        assert!(!records.is_empty(), "real immutable append chain is empty");
        records
    }

    fn assert_exact_immutable_join<'a>(
        records: &'a [serde_json::Value],
        identity: &str,
        expected_kind: &str,
        expected_canonical: &[u8],
        expected_sha256: &str,
        expected_ref: &str,
    ) -> &'a serde_json::Value {
        let matching = records
            .iter()
            .filter(|record| record["identity"].as_str() == Some(identity))
            .collect::<Vec<_>>();
        assert_eq!(
            matching.len(),
            1,
            "SQLite audit identity must join exactly one immutable record: {identity}"
        );
        let record = matching[0];
        assert_eq!(
            record["record_kind"].as_str(),
            Some(expected_kind),
            "SQLite audit identity joined the wrong immutable record kind"
        );
        let canonical = hex::decode(
            record["canonical_hex"]
                .as_str()
                .expect("immutable canonical_hex"),
        )
        .expect("decode exact immutable canonical bytes");
        assert_eq!(
            canonical, expected_canonical,
            "SQLite canonical bytes must equal immutable canonical bytes"
        );
        assert_eq!(
            record["canonical_sha256"].as_str(),
            Some(expected_sha256),
            "SQLite canonical SHA-256 must equal immutable canonical SHA-256"
        );
        let record_hash = record["record_hash"]
            .as_str()
            .expect("immutable record_hash");
        assert_eq!(
            expected_ref,
            format!("durable-delivery:{record_hash}"),
            "SQLite immutable reference must bind the exact immutable record hash"
        );
        record
    }

    #[test]
    #[ignore = "isolated child invoked by the BR-192 real full-chain parent"]
    #[allow(non_snake_case)]
    fn TEST_CODE_br192_real_full_chain_child() {
        if std::env::var_os(FULL_CHAIN_CHILD_ENV).is_none() {
            return;
        }
        let test_code =
            std::env::var("DURABLE_DELIVERY_TEST_CODE").expect("full-chain child TEST_CODE");
        let role = std::env::var(FULL_CHAIN_CHILD_ROLE_ENV).expect("full-chain child process role");
        let business_date =
            std::env::var(FULL_CHAIN_BUSINESS_DATE_ENV).expect("full-chain business date");
        let state = build_runtime_state(&RuntimeNamespace::Test {
            test_code: test_code.clone(),
        })
        .expect("bind real full-chain child runtime");
        let outcome =
            deliver_envelope_blocking(state.as_ref(), full_chain_envelope(&business_date))
                .expect("run real full-chain child delivery");
        assert_eq!(role, "competitor");
        assert_eq!(
            outcome.state,
            DecisionState::AttemptInFlight,
            "competing process must observe the live foreign lease without a second sink call"
        );
    }

    #[test]
    fn br192_real_two_process_crash_recovery_joins_all_file_chains() {
        use std::io::Write;

        let test_code = format!(
            "TEST_CODE_BR192_REAL_FULL_CHAIN_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        );
        let namespace = TestNamespaceDir::new(&test_code);
        let business_date = Utc::now().date_naive().format("%Y-%m-%d").to_string();
        let executable = std::env::current_exe().expect("current monitor test binary");
        let mut crash_child = Command::new(&executable)
            .args(["--ignored", "--exact", FULL_CHAIN_CHILD_TEST, "--nocapture"])
            .env(FULL_CHAIN_CHILD_ENV, "1")
            .env(FULL_CHAIN_CHILD_ROLE_ENV, "crash-owner")
            .env(FULL_CHAIN_BUSINESS_DATE_ENV, &business_date)
            .env("STOCK_ENV_MODE", "test")
            .env("V10_DRY_RUN_PUSH", "1")
            .env("DURABLE_DELIVERY_TEST_CODE", &test_code)
            .env("BR192_FULL_CHAIN_CRASH_AFTER_ACCEPTED", "1")
            .env_remove("PUSH_LOG_DIR")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn accepted-then-crash owner process");

        let ready_path = namespace.path().join("br192_remote_accepted.ready");
        for _ in 0..3_000 {
            if ready_path.is_file() {
                break;
            }
            assert!(
                crash_child.try_wait().unwrap().is_none(),
                "accepted-crash child exited before publishing its durable ready marker"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            ready_path.is_file(),
            "accepted-crash child did not reach the post-receipt crash window"
        );
        let accepted_marker: serde_json::Value = serde_json::from_slice(
            &std::fs::read(&ready_path).expect("read durable accepted marker"),
        )
        .expect("parse accepted marker");

        let before_competitor = collect_json_files(&namespace.path().join("push_log"));
        assert_eq!(
            before_competitor.len(),
            2,
            "accepted owner must have one pending and one committed artifact"
        );
        let competitor = Command::new(&executable)
            .args(["--ignored", "--exact", FULL_CHAIN_CHILD_TEST, "--nocapture"])
            .env(FULL_CHAIN_CHILD_ENV, "1")
            .env(FULL_CHAIN_CHILD_ROLE_ENV, "competitor")
            .env(FULL_CHAIN_BUSINESS_DATE_ENV, &business_date)
            .env("STOCK_ENV_MODE", "test")
            .env("V10_DRY_RUN_PUSH", "1")
            .env("DURABLE_DELIVERY_TEST_CODE", &test_code)
            .env_remove("BR192_FULL_CHAIN_CRASH_AFTER_ACCEPTED")
            .env_remove("PUSH_LOG_DIR")
            .output()
            .expect("run competing full-chain process");
        assert!(
            competitor.status.success(),
            "competing process failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&competitor.stdout),
            String::from_utf8_lossy(&competitor.stderr)
        );
        assert_eq!(
            collect_json_files(&namespace.path().join("push_log")),
            before_competitor,
            "foreign-lease competitor must not call the authoritative sink"
        );

        let release_path = namespace.path().join("br192_remote_accepted.release");
        let mut release = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&release_path)
            .expect("create accepted-crash release marker");
        release
            .write_all(b"TEST_CODE_RELEASE")
            .expect("write accepted-crash release marker");
        release
            .sync_all()
            .expect("fsync accepted-crash release marker");
        std::fs::File::open(namespace.path())
            .and_then(|directory| directory.sync_all())
            .expect("fsync TEST_CODE namespace after crash release");
        let crash_output = crash_child
            .wait_with_output()
            .expect("collect accepted-crash child");
        assert_eq!(
            crash_output.status.code(),
            Some(86),
            "owner must crash only after durable remote acceptance\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&crash_output.stdout),
            String::from_utf8_lossy(&crash_output.stderr)
        );

        let artifacts = collect_json_files(&namespace.path().join("push_log"));
        let pending_path = artifacts
            .iter()
            .find(|path| {
                path.file_name()
                    .and_then(std::ffi::OsStr::to_str)
                    .is_some_and(|name| name.ends_with("_audit_pending.json"))
            })
            .expect("unique pending artifact");
        let committed_path = artifacts
            .iter()
            .find(|path| {
                path.file_name()
                    .and_then(std::ffi::OsStr::to_str)
                    .is_some_and(|name| name.ends_with("_committed.json"))
            })
            .expect("unique committed artifact");
        let pending_bytes = std::fs::read(pending_path).expect("read pending artifact");
        let committed_bytes = std::fs::read(committed_path).expect("read committed artifact");
        let pending: serde_json::Value =
            serde_json::from_slice(&pending_bytes).expect("parse pending artifact");
        let committed: serde_json::Value =
            serde_json::from_slice(&committed_bytes).expect("parse committed artifact");
        assert_eq!(pending["schema"], "stock_analysis.counted_push_log.v1");
        assert_eq!(pending["state"], "AuditPending");
        assert_eq!(committed["schema"], "stock_analysis.counted_push_log.v1");
        assert_eq!(committed["state"], "Committed");
        assert_eq!(accepted_marker, pending["sink_result"]);

        let envelope = full_chain_envelope(&business_date);
        let decision_identity = envelope.decision_identity.clone();
        let attempt_identity = pending["attempt_identity"].as_str().unwrap().to_owned();
        let expected_decision_hash = domain_sha256(
            "stock_analysis.counted_decision_identity.v1",
            decision_identity.as_bytes(),
        );
        let expected_attempt_hash = domain_sha256(
            "stock_analysis.counted_attempt_identity.v1",
            attempt_identity.as_bytes(),
        );
        assert_eq!(
            pending["decision_identity"].as_str(),
            Some(decision_identity.as_str())
        );
        assert_eq!(
            pending["decision_identity_hash"].as_str(),
            Some(expected_decision_hash.as_str())
        );
        assert_eq!(
            pending["attempt_identity_hash"].as_str(),
            Some(expected_attempt_hash.as_str())
        );
        assert_eq!(
            domain_sha256(
                "stock_analysis.counted_push_log_artifact.v1",
                &pending_bytes
            ),
            committed["pending_artifact_sha256"]
        );
        assert_eq!(
            committed["decision_identity_hash"],
            pending["decision_identity_hash"]
        );
        assert_eq!(
            committed["attempt_identity_hash"],
            pending["attempt_identity_hash"]
        );
        let sink_result_bytes =
            serde_json::to_vec(&pending["sink_result"]).expect("serialize exact sink result");
        assert_eq!(
            domain_sha256("stock_analysis.counted_sink_result.v1", &sink_result_bytes),
            pending["sink_result_sha256"]
        );
        let receipt: stock_analysis::durable_delivery::TypedReceipt =
            serde_json::from_value(pending["sink_result"]["receipt"].clone())
                .expect("parse exact accepted receipt");
        let receipt_bytes = serde_json::to_vec(&receipt).expect("serialize exact accepted receipt");
        assert_eq!(
            domain_sha256("stock_analysis.counted_receipt.v1", &receipt_bytes),
            pending["receipt_sha256"]
        );
        assert_eq!(receipt.channel, "TEST_CODE_DRY_RUN");
        assert_eq!(receipt.provider, "TEST_CODE_MAGICLAW_DRY_RUN");

        let event_audit_root = namespace.path().join("event_audit");
        let event_files = std::fs::read_dir(&event_audit_root)
            .expect("read real schema-v3 event audit")
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().and_then(std::ffi::OsStr::to_str) == Some("jsonl"))
            .collect::<Vec<_>>();
        assert_eq!(event_files.len(), 1);
        let event_records = std::fs::read_to_string(&event_files[0])
            .expect("read real schema-v3 event audit")
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        let event_value = event_records
            .iter()
            .map(|record| &record["envelope"])
            .find(|event| event["id"] == committed["delivery_audit_event_id"])
            .expect("exact committed schema-v3 event");
        let event: stock_analysis::event::EventEnvelope =
            serde_json::from_value(event_value.clone()).expect("parse exact schema-v3 event");
        assert_eq!(event.payload["audit_schema_version"], 3);
        assert_eq!(
            event.payload["decision_identity_hash"],
            pending["decision_identity_hash"]
        );
        assert_eq!(
            event.payload["attempt_identity_hash"],
            pending["attempt_identity_hash"]
        );
        assert_eq!(
            event.payload["artifact_sha256"],
            committed["pending_artifact_sha256"]
        );
        assert_eq!(
            event.payload["sink_result_sha256"],
            pending["sink_result_sha256"]
        );
        assert_eq!(event.payload["receipt_sha256"], pending["receipt_sha256"]);
        assert_eq!(
            event.payload["counted_join_hash"].as_str(),
            Some(event.id.as_str())
        );
        assert_eq!(
            committed["counted_join_hash"].as_str(),
            Some(event.id.as_str())
        );
        stock_analysis::event::AuditDispatcher::for_test_code(&test_code)
            .expect("rebind schema-v3 event audit")
            .verify_exact_counted_event(&event)
            .expect("verify exact schema-v3 event and hash chain");

        let database_path = std::path::PathBuf::from("data/test")
            .join(&test_code)
            .join("durable_delivery.sqlite3");
        let coordinator = DurableDeliveryCoordinator::open(CoordinatorConfig::test(
            database_path,
            &test_code,
            sha256_hex(b"TEST_CODE_BR192_FULL_CHAIN_PARENT_OWNER"),
        ))
        .expect("open same real TEST_CODE SQLite coordinator");
        let append = DurableDeliveryImmutableAppend::for_test_code(&test_code)
            .expect("rebind same real immutable append authority");
        let recovery_at = Utc::now() + chrono::Duration::seconds(180);
        coordinator
            .reconcile_all_pending(&append, recovery_at)
            .expect("classify expired crashed attempt without resend");
        assert_eq!(
            coordinator.decision_state(&decision_identity).unwrap(),
            DecisionState::UncertainManualReview
        );
        let manual = stock_analysis::durable_delivery::ManualResolutionCommand {
            decision_identity: decision_identity.clone(),
            disposition: stock_analysis::durable_delivery::ManualDisposition::Accepted {
                receipt: Some(receipt.clone()),
            },
            operator_identity: "TEST_CODE_BR192_AUTHORIZED_OPERATOR".to_owned(),
            reason: "TEST_CODE exact retained remote receipt after accepted-process crash"
                .to_owned(),
            external_evidence: pending_bytes.clone(),
            resolved_at: recovery_at + chrono::Duration::seconds(1),
        };
        assert_eq!(
            coordinator
                .resolve_uncertain(&manual, &append)
                .expect("authorize exact retained accepted receipt"),
            DecisionState::AcceptedAuditPending
        );
        coordinator
            .reconcile_all_pending(&append, manual.resolved_at)
            .expect("append manual acceptance and terminal coordinator join");
        assert_eq!(
            coordinator.decision_state(&decision_identity).unwrap(),
            DecisionState::Delivered
        );
        coordinator
            .verify_manual_accepted_delivery(&decision_identity)
            .expect("verify terminal coordinator join");

        let database =
            rusqlite::Connection::open(namespace.path().join("durable_delivery.sqlite3"))
                .expect("open real TEST_CODE SQLite read model");
        let (attempts, sink_results, delivered_transitions, pending_outbox): (i64, i64, i64, i64) = (
            database
                .query_row(
                    "SELECT COUNT(*) FROM delivery_attempts WHERE decision_identity=?1",
                    [&decision_identity],
                    |row| row.get(0),
                )
                .unwrap(),
            database
                .query_row(
                    "SELECT COUNT(*) FROM sink_results WHERE decision_identity=?1",
                    [&decision_identity],
                    |row| row.get(0),
                )
                .unwrap(),
            database
                .query_row(
                    "SELECT COUNT(*) FROM delivery_state_events
                     WHERE decision_identity=?1 AND to_state='Delivered'",
                    [&decision_identity],
                    |row| row.get(0),
                )
                .unwrap(),
            database
                .query_row(
                    "SELECT COUNT(*) FROM immutable_audit_outbox
                     WHERE decision_identity=?1 AND append_state!='Appended'",
                    [&decision_identity],
                    |row| row.get(0),
                )
                .unwrap(),
        );
        let (
            manual_receipt,
            accepted_audit_identity,
            accepted_audit_canonical,
            accepted_audit_sha256,
            accepted_audit_ref,
        ): (Vec<u8>, String, Vec<u8>, String, String) = database
            .query_row(
                "SELECT receipt_canonical,accepted_audit_identity,
                        frozen_delivery_audit_canonical,
                        frozen_delivery_audit_sha256,accepted_audit_ref
                 FROM manual_resolutions
                 WHERE decision_identity=?1 AND disposition='Accepted'",
                [&decision_identity],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .expect("query exact manual accepted audit binding");
        let (
            delivered_audit_identity,
            delivered_audit_canonical,
            delivered_audit_sha256,
            delivered_audit_ref,
        ): (String, Vec<u8>, String, String) = database
            .query_row(
                "SELECT o.audit_identity,o.audit_canonical,o.audit_sha256,
                        o.immutable_audit_ref
                 FROM delivery_state_events e
                 JOIN immutable_audit_outbox o ON o.audit_identity=e.audit_identity
                 WHERE e.decision_identity=?1 AND e.to_state='Delivered'
                   AND o.append_state='Appended'",
                [&decision_identity],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("query exact Delivered immutable audit binding");
        assert_eq!(attempts, 1, "two processes must share one attempt");
        assert_eq!(
            sink_results, 0,
            "crashed process must not fabricate a persisted coordinator receipt"
        );
        assert_eq!(delivered_transitions, 1);
        assert_eq!(manual_receipt, receipt_bytes);
        assert_eq!(pending_outbox, 0);

        let immutable_records = verify_real_immutable_chain(
            &namespace
                .path()
                .join("durable_delivery_audit/durable_delivery_v1.jsonl"),
        );
        assert_exact_immutable_join(
            &immutable_records,
            &accepted_audit_identity,
            "DeliveryAcceptedAudit",
            &accepted_audit_canonical,
            &accepted_audit_sha256,
            &accepted_audit_ref,
        );
        let delivered_record = assert_exact_immutable_join(
            &immutable_records,
            &delivered_audit_identity,
            "DecisionStateChanged",
            &delivered_audit_canonical,
            &delivered_audit_sha256,
            &delivered_audit_ref,
        );
        let delivered_canonical = String::from_utf8(
            hex::decode(
                delivered_record["canonical_hex"]
                    .as_str()
                    .expect("Delivered canonical_hex"),
            )
            .expect("decode Delivered canonical bytes"),
        )
        .expect("Delivered canonical bytes are UTF-8 JSON");
        assert!(
            delivered_canonical.contains(&decision_identity)
                && delivered_canonical.contains("\"to_state\":\"Delivered\""),
            "the exact SQLite-joined immutable record must be the terminal Delivered transition"
        );
    }

    const FOREIGN_CWD_CHILD_ENV: &str = "BR192_RUNTIME_FOREIGN_CWD_CHILD";
    const FOREIGN_CWD_CHILD_TEST_CODE_ENV: &str = "BR192_RUNTIME_FOREIGN_CWD_TEST_CODE";
    const FOREIGN_CWD_CHILD_PATH_ENV: &str = "BR192_RUNTIME_FOREIGN_CWD_PATH";
    const FOREIGN_CWD_CHILD_TEST: &str =
        "durable_delivery_runtime::tests::TEST_CODE_br192_runtime_foreign_cwd_child";

    fn snapshot_tree(root: &std::path::Path) -> Option<Vec<(std::path::PathBuf, u64, u64, u64)>> {
        use std::os::unix::fs::MetadataExt;

        fn visit(
            base: &std::path::Path,
            path: &std::path::Path,
            rows: &mut Vec<(std::path::PathBuf, u64, u64, u64)>,
        ) {
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::symlink_metadata(path).expect("snapshot production object");
            rows.push((
                path.strip_prefix(base)
                    .expect("snapshot path beneath production root")
                    .to_path_buf(),
                metadata.dev(),
                metadata.ino(),
                metadata.len(),
            ));
            if metadata.file_type().is_dir() {
                let mut children = std::fs::read_dir(path)
                    .expect("read production snapshot directory")
                    .map(|entry| entry.expect("read production snapshot entry").path())
                    .collect::<Vec<_>>();
                children.sort();
                for child in children {
                    visit(base, &child, rows);
                }
            }
        }

        let metadata = match std::fs::symlink_metadata(root) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => panic!("snapshot production root {}: {error}", root.display()),
        };
        let mut rows = vec![(
            std::path::PathBuf::new(),
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
        )];
        if metadata.file_type().is_dir() {
            let mut children = std::fs::read_dir(root)
                .expect("read production snapshot root")
                .map(|entry| entry.expect("read production snapshot entry").path())
                .collect::<Vec<_>>();
            children.sort();
            for child in children {
                visit(root, &child, &mut rows);
            }
        }
        Some(rows)
    }

    #[test]
    #[ignore = "isolated child invoked by the foreign-CWD parent regression"]
    #[allow(non_snake_case)]
    fn TEST_CODE_br192_runtime_foreign_cwd_child() {
        if std::env::var_os(FOREIGN_CWD_CHILD_ENV).is_none() {
            return;
        }
        let test_code =
            std::env::var(FOREIGN_CWD_CHILD_TEST_CODE_ENV).expect("foreign-CWD child TEST_CODE");
        let foreign_cwd = std::path::PathBuf::from(
            std::env::var_os(FOREIGN_CWD_CHILD_PATH_ENV).expect("foreign-CWD child path"),
        );
        assert_eq!(
            std::env::current_dir().expect("foreign child cwd"),
            foreign_cwd
        );
        let state = build_runtime_state(&RuntimeNamespace::Test {
            test_code: test_code.clone(),
        })
        .expect("bind runtime from a foreign CWD");
        assert_eq!(
            state.namespace,
            RuntimeNamespace::Test {
                test_code: test_code.clone(),
            }
        );
        assert!(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("data/test")
                .join(&test_code)
                .join("durable_delivery.sqlite3")
                .is_file(),
            "coordinator must anchor the relative test path under the manifest root"
        );
        assert!(
            !foreign_cwd.join("data").exists(),
            "relative caller path must not create a second foreign-CWD authority"
        );
    }

    #[test]
    fn br192_runtime_foreign_cwd_anchors_sqlite_and_does_not_touch_production() {
        let test_code = format!(
            "TEST_CODE_RUNTIME_FOREIGN_CWD_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        );
        let namespace = TestNamespaceDir::new(&test_code);
        let foreign_cwd = namespace.path().join("foreign_cwd");
        std::fs::create_dir(&foreign_cwd).expect("create unrelated foreign CWD");
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let production_roots = [
            manifest.join("data/durable_delivery.sqlite3"),
            manifest.join("data/durable_delivery_audit"),
            manifest.join("data/push_log"),
            manifest.join("data/event_audit"),
        ];
        let before = production_roots
            .iter()
            .map(|root| snapshot_tree(root))
            .collect::<Vec<_>>();

        let output = Command::new(std::env::current_exe().expect("current monitor test binary"))
            .args([
                "--ignored",
                "--exact",
                FOREIGN_CWD_CHILD_TEST,
                "--nocapture",
            ])
            .current_dir(&foreign_cwd)
            .env(FOREIGN_CWD_CHILD_ENV, "1")
            .env(FOREIGN_CWD_CHILD_TEST_CODE_ENV, &test_code)
            .env(FOREIGN_CWD_CHILD_PATH_ENV, &foreign_cwd)
            .env("STOCK_ENV_MODE", "test")
            .env("V10_DRY_RUN_PUSH", "1")
            .env("DURABLE_DELIVERY_TEST_CODE", &test_code)
            .env_remove("PUSH_LOG_DIR")
            .output()
            .expect("run foreign-CWD runtime child");
        assert!(
            output.status.success(),
            "foreign-CWD runtime child failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(namespace.path().join("durable_delivery.sqlite3").is_file());
        assert!(!foreign_cwd.join("data").exists());
        let after = production_roots
            .iter()
            .map(|root| snapshot_tree(root))
            .collect::<Vec<_>>();
        assert_eq!(
            before, after,
            "TEST_CODE foreign-CWD runtime must not create, remove, or replace production artifacts"
        );
    }

    #[test]
    fn br192_main_eagerly_binds_runtime_artifacts_exactly_once_before_sink_init() {
        let source = include_str!("main.rs");
        let eager_call = "durable_delivery_runtime::eager_bind_runtime_artifacts()";
        assert_eq!(source.matches(eager_call).count(), 1);
        let preflight = source
            .find("let audit_preflight =")
            .expect("BR-144 preflight remains in startup");
        let eager = source.find(eager_call).expect("BR-192 eager bind call");
        let sink_init = source
            .find("let _sink_count = l6_sink::sink_count();")
            .expect("sink initialization remains in startup");
        assert!(
            preflight < eager && eager < sink_init,
            "eager capability bind must occur after BR-144 preflight and before sink initialization"
        );
    }

    #[test]
    fn br192_internal_binding_uses_exact_canonical_source_hash() {
        let binding = CountedDeliveryBinding::new(
            NaiveDate::from_ymd_opt(2026, 7, 30).unwrap(),
            "TEST_CODE_SCHEDULE_OCCURRENCE",
            b"source-binding".to_vec(),
            CountedDeliveryScope::Ticket {
                instrument: InstrumentId::new(
                    Exchange::Shanghai,
                    "TEST_CODE_600000",
                    AssetClass::Equity,
                )
                .unwrap(),
            },
            subject_hash(),
            CountedDeliveryOrigin::InternalDurable,
            None,
            true,
        )
        .unwrap();

        assert_eq!(
            binding.source_evidence_fingerprint(),
            "b557d393e87ce7d6160a323bba5978ea2347f264308eef8b03c12d38bac2d2cd"
        );
        let envelope =
            envelope_from_binding(binding, PushKind::HoldingPlan, "counted body", None).unwrap();
        assert_eq!(envelope.scope_key, "SHANGHAI:EQUITY:TEST_CODE_600000");
        assert_eq!(
            envelope.schedule_occurrence_identity,
            "TEST_CODE_SCHEDULE_OCCURRENCE"
        );
        assert_eq!(envelope.source_binding_canonical, b"source-binding");
        assert_eq!(
            envelope.source_evidence_fingerprint,
            "b557d393e87ce7d6160a323bba5978ea2347f264308eef8b03c12d38bac2d2cd"
        );
        assert!(envelope.provider_observed_at.is_none());
        assert!(envelope.provider_as_of.is_none());
        assert!(envelope.original_batch_ids.is_empty());
        assert!(envelope.retry_authorized);
    }

    #[test]
    fn br192_provider_binding_preserves_optional_metadata_and_batch_order() {
        let binding = CountedDeliveryBinding::new(
            NaiveDate::from_ymd_opt(2026, 7, 30).unwrap(),
            "TEST_CODE_PROVIDER_OCCURRENCE",
            b"source-binding".to_vec(),
            CountedDeliveryScope::Global,
            subject_hash(),
            CountedDeliveryOrigin::Provider {
                observed_at: Some(
                    DateTime::parse_from_rfc3339("2026-07-30T15:36:00+08:00")
                        .unwrap()
                        .with_timezone(&Utc),
                ),
                as_of: None,
                ordered_batch_ids: vec![
                    "TEST_CODE_BATCH_VOLUME".to_owned(),
                    "TEST_CODE_BATCH_FLOW".to_owned(),
                ],
            },
            None,
            false,
        )
        .unwrap();

        let envelope =
            envelope_from_binding(binding, PushKind::ReviewMarket, "counted body", None).unwrap();
        assert_eq!(envelope.scope_key, "GLOBAL");
        assert_eq!(
            envelope.provider_observed_at.as_deref(),
            Some("2026-07-30T07:36:00+00:00")
        );
        assert!(envelope.provider_as_of.is_none());
        assert_eq!(
            envelope.original_batch_ids,
            vec![
                "TEST_CODE_BATCH_VOLUME".to_owned(),
                "TEST_CODE_BATCH_FLOW".to_owned()
            ]
        );
    }

    #[test]
    fn br192_binding_rejects_non_hash_subject_and_empty_provider_batch_id() {
        let invalid_subject = CountedDeliveryBinding::new(
            NaiveDate::from_ymd_opt(2026, 7, 30).unwrap(),
            "TEST_CODE_OCCURRENCE",
            b"source-binding".to_vec(),
            CountedDeliveryScope::Global,
            "not-a-hash",
            CountedDeliveryOrigin::InternalDurable,
            None,
            false,
        )
        .unwrap_err();
        assert_eq!(
            invalid_subject,
            "delivery_subject_hash must be lowercase SHA-256 hex"
        );

        let empty_batch = CountedDeliveryBinding::new(
            NaiveDate::from_ymd_opt(2026, 7, 30).unwrap(),
            "TEST_CODE_OCCURRENCE",
            b"source-binding".to_vec(),
            CountedDeliveryScope::Global,
            subject_hash(),
            CountedDeliveryOrigin::Provider {
                observed_at: None,
                as_of: None,
                ordered_batch_ids: vec![String::new()],
            },
            None,
            false,
        )
        .unwrap_err();
        assert_eq!(empty_batch, "provider batch identities must not be empty");
    }

    #[test]
    #[serial_test::serial(cooldown_memo)]
    fn br192_each_test_guard_owns_one_stable_physical_runtime_namespace() {
        let (first_code, first_state, first_append_root) = {
            let _guard = crate::TestEnvGuard::dry_run_non_quiet();
            let test_code =
                std::env::var("DURABLE_DELIVERY_TEST_CODE").expect("first TEST_CODE namespace");
            let state = runtime_state().expect("first isolated runtime");
            let same_state = runtime_state().expect("same guard reuses runtime");
            assert!(Arc::ptr_eq(&state, &same_state));
            let append_root = state.append.base_dir().to_path_buf();
            let test_namespace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("data/test")
                .join(&test_code);
            assert_eq!(
                append_root,
                test_namespace_root.join("durable_delivery_audit")
            );
            assert!(test_namespace_root
                .join("durable_delivery.sqlite3")
                .is_file());
            (test_code, state, append_root)
        };

        let (second_code, second_state, second_append_root) = {
            let _guard = crate::TestEnvGuard::dry_run_non_quiet();
            let test_code =
                std::env::var("DURABLE_DELIVERY_TEST_CODE").expect("second TEST_CODE namespace");
            let state = runtime_state().expect("second isolated runtime");
            (
                test_code,
                Arc::clone(&state),
                state.append.base_dir().to_path_buf(),
            )
        };

        assert_ne!(first_code, second_code);
        assert_ne!(first_append_root, second_append_root);
        assert!(!Arc::ptr_eq(&first_state, &second_state));
    }

    #[test]
    fn br192_test_code_cannot_escape_its_physical_namespace() {
        let error =
            validate_test_code("TEST_CODE/../../prod").expect_err("path traversal rejected");
        assert!(error.contains("path-safe"));
    }

    #[test]
    fn br192_cached_process_runtime_rejects_namespace_switch() {
        let cache = OnceLock::<RuntimeCacheEntry<u8>>::new();
        let build_calls = std::cell::Cell::new(0_usize);
        let production = runtime_from_cache(&cache, RuntimeNamespace::Production, |_| {
            build_calls.set(build_calls.get() + 1);
            Ok(Arc::new(7_u8))
        })
        .expect("initialize production runtime");
        assert_eq!(*production, 7);
        let same_production = runtime_from_cache(&cache, RuntimeNamespace::Production, |_| {
            build_calls.set(build_calls.get() + 1);
            Ok(Arc::new(8_u8))
        })
        .expect("reuse production runtime");
        assert!(Arc::ptr_eq(&production, &same_production));
        assert_eq!(build_calls.get(), 1);

        let error = runtime_from_cache(
            &cache,
            RuntimeNamespace::Test {
                test_code: "TEST_CODE_NAMESPACE_SWITCH".to_owned(),
            },
            |_| {
                build_calls.set(build_calls.get() + 1);
                Ok(Arc::new(9_u8))
            },
        )
        .expect_err("cached production runtime must reject a test namespace");

        assert_eq!(
            error,
            "BR-192 durable runtime namespace mismatch: bound=production requested=test:TEST_CODE_NAMESPACE_SWITCH"
        );
        assert_eq!(
            build_calls.get(),
            1,
            "namespace mismatch must not invoke a replacement builder"
        );
    }

    fn authoritative_test_request(label: &str) -> AuthoritativeDeliveryRequest {
        let rendered_content = format!("TEST_CODE_BOUND_SINK_{label}").into_bytes();
        AuthoritativeDeliveryRequest {
            decision_identity: sha256_hex(format!("decision:{label}").as_bytes()),
            attempt_identity: sha256_hex(format!("attempt:{label}").as_bytes()),
            fence_token: 1,
            push_kind: DurablePushKind::HoldingEvent,
            stable_template_id: DurablePushKind::HoldingEvent
                .stable_template_id()
                .to_owned(),
            rendered_content_sha256: sha256_hex(&rendered_content),
            rendered_content,
        }
    }

    #[test]
    #[serial_test::serial(cooldown_memo)]
    fn br192_production_bound_sink_rejects_later_test_environment() {
        let _env_guard = crate::TestEnvGuard::capture(&[
            "STOCK_ENV_MODE",
            "V10_DRY_RUN_PUSH",
            "DURABLE_DELIVERY_TEST_CODE",
            "PUSH_LOG_DIR",
        ]);
        std::env::set_var("STOCK_ENV_MODE", "prod");
        std::env::remove_var("V10_DRY_RUN_PUSH");
        std::env::remove_var("DURABLE_DELIVERY_TEST_CODE");
        std::env::remove_var("PUSH_LOG_DIR");
        let bound_fixture_code = format!(
            "TEST_CODE_BOUND_PRODUCTION_WRITER_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        );
        let bound_fixture = TestNamespaceDir::new(&bound_fixture_code);
        let production_bound_sink = MagiclawAuthoritativeSink::from_test_artifacts(
            RuntimeNamespace::Production,
            crate::notify::PinnedPushLogWriter::for_test_anchor(
                "production",
                bound_fixture.path(),
                std::path::Path::new("push_log"),
            )
            .expect("bind production-semantic test push-log"),
            stock_analysis::event::AuditDispatcher::for_test_code(&bound_fixture_code)
                .expect("bind production-semantic TEST_CODE event audit"),
        );

        let test_code = format!(
            "TEST_CODE_BOUND_PRODUCTION_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        );
        let namespace_dir = TestNamespaceDir::new(&test_code);
        std::env::set_var("STOCK_ENV_MODE", "test");
        std::env::set_var("V10_DRY_RUN_PUSH", "1");
        std::env::set_var("DURABLE_DELIVERY_TEST_CODE", &test_code);
        let push_log_root = namespace_dir.path().join("push_log");
        std::env::set_var("PUSH_LOG_DIR", &push_log_root);

        let result =
            production_bound_sink.deliver(&authoritative_test_request("PRODUCTION_TO_TEST"));

        assert!(
            matches!(result, AuthoritativeSinkResult::Rejected(_)),
            "a production-bound sink must fail closed after an environment switch; \
             it must not synthesize a TEST_CODE receipt: {result:?}"
        );
        assert!(
            !push_log_root.exists(),
            "namespace mismatch must be rejected before push-log persistence"
        );
    }

    #[test]
    #[serial_test::serial(cooldown_memo)]
    fn br192_test_bound_sink_rejects_a_different_current_test_code() {
        let _env_guard = crate::TestEnvGuard::capture(&[
            "STOCK_ENV_MODE",
            "V10_DRY_RUN_PUSH",
            "DURABLE_DELIVERY_TEST_CODE",
            "PUSH_LOG_DIR",
        ]);
        let bound_test_code = format!(
            "TEST_CODE_BOUND_A_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        );
        std::env::set_var("STOCK_ENV_MODE", "test");
        std::env::set_var("V10_DRY_RUN_PUSH", "1");
        std::env::set_var("DURABLE_DELIVERY_TEST_CODE", &bound_test_code);
        let test_bound_sink = MagiclawAuthoritativeSink::bind(RuntimeNamespace::Test {
            test_code: bound_test_code,
        })
        .expect("bind TEST_CODE push-log writer");

        let current_test_code = format!(
            "TEST_CODE_BOUND_B_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        );
        let namespace_dir = TestNamespaceDir::new(&current_test_code);
        std::env::set_var("DURABLE_DELIVERY_TEST_CODE", &current_test_code);
        let push_log_root = namespace_dir.path().join("push_log");
        std::env::set_var("PUSH_LOG_DIR", &push_log_root);

        let result = test_bound_sink.deliver(&authoritative_test_request("TEST_A_TO_TEST_B"));

        assert!(
            matches!(result, AuthoritativeSinkResult::Rejected(_)),
            "a test-bound sink must fail closed when the current TEST_CODE differs; \
             it must not accept under the replacement namespace: {result:?}"
        );
        assert!(
            !push_log_root.exists(),
            "test namespace mismatch must be rejected before push-log persistence"
        );
    }

    #[test]
    fn br192_runtime_never_requeues_an_applied_schedule_hydration_after_restart() {
        let test_code = format!(
            "TEST_CODE_HYDRATION_QUEUE_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        );
        let _namespace_dir = TestNamespaceDir::new(&test_code);
        let coordinator = DurableDeliveryCoordinator::open(CoordinatorConfig::test(
            std::path::PathBuf::from("data/test")
                .join(&test_code)
                .join("durable_delivery.sqlite3"),
            &test_code,
            format!("owner-{test_code}-0123456789abcdef"),
        ))
        .expect("open test coordinator");
        let state = RuntimeState {
            namespace: RuntimeNamespace::Test {
                test_code: test_code.clone(),
            },
            coordinator: Arc::new(coordinator),
            append: Arc::new(
                DurableDeliveryImmutableAppend::for_test_code(&test_code)
                    .expect("bind exact TEST_CODE immutable append"),
            ),
            sink: Arc::new(
                MagiclawAuthoritativeSink::bind(RuntimeNamespace::Test {
                    test_code: test_code.clone(),
                })
                .expect("bind TEST_CODE push-log writer"),
            ),
            counted_delivery_critical_section: Mutex::new(()),
            producer_ready: AtomicBool::new(false),
            schedule_hydrations: Mutex::new(Vec::new()),
            queued_schedule_hydration_ids: Mutex::new(std::collections::BTreeSet::new()),
        };
        let pending = ScheduleHydration {
            decision_identity: "TEST_CODE_DECISION_PENDING".to_owned(),
            task_identity: "TEST_CODE_TASK_PENDING".to_owned(),
            transition_identity: "TEST_CODE_TRANSITION_PENDING".to_owned(),
            transition_canonical: b"TEST_CODE_TRANSITION_CANONICAL_PENDING".to_vec(),
            transition_sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .to_owned(),
            transition_basis_canonical: b"TEST_CODE_TRANSITION_BASIS_PENDING".to_vec(),
            transition_basis_sha256:
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
            immutable_audit_ref: "TEST_CODE_IMMUTABLE_REF_PENDING".to_owned(),
            hydration_state: ScheduleHydrationState::Pending,
        };
        let mut applied = pending.clone();
        applied.task_identity = "TEST_CODE_TASK_APPLIED".to_owned();
        applied.transition_identity = "TEST_CODE_TRANSITION_APPLIED".to_owned();
        applied.hydration_state = ScheduleHydrationState::Applied;

        queue_hydrations(&state, &[applied.clone(), pending.clone()])
            .expect("queue pending hydration only");
        assert_eq!(
            pending_hydrations(&state).expect("read queued hydrations"),
            vec![pending]
        );

        let restarted_queue = unique_pending_hydrations(vec![applied]);
        assert!(
            restarted_queue.is_empty(),
            "an Applied database projection must not be hydrated into scheduler memory again"
        );
    }

    #[test]
    fn br192_runtime_acknowledges_only_consumed_date_and_restart_retains_foreign_date() {
        let test_code = format!(
            "TEST_CODE_HYDRATION_DATES_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        );
        let _namespace_dir = TestNamespaceDir::new(&test_code);
        let database_path = std::path::PathBuf::from("data/test")
            .join(&test_code)
            .join("durable_delivery.sqlite3");
        let state = RuntimeState {
            namespace: RuntimeNamespace::Test {
                test_code: test_code.clone(),
            },
            coordinator: Arc::new(
                DurableDeliveryCoordinator::open(CoordinatorConfig::test(
                    &database_path,
                    &test_code,
                    format!("owner-first-{test_code}-0123456789abcdef"),
                ))
                .expect("open first test coordinator"),
            ),
            append: Arc::new(
                DurableDeliveryImmutableAppend::for_test_code(&test_code)
                    .expect("bind first exact TEST_CODE immutable append"),
            ),
            sink: Arc::new(AcceptingHydrationTestSink),
            counted_delivery_critical_section: Mutex::new(()),
            producer_ready: AtomicBool::new(false),
            schedule_hydrations: Mutex::new(Vec::new()),
            queued_schedule_hydration_ids: Mutex::new(std::collections::BTreeSet::new()),
        };
        let consumed =
            deliver_hydration(&state, &hydration_envelope("CONSUMED_DATE", "2026-07-29"));
        let foreign = deliver_hydration(&state, &hydration_envelope("FOREIGN_DATE", "2026-07-30"));
        queue_hydrations(&state, &[consumed.clone(), foreign.clone()])
            .expect("queue both pending business dates");

        acknowledge_schedule_hydrations_blocking(
            &state,
            &std::collections::BTreeSet::from([consumed.transition_identity.clone()]),
            Utc::now(),
        )
        .expect("durably acknowledge only the consumed business date");
        assert_eq!(
            pending_hydrations(&state).expect("read retained foreign hydration"),
            vec![foreign.clone()]
        );

        let restarted = RuntimeState {
            namespace: RuntimeNamespace::Test {
                test_code: test_code.clone(),
            },
            coordinator: Arc::new(
                DurableDeliveryCoordinator::open(CoordinatorConfig::test(
                    &database_path,
                    &test_code,
                    format!("owner-restart-{test_code}-0123456789abcdef"),
                ))
                .expect("open restarted test coordinator"),
            ),
            append: Arc::new(
                DurableDeliveryImmutableAppend::for_test_code(&test_code)
                    .expect("bind restarted exact TEST_CODE immutable append"),
            ),
            sink: Arc::new(AcceptingHydrationTestSink),
            counted_delivery_critical_section: Mutex::new(()),
            producer_ready: AtomicBool::new(false),
            schedule_hydrations: Mutex::new(Vec::new()),
            queued_schedule_hydration_ids: Mutex::new(std::collections::BTreeSet::new()),
        };
        let restart_summary = restarted
            .coordinator
            .reconcile_all_pending(restarted.append.as_ref(), Utc::now())
            .expect("restart reconciliation");
        let restart_pending = unique_pending_hydrations(restart_summary.schedule_hydrations);
        assert_eq!(restart_pending, vec![foreign.clone()]);
        queue_hydrations(&restarted, &restart_pending).expect("rehydrate foreign date only");
        assert_eq!(
            pending_hydrations(&restarted).expect("read restarted queue"),
            vec![foreign]
        );
    }
}

/// Read the already bound owners only. A report cannot lazy-open or migrate a
/// runtime, reconcile facts, or create an append/sink attempt.
pub(super) async fn log_prediction_outcome_report() {
    let namespace = match resolve_runtime_namespace() {
        Ok(namespace) => namespace,
        Err(_) => {
            log::warn!("[OutcomeTracker] unavailable reason=runtime_namespace");
            return;
        }
    };
    let cached = match health::cached_state(&namespace) {
        Ok(state) => state,
        Err(_) => {
            log::warn!("[OutcomeTracker] unavailable reason=runtime_cache");
            return;
        }
    };
    let result = tokio::task::spawn_blocking(move || {
        let db = stock_analysis::database::DatabaseManager::try_get()
            .ok_or("outcome_prediction_db_absent")?;
        stock_analysis::monitor::prediction::OutcomeTracker::new(
            db,
            cached.as_ref().map(|state| state.coordinator.as_ref()),
        )
        .read_daily_weekly()
    })
    .await;
    match result {
        Ok(Ok(report)) => log::info!("{}", report.render()),
        Ok(Err(reason)) => log::warn!("[OutcomeTracker] unavailable reason={reason}"),
        Err(_) => log::warn!("[OutcomeTracker] unavailable reason=report_worker"),
    }
    log_news_outcome_reports().await;
}

/// Observe original cards through the already cached owner. Database reads do
/// not issue facts; files retain each content revision without overwriting old
/// reports. This worker performs no provider, sink, reconciliation or migration.
async fn log_news_outcome_reports() {
    let namespace = match resolve_runtime_namespace() {
        Ok(value) => value,
        Err(_) => return,
    };
    let cached = match health::cached_state(&namespace) {
        Ok(Some(state)) => state,
        _ => {
            log::warn!("[news-outcome] unavailable reason=original_counted_owner_absent");
            return;
        }
    };
    let result = tokio::task::spawn_blocking(move || {
        let db = stock_analysis::database::DatabaseManager::try_get()
            .ok_or("news_outcome_db_absent")?;
        let now = stock_analysis::monitor::prediction::shanghai_now();
        let through = stock_analysis::monitor::prediction::completed_session_as_of_at(now)?;
        let mut cursor: Option<String> = None;
        let mut visited = 0;
        loop {
            let dates = cached.coordinator.read_news_to_idea_business_dates(
                &through.to_string(), cursor.as_deref(), 32,
            ).map_err(|error| error.to_string())?;
            if dates.is_empty() {
                log::info!("[news-outcome] original-date scan exhausted dates={visited}; missing windows remain unresolved");
                return Ok::<(), String>(());
            }
            if visited + dates.len() > 128 {
                return Err(format!("news_outcome_date_extent_exceeded continuation_after={}", cursor.as_deref().unwrap_or("none")));
            }
            for date in &dates {
                let observed = (|| {
                    let date = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
                        .map_err(|error| error.to_string())?;
                    let report = stock_analysis::monitor::news_outcomes::read_news_outcomes(
                        db, cached.coordinator.as_ref(), date, now,
                    )?;
                    let bytes = report.render_markdown()?;
                    let path = stock_analysis::performance::report::persist_report_revision(
                        std::path::Path::new("data/news_outcome_original_cards"), date,
                        bytes.as_bytes(),
                    )?;
                    log::info!("[news-outcome] date={date} original_cards={} physically_accepted={} observations_only revision={}", report.original_cards, report.physically_accepted_cards, path.display());
                    Ok::<(), String>(())
                })();
                if let Err(reason) = observed {
                    log::warn!("[news-outcome] date={date} unavailable reason={reason}");
                }
            }
            visited += dates.len();
            cursor = dates.last().cloned();
        }
    }).await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(reason)) => log::warn!("[news-outcome] unavailable reason={reason}"),
        Err(_) => log::warn!("[news-outcome] unavailable reason=report_worker"),
    }
}
