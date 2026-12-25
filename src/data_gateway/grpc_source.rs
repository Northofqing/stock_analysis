//! data_gateway → gRPC bridge for the remote market-data provider host.
//! `GRPC_MARKET_ADDR` selects the server address and defaults to
//! `http://127.0.0.1:18082`.
//!
//! fail-closed: 服务端不可达 / 证据链缺失 → GatewayError::unavailable
//! (retryable=true) 或 invalid_evidence, 绝不静默回退 library。
//!
//! 同步方法 (realtime_quotes/daily_bars) 在 spawn_blocking 线程里调用 →
//! Handle::block_on; 纯同步线程 → 静态 BRIDGE_RUNTIME。
pub mod convert;
#[path = "grpc_source_macro_legacy.rs"]
pub(crate) mod macro_legacy;
#[path = "grpc_source_macro.rs"]
pub(crate) mod macro_queries;

// BR-251 server/client share this exact wire model without exposing the private
// benchmark acquisition module as a general construction API.
pub(crate) use super::benchmark::BenchmarkGrpcResponseWire;
pub(crate) use super::benchmark::BenchmarkRequestWire;

use crate::data_gateway::board_runtime::MembershipRequest;
use crate::data_gateway::market_capabilities::MarketSecurityIdentity;
use crate::data_gateway::outcome_daily_bars::{OutcomeTransportFailure, RawOutcomeFetch};
use crate::data_gateway::{
    board_ranking::BoardRankingFact, BlockTradeReview, BoardDirectoryFact, BoardFlowFact,
    BoardKind, BoardMembershipRecord, DragonTigerStockReview, EconomicReleaseFact,
    EventAnnouncement, ForeignExchangeFact, FuturesDeliveryFact, FuturesDeliveryPlannedFact,
    GatewayBatch, GatewayError, GeneralWebResearchBatch, GeneralWebResearchProvider,
    GlobalIndexFact, GlobalNewsProvider, GlobalNewsRecord, ImplementedCorporateAction,
    InstrumentFundFlowFact, IntradayShapeFact, MarketMinutePoint, MarketMoneyFlow, MarketOrderBook,
    MarketSecurityMetadata, NorthboundDailyFact, ProviderTopNFact, RealtimeIndexQuote,
    RealtimeMarketQuote, ResearchReportFact, SinaInstrumentNewsRecord, T0Batch, UpperLimitRecord,
};
use crate::data_provider::{consensus::ConsensusData, KlineData};
pub(crate) use crate::grpc_client::client::board_attempt::{
    BoardAttemptCompletion, BoardContinuation, BoardQuerySession, BoardTrailerMaterial,
};
use crate::grpc_client::client::{ContractProfile, GrpcMarketClient};
use crate::grpc_client::envelope::{AcquisitionProvenance, QueryResult};
use crate::grpc_client::errors::GrpcError;
use crate::grpc_client::external_pb::magic::market::v1::{
    AdmissionState as ExternalAdmissionState, Capability as ExternalCapability,
    HealthResponse as ExternalHealthResponse, Operation as ExternalOperation,
};
use crate::grpc_client::pb::magic::market::v1::{Operation, QueryRequest, QueryResponse};
use crate::grpc_contract::methods::{ExternalMethod, MethodIdentity};
use crate::market_domain::SecurityBar;
use crate::market_domain::{
    FinancialStatement, FlowInterval, InstrumentId, MarketStatistics, NorthboundChannel,
    StatementKind,
};
use crate::market_domain::{LimitPoolEntry, LimitPoolKind, ProviderId};
use chrono::{DateTime, FixedOffset, NaiveDate};
use prost::Message;
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::Mutex as AsyncMutex;

/// 桥单例缓存 (l6_sink OnceLock 模式): None = 未初始化 (首次调用时连接)。
static SOURCE: OnceLock<Mutex<Option<Arc<GrpcSource>>>> = OnceLock::new();

/// 纯同步线程 (无 tokio runtime) 的 block_on 载体。
static BRIDGE_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

const DEFAULT_ADDR: &str = "http://127.0.0.1:18082";
/// BR-243: 桥同步查询总期限。原 20s — BoardConstituents 每次下载 TDX 板块文件
/// (13-15s) 加排队/重试后逼近 20s 导致边缘超时 (CANCELLED)。放宽到 35s 与
/// 客户端 tonic deadline (client.rs .timeout(35s)) 对齐; 慢查询失败语义不变
/// (fail-closed, retryable)。
const GRPC_BRIDGE_SYNC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(35);

/// 建连阶段每一步的超时（2026-10-17 复盘 10-16 15:06 盘后卡死后加）。
///
/// 背景：`ensure_connected` 原本三处 await 全无超时，而 `local_initialization` 是
/// `Semaphore::new(1)` —— 一处卡住，后续所有 gateway 调用在 `acquire_owned()` 永久排队，
/// 导致盘后 5.5 小时定时任务全停、15:30 产业链报告漏发。
const LOCAL_INIT_PERMIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const CLIENT_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// ExternalV1 health/capability 复验有效期（2026-11-17 用户决策 2）。
///
/// 背景：`ensure_external_connected` 每次调用都持 permit 做 health + capability
/// 两个 RPC。VM 慢时（竞价/开盘边界）单次复验就把 permit 占满 10s 以上，
/// 后面所有 ExternalV1 消费者在 `acquire_owned()` 排队超时，
/// `external initialization permit 等待超过 10s` 会误伤 op61/公告/财务等
/// 与行情无关的取数（11-17 09:25:32 的整批拒绝即此）。
///
/// 折中：上次复验成功后的 30 秒内直接复用该客户端的 capability 结论，
/// 不再重复两个 RPC；超过 30 秒仍会重新 health+capability 复验，失败照旧
/// 清缓存、下次重新建连（fail-closed 语义不变）。
const EXTERNAL_VERIFY_TTL: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BenchmarkGrpcOwnership {
    ServerHandled,
    ServerAuditAppendFailed,
    ClientBeforeSend,
    OutcomeUnknown,
    ConsumerAdmissionRejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchmarkServerAuditState {
    Persisted,
    AppendFailed,
}

impl BenchmarkServerAuditState {
    pub(crate) const fn as_proto(self) -> i32 {
        match self {
            Self::Persisted => {
                crate::grpc_client::pb::magic::market::v1::BenchmarkAuditState::Persisted as i32
            }
            Self::AppendFailed => {
                crate::grpc_client::pb::magic::market::v1::BenchmarkAuditState::AppendFailed as i32
            }
        }
    }

    fn from_proto(value: i32) -> Option<Self> {
        match crate::grpc_client::pb::magic::market::v1::BenchmarkAuditState::try_from(value)
            .ok()?
        {
            crate::grpc_client::pb::magic::market::v1::BenchmarkAuditState::Persisted => {
                Some(Self::Persisted)
            }
            crate::grpc_client::pb::magic::market::v1::BenchmarkAuditState::AppendFailed => {
                Some(Self::AppendFailed)
            }
            crate::grpc_client::pb::magic::market::v1::BenchmarkAuditState::Unspecified => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BenchmarkServerFailureSpec {
    audit_outcome: &'static str,
    reason_code: &'static str,
    retryable: bool,
    audit_state: BenchmarkServerAuditState,
}

const fn benchmark_server_failure_spec(
    audit_outcome: &'static str,
    reason_code: &'static str,
    retryable: bool,
    audit_state: BenchmarkServerAuditState,
) -> BenchmarkServerFailureSpec {
    BenchmarkServerFailureSpec {
        audit_outcome,
        reason_code,
        retryable,
        audit_state,
    }
}

const BENCHMARK_SERVER_FAILURES: &[BenchmarkServerFailureSpec] = &[
    benchmark_server_failure_spec(
        "unsupported",
        "benchmark_instrument_unsupported",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "unsupported",
        "benchmark_test_identity_rejected",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "invalid_request",
        "benchmark_range_reversed",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "invalid_request",
        "benchmark_time_zone_invalid",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "invalid_request",
        "benchmark_minute_range_crosses_day",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "invalid_request",
        "benchmark_minute_range_off_grid",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "unavailable",
        "benchmark_batch_empty",
        true,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "unavailable",
        "benchmark_identity_unverified",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "unavailable",
        "benchmark_time_semantics_unavailable",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "unavailable",
        "benchmark_trading_calendar_unavailable",
        true,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "unavailable",
        "benchmark_trading_calendar_unavailable",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "unavailable",
        "provider_transport",
        true,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "unavailable",
        "blocking_task_failed",
        true,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "provider_transport",
        true,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_ohlc_not_positive_finite",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_ohlc_inconsistent",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_turnover_not_finite_nonnegative",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_bar_granularity_mismatch",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_bar_outside_range",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_bar_order_or_duplicate",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_coverage_kind_mismatch",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_authoritative_days_invalid",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_daily_coverage_incomplete",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_minute_bar_invalid",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_minute_coverage_incomplete",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_page_empty_before_range",
        true,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_page_size_invalid",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_page_order_or_duplicate",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_page_did_not_advance",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_page_boundary_did_not_advance",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_short_page_before_range",
        true,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_page_offset_overflow",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_raw_time_invalid",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_datetime_conflict",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "partial",
        "benchmark_canonical_identity_unavailable",
        false,
        BenchmarkServerAuditState::Persisted,
    ),
    benchmark_server_failure_spec(
        "unavailable",
        "acquisition_audit_unavailable",
        true,
        BenchmarkServerAuditState::AppendFailed,
    ),
];

fn exact_benchmark_server_failure(
    audit_outcome: &str,
    reason_code: &str,
    retryable: bool,
    audit_state: BenchmarkServerAuditState,
) -> Option<BenchmarkServerFailureSpec> {
    BENCHMARK_SERVER_FAILURES.iter().copied().find(|spec| {
        spec.audit_outcome == audit_outcome
            && spec.reason_code == reason_code
            && spec.retryable == retryable
            && spec.audit_state == audit_state
    })
}

pub(crate) fn benchmark_server_failure_is_exact(
    audit_outcome: &str,
    reason_code: &str,
    retryable: bool,
    audit_state: BenchmarkServerAuditState,
) -> bool {
    exact_benchmark_server_failure(audit_outcome, reason_code, retryable, audit_state).is_some()
}

#[derive(Debug, Clone)]
pub(crate) struct BenchmarkGrpcFailure {
    error: GatewayError,
    ownership: BenchmarkGrpcOwnership,
    verified_receipt:
        Option<Box<crate::database::data_acquisition_audit::DataAcquisitionAuditReceipt>>,
}

impl BenchmarkGrpcFailure {
    pub(crate) const fn client_before_send(error: GatewayError) -> Self {
        Self {
            error,
            ownership: BenchmarkGrpcOwnership::ClientBeforeSend,
            verified_receipt: None,
        }
    }

    fn server_handled(error: GatewayError) -> Self {
        Self {
            error,
            ownership: BenchmarkGrpcOwnership::ServerHandled,
            verified_receipt: None,
        }
    }

    fn server_audit_append_failed(error: GatewayError) -> Self {
        Self {
            error,
            ownership: BenchmarkGrpcOwnership::ServerAuditAppendFailed,
            verified_receipt: None,
        }
    }

    fn outcome_unknown(error: GatewayError) -> Self {
        Self {
            error,
            ownership: BenchmarkGrpcOwnership::OutcomeUnknown,
            verified_receipt: None,
        }
    }

    fn consumer_admission(
        error: GatewayError,
        receipt: crate::database::data_acquisition_audit::DataAcquisitionAuditReceipt,
    ) -> Self {
        Self {
            error,
            ownership: BenchmarkGrpcOwnership::ConsumerAdmissionRejected,
            verified_receipt: Some(Box::new(receipt)),
        }
    }

    pub(crate) const fn ownership(&self) -> BenchmarkGrpcOwnership {
        self.ownership
    }

    pub(crate) fn into_error(self) -> GatewayError {
        self.error
    }

    pub(crate) const fn has_verified_receipt(&self) -> bool {
        self.verified_receipt.is_some()
    }
}

impl std::ops::Deref for BenchmarkGrpcFailure {
    type Target = GatewayError;

    fn deref(&self) -> &Self::Target {
        &self.error
    }
}

fn benchmark_transport_error(
    audit_outcome: &'static str,
    reason_code: &'static str,
    retryable: bool,
    message: impl Into<String>,
) -> GatewayError {
    GatewayError::classified(
        "GrpcBridge",
        None,
        audit_outcome,
        reason_code,
        retryable,
        message,
    )
}

fn local_benchmark_failure(error: GatewayError) -> BenchmarkGrpcFailure {
    BenchmarkGrpcFailure::client_before_send(error)
}

fn unknown_benchmark_transport_failure() -> BenchmarkGrpcFailure {
    BenchmarkGrpcFailure::outcome_unknown(benchmark_transport_error(
        "unavailable",
        "transport_outcome_unknown",
        true,
        "BenchmarkBars RPC outcome cannot be attributed to a verified server audit",
    ))
}

fn classify_benchmark_status(request_id: &str, status: tonic::Status) -> BenchmarkGrpcFailure {
    let Ok(detail) =
        crate::grpc_client::pb::magic::market::v1::BenchmarkErrorDetail::decode(status.details())
    else {
        return unknown_benchmark_transport_failure();
    };
    let Some(error_detail) = detail.error else {
        return unknown_benchmark_transport_failure();
    };
    let Some(audit_state) = BenchmarkServerAuditState::from_proto(detail.audit_state) else {
        return unknown_benchmark_transport_failure();
    };
    let Some(spec) = exact_benchmark_server_failure(
        &detail.audit_outcome,
        &error_detail.reason_code,
        error_detail.retryable,
        audit_state,
    ) else {
        return unknown_benchmark_transport_failure();
    };
    if status.code() != tonic::Code::Internal
        || error_detail.request_id != request_id
        || error_detail.operation != Operation::BenchmarkBars as i32
        || error_detail.provider != "Tdx"
    {
        return unknown_benchmark_transport_failure();
    }
    let error = GatewayError::classified(
        "GrpcBridge",
        Some(ProviderId::Tdx),
        spec.audit_outcome,
        spec.reason_code,
        spec.retryable,
        "BenchmarkBars server returned a verified typed provider failure",
    );
    match audit_state {
        BenchmarkServerAuditState::Persisted => BenchmarkGrpcFailure::server_handled(error),
        BenchmarkServerAuditState::AppendFailed => {
            BenchmarkGrpcFailure::server_audit_append_failed(error)
        }
    }
}

#[cfg(test)]
pub(crate) fn benchmark_typed_failure_for_test(error: GatewayError) -> BenchmarkGrpcFailure {
    benchmark_typed_failure_with_state_for_test(error, BenchmarkServerAuditState::Persisted)
}

#[cfg(test)]
pub(crate) fn benchmark_typed_failure_with_state_for_test(
    error: GatewayError,
    audit_state: BenchmarkServerAuditState,
) -> BenchmarkGrpcFailure {
    let request_id = "TEST_CODE_benchmark_typed_failure";
    let provider = error
        .provider()
        .map(|provider| format!("{provider:?}"))
        // Proto3 scalar strings have no presence bit: empty means absent. This
        // TEST_CODE helper preserves None so the client fails closed to an
        // unknown transport audit; it must never fabricate provider Tdx.
        .unwrap_or_default();
    let detail = crate::grpc_client::pb::magic::market::v1::BenchmarkErrorDetail {
        error: Some(crate::grpc_client::pb::magic::market::v1::ErrorDetail {
            request_id: request_id.to_owned(),
            operation: Operation::BenchmarkBars as i32,
            provider,
            reason_code: error.reason_code().to_owned(),
            retryable: error.retryable(),
            ..Default::default()
        }),
        audit_outcome: error.audit_outcome().to_owned(),
        audit_state: audit_state.as_proto(),
    };
    classify_benchmark_status(
        request_id,
        tonic::Status::with_details(
            tonic::Code::Internal,
            "TEST_CODE typed benchmark failure",
            detail.encode_to_vec().into(),
        ),
    )
}

#[cfg(test)]
pub(crate) fn benchmark_unknown_failure_for_test() -> BenchmarkGrpcFailure {
    unknown_benchmark_transport_failure()
}

fn parse_benchmark_query_response(
    request_id: &str,
    response: crate::grpc_client::pb::magic::market::v1::QueryResponse,
) -> Result<QueryResult, BenchmarkGrpcFailure> {
    crate::grpc_client::envelope::parse_query_response(
        request_id,
        Operation::BenchmarkBars,
        response,
    )
    .map_err(|_| unknown_benchmark_transport_failure())
}

async fn benchmark_bars_with_query<F, Fut>(
    request: &crate::data_gateway::BenchmarkRequest,
    query: F,
) -> Result<crate::data_gateway::review::AuditedBenchmarkBatch, BenchmarkGrpcFailure>
where
    F: FnOnce(Value) -> Fut,
    Fut: std::future::Future<Output = Result<QueryResult, BenchmarkGrpcFailure>>,
{
    benchmark_bars_with_query_and_converter(request, query, convert::benchmark_bars).await
}

async fn benchmark_bars_with_query_for_local_readmission<F, Fut>(
    request: &crate::data_gateway::BenchmarkRequest,
    query: F,
) -> Result<crate::data_gateway::review::AuditedBenchmarkBatch, BenchmarkGrpcFailure>
where
    F: FnOnce(Value) -> Fut,
    Fut: std::future::Future<Output = Result<QueryResult, BenchmarkGrpcFailure>>,
{
    benchmark_bars_with_query_and_converter(
        request,
        query,
        convert::benchmark_bars_for_local_readmission,
    )
    .await
}

async fn benchmark_bars_with_query_and_converter<F, Fut>(
    request: &crate::data_gateway::BenchmarkRequest,
    query: F,
    converter: fn(
        &crate::data_gateway::BenchmarkRequest,
        &QueryResult,
    ) -> Result<
        crate::data_gateway::review::AuditedBenchmarkBatch,
        convert::BenchmarkGrpcConversionFailure,
    >,
) -> Result<crate::data_gateway::review::AuditedBenchmarkBatch, BenchmarkGrpcFailure>
where
    F: FnOnce(Value) -> Fut,
    Fut: std::future::Future<Output = Result<QueryResult, BenchmarkGrpcFailure>>,
{
    super::benchmark::validate_production_benchmark_request(request)
        .map_err(local_benchmark_failure)?;
    let wire = BenchmarkRequestWire::try_from_request(request).map_err(local_benchmark_failure)?;
    let params = serde_json::to_value(wire).map_err(|error| {
        local_benchmark_failure(benchmark_transport_error(
            "invalid_request",
            "benchmark_request_serialize_failed",
            false,
            format!("BenchmarkBars request serialize failed: {error}"),
        ))
    })?;
    let response = query(params).await?;
    converter(request, &response).map_err(|failure| {
        let (error, receipt) = failure.into_parts();
        match receipt {
            Some(receipt) => BenchmarkGrpcFailure::consumer_admission(error, receipt),
            None => unknown_benchmark_transport_failure(),
        }
    })
}

#[cfg(test)]
pub(crate) async fn benchmark_bars_with_test_query(
    request: &crate::data_gateway::BenchmarkRequest,
    response: QueryResult,
) -> Result<crate::data_gateway::review::AuditedBenchmarkBatch, BenchmarkGrpcFailure> {
    benchmark_bars_with_query(request, |_| std::future::ready(Ok(response))).await
}

fn production_equity_instrument(code: &str) -> Result<InstrumentId, GatewayError> {
    crate::data_gateway::instrument_identity::resolve_production_equity(code, None)
        .map(|identity| identity.instrument().clone())
        .map_err(|error| GatewayError::invalid_request("GrpcExternalV1", error.to_string()))
}

fn production_equity_instruments(codes: &[String]) -> Result<Vec<InstrumentId>, GatewayError> {
    codes
        .iter()
        .map(|code| production_equity_instrument(code))
        .collect()
}

fn limit_pools_request(trading_date: NaiveDate) -> Value {
    serde_json::json!({
        "kind": "Upper",
        "trading_date": trading_date.format("%Y-%m-%d").to_string(),
        "limit": 200,
    })
}

fn instrument_news_request_params(
    instrument: &InstrumentId,
    start: NaiveDate,
    end: NaiveDate,
    limit: u32,
    captured_at: DateTime<FixedOffset>,
) -> Value {
    serde_json::json!({
        "instrument": instrument,
        "start": start.format("%Y-%m-%d").to_string(),
        "end": end.format("%Y-%m-%d").to_string(),
        "limit": limit,
        "captured_through": captured_at.to_rfc3339(),
    })
}

/// Frozen v1 projection for Board/Constituent/Dragon durable codec and replay.
/// Keep byte-for-byte historical error text and provider omission. Dedicated
/// OutcomeDailyBars transport also retains this policy; ordinary acquisitions
/// must use map_current_routed_query_error instead.
/// 服务端 Fetch 失败 (handlers.rs) 携带 ErrorDetail (provider/reason_code/retryable),
/// 客户端据此重建分类 — 不再折叠为默认 unavailable+provider=None (BR-170 pre-fix 形态)。
/// 明确错误码 (invalid_argument/unimplemented/…): 重试不会变好 → invalid_request 不重试；
/// 已退役 EconomicCalendar 保留独立的 operation_retired 分类。
fn map_legacy_durable_query_error(op: Operation, e: &GrpcError) -> GatewayError {
    if op == Operation::EconomicCalendar
        && e.details().reason_code.as_deref() == Some("operation_retired")
    {
        return GatewayError::retired_operation(
            crate::data_gateway::economic_calendar::CAPABILITY,
            Some(ProviderId::Jin10),
        );
    }
    let method = crate::grpc_contract::ops::method_name(op);
    let message = format!("gRPC {method} 查询失败: {e}");
    match e {
        // 请求/权限/能力类错误码: 服务端拒绝语义 (参数错/未实现/未认证/无权限/超限/前提失败)。
        GrpcError::InvalidArgument { .. }
        | GrpcError::Unimplemented { .. }
        | GrpcError::PermissionDenied { .. }
        | GrpcError::Unauthenticated { .. }
        | GrpcError::ResourceExhausted { .. }
        | GrpcError::FailedPrecondition { .. } => {
            GatewayError::invalid_request("GrpcBridge", message)
        }
        // Fetch 失败 (Internal + ErrorDetail) 与传输类 (Unavailable/DeadlineExceeded/Unknown):
        // 从 detail 恢复 provider/reason_code/retryable, 保真重建分类。
        _ => {
            let d = e.details();
            let provider = d
                .provider
                .as_deref()
                .and_then(|s| convert::parse_provider(s).ok());
            let reason_code = d.reason_code.as_deref().unwrap_or("no_verified_batch");
            let retryable = d.retryable.unwrap_or(true);
            GatewayError::classified(
                "GrpcBridge",
                provider,
                "unavailable",
                reason_code_static(reason_code),
                retryable,
                message,
            )
        }
    }
}

/// Current ordinary acquisition policy: retain wire attribution without
/// changing the frozen classification, retryability or historical decoder.
fn map_current_routed_query_error(op: Operation, error: &GrpcError) -> GatewayError {
    let legacy = map_legacy_durable_query_error(op, error);
    // Dedicated outcome transport/receipt is not an ordinary routed product.
    if op == Operation::OutcomeDailyBars {
        return legacy;
    }
    // An explicit, non-retryable server contract refusal is distinct from a
    // temporarily unavailable provider. The frozen durable v1 projection above
    // is unchanged; only current ordinary acquisitions use this typed detail.
    if matches!(error, GrpcError::Internal { .. })
        && error.details().reason_code.as_deref() == Some("unsupported_contract")
        && error.details().retryable == Some(false)
    {
        return GatewayError::classified(
            legacy.capability(),
            error
                .details()
                .provider
                .as_deref()
                .and_then(|name| convert::parse_provider(name).ok()),
            "unsupported",
            "unsupported_contract",
            false,
            legacy.message(),
        );
    }
    GatewayError::classified(
        legacy.capability(),
        error
            .details()
            .provider
            .as_deref()
            .and_then(|name| convert::parse_provider(name).ok()),
        legacy.audit_outcome(),
        legacy.reason_code(),
        legacy.retryable(),
        legacy.message(),
    )
}

pub(crate) fn map_external_connection_error(error: GrpcError) -> GatewayError {
    map_external_connection_error_ref(&error)
}

pub(crate) fn map_external_connection_error_ref(error: &GrpcError) -> GatewayError {
    let details = error.details();
    let provider = details
        .provider
        .as_deref()
        .and_then(|value| convert::parse_provider(value).ok());
    let fixed_non_retryable = matches!(
        &error,
        GrpcError::InvalidArgument { .. }
            | GrpcError::Unauthenticated { .. }
            | GrpcError::PermissionDenied { .. }
            | GrpcError::Unimplemented { .. }
            | GrpcError::FailedPrecondition { .. }
    );
    let default_reason = match &error {
        GrpcError::InvalidArgument { .. } => "external_bundle_invalid",
        GrpcError::Unauthenticated { .. } => "external_authentication_failed",
        GrpcError::PermissionDenied { .. } => "external_permission_denied",
        GrpcError::Unimplemented { .. } | GrpcError::FailedPrecondition { .. } => {
            "external_contract_unavailable"
        }
        GrpcError::ResourceExhausted { .. }
        | GrpcError::DeadlineExceeded { .. }
        | GrpcError::Unavailable { .. } => "external_transport_unavailable",
        GrpcError::Internal { .. } | GrpcError::Unknown { .. } => "external_connection_failed",
    };
    let reason_code = details
        .reason_code
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(reason_code_static)
        .unwrap_or(default_reason);
    let retryable = if fixed_non_retryable {
        false
    } else {
        details.retryable.unwrap_or(matches!(
            &error,
            GrpcError::ResourceExhausted { .. }
                | GrpcError::DeadlineExceeded { .. }
                | GrpcError::Unavailable { .. }
        ))
    };
    let message = details
        .diagnostic_message
        .as_ref()
        .map(|diagnostic| diagnostic.as_str())
        .map(|diagnostic| {
            format!("ExternalV1 client-bundle 连接或 readiness 检查失败: {diagnostic}")
        })
        .unwrap_or_else(|| "ExternalV1 client-bundle 连接或 readiness 检查失败".to_owned());
    GatewayError::classified(
        "GrpcExternalV1",
        provider,
        "unavailable",
        reason_code,
        retryable,
        message,
    )
}

pub(crate) fn map_external_query_error(operation: Operation, error: &GrpcError) -> GatewayError {
    map_external_query_error_named(&format!("{operation:?}"), error)
}

fn map_external_query_error_named(operation: &str, error: &GrpcError) -> GatewayError {
    let details = error.details();
    let provider = details
        .provider
        .as_deref()
        .and_then(|value| convert::parse_provider(value).ok());
    let fixed_non_retryable = matches!(
        error,
        GrpcError::InvalidArgument { .. }
            | GrpcError::Unauthenticated { .. }
            | GrpcError::PermissionDenied { .. }
            | GrpcError::Unimplemented { .. }
    );
    let retryable = if fixed_non_retryable {
        false
    } else {
        details.retryable.unwrap_or(matches!(
            error,
            GrpcError::ResourceExhausted { .. }
                | GrpcError::DeadlineExceeded { .. }
                | GrpcError::Unavailable { .. }
        ))
    };
    let reason_code = details
        .reason_code
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(reason_code_static)
        .unwrap_or(if fixed_non_retryable {
            "external_query_rejected"
        } else {
            "external_query_unavailable"
        });
    let message = details
        .diagnostic_message
        .as_ref()
        .map(|diagnostic| diagnostic.as_str())
        .map(|diagnostic| format!("ExternalV1 {operation} 查询失败: {diagnostic}"))
        .unwrap_or_else(|| format!("ExternalV1 {operation} 查询失败"));
    GatewayError::classified(
        "GrpcExternalV1",
        provider,
        if fixed_non_retryable {
            "invalid_request"
        } else if matches!(error, GrpcError::FailedPrecondition { .. }) {
            "partial"
        } else {
            "unavailable"
        },
        reason_code,
        retryable,
        message,
    )
}

fn require_external_capability_family(
    capabilities: &[ExternalCapability],
    family: &str,
    operations: &[ExternalOperation],
) -> Result<(), GatewayError> {
    let matching = capabilities
        .iter()
        .filter(|capability| {
            operations
                .iter()
                .filter_map(|operation| ExternalMethod::try_from_operation(*operation).ok())
                .any(|method| ExternalMethod::try_from_raw(capability.operation) == Ok(method))
        })
        .collect::<Vec<_>>();
    if matching.iter().any(|capability| {
        capability.repository_admission == ExternalAdmissionState::Admitted as i32
            && capability.runtime_available
    }) {
        return Ok(());
    }

    let (outcome, reason_code, retryable, detail) = if matching.is_empty() {
        (
            "invalid_request",
            "external_capability_missing",
            false,
            "服务端没有发布该语义族合同",
        )
    } else if !matching.iter().any(|capability| {
        capability.repository_admission == ExternalAdmissionState::Admitted as i32
    }) {
        (
            "invalid_request",
            "external_capability_unadmitted",
            false,
            "该语义族只有未准入或诊断能力",
        )
    } else {
        (
            "unavailable",
            "external_capability_runtime_unavailable",
            true,
            "已准入语义族的 runtime provider 暂不可用",
        )
    };
    Err(GatewayError::classified(
        "GrpcExternalV1",
        None,
        outcome,
        reason_code,
        retryable,
        format!("ExternalV1 {family}: {detail}"),
    ))
}

pub(crate) fn require_external_capability(
    capabilities: &[ExternalCapability],
    method: ExternalMethod,
) -> Result<(), GatewayError> {
    let operation = method.native_operation();
    let family = format!("{operation:?}");
    require_external_capability_family(capabilities, &family, std::slice::from_ref(&operation))
}

fn known_external_method(operation: ExternalOperation) -> ExternalMethod {
    ExternalMethod::try_from_operation(operation)
        .expect("known External generated operation is nonzero")
}

fn external_query_method(operation: Operation) -> Result<ExternalMethod, GatewayError> {
    match MethodIdentity::from_client_operation(ContractProfile::ExternalV1, operation) {
        Ok(MethodIdentity::External(method)) => Ok(method),
        _ => Err(GatewayError::classified(
            "GrpcExternalV1",
            None,
            "invalid_request",
            "external_contract_rejected",
            false,
            "ExternalV1 无此 op（本地专有 op：CHAIN_BATCH/BENCHMARK_BARS）",
        )),
    }
}

pub(crate) fn require_external_health_qualified(
    response: &ExternalHealthResponse,
) -> Result<(), GatewayError> {
    crate::grpc_client::build_identity::qualify_public_health(response)
        .map_err(map_external_build_identity_error)
}

pub(crate) fn map_external_build_identity_error(
    error: crate::grpc_client::build_identity::BuildIdentityError,
) -> GatewayError {
    use crate::grpc_client::build_identity::BuildIdentityError;
    let (outcome, reason_code, retryable) = match error {
        BuildIdentityError::NotReady => ("unavailable", "external_health_not_ready", true),
        BuildIdentityError::ExpectedIdentityUnavailable => (
            "invalid_request",
            "external_expected_identity_missing",
            false,
        ),
        _ => (
            "invalid_evidence",
            "external_build_identity_unverified",
            false,
        ),
    };
    let message = if matches!(error, BuildIdentityError::NotReady) {
        "ExternalV1 health 未达到 live+ready".to_owned()
    } else {
        format!("ExternalV1 health qualification failed: {error}")
    };
    GatewayError::classified(
        "GrpcExternalV1",
        None,
        outcome,
        reason_code,
        retryable,
        message,
    )
}

/// Historical V1 control-row interpretation only. It preserves the outcome
/// recorded before deployment identity became an admission condition; callers
/// must never use it to authorize a new External query.
pub(crate) fn require_legacy_external_health_ready(
    response: &ExternalHealthResponse,
) -> Result<(), GatewayError> {
    if response.live && response.ready {
        Ok(())
    } else {
        Err(GatewayError::classified(
            "GrpcExternalV1",
            None,
            "unavailable",
            "external_health_not_ready",
            true,
            "ExternalV1 health 未达到 live+ready",
        ))
    }
}

const STATIC_OPENING_CAPABILITY_FAMILIES: &[(&str, &[ExternalOperation])] = &[
    ("SecurityMetadata", &[ExternalOperation::SecurityMetadata]),
    ("InstrumentNews", &[ExternalOperation::InstrumentNews]),
    ("GlobalNews", &[ExternalOperation::GlobalNews]),
    (
        "Announcements",
        &[
            ExternalOperation::Announcements,
            ExternalOperation::MarketAnnouncements,
        ],
    ),
    ("BoardMemberships", &[ExternalOperation::BoardMemberships]),
    (
        "UpperLimitReview",
        &[
            ExternalOperation::UpperLimitPoolReview,
            ExternalOperation::LimitPools,
        ],
    ),
];

const LIVE_OPENING_CAPABILITY_FAMILIES: &[(&str, &[ExternalOperation])] = &[
    ("RealtimeQuotes", &[ExternalOperation::RealtimeQuotes]),
    ("OrderBooks", &[ExternalOperation::OrderBooks]),
    ("T0Evidence", &[ExternalOperation::T0Evidence]),
];

fn require_external_capability_families(
    capabilities: &[ExternalCapability],
    families: &[(&'static str, &[ExternalOperation])],
) -> Result<(), GatewayError> {
    for &(family, operations) in families {
        require_external_capability_family(capabilities, family, operations)?;
    }
    Ok(())
}

fn require_external_static_capabilities(
    capabilities: &[ExternalCapability],
) -> Result<(), GatewayError> {
    require_external_capability_families(capabilities, STATIC_OPENING_CAPABILITY_FAMILIES)
}

fn require_external_live_capabilities(
    capabilities: &[ExternalCapability],
) -> Result<(), GatewayError> {
    require_external_capability_families(capabilities, LIVE_OPENING_CAPABILITY_FAMILIES)
}

/// reason_code 需要 &'static (GatewayError 字段); wire 值来自服务端。
/// 静态表覆盖已知集合；任何未知 wire 值都归入封闭的 `internal`，既不
/// 泄露上游自由文本，也不通过 Box::leak 建立无界进程内存。
fn reason_code_static(s: &str) -> &'static str {
    const KNOWN: &[&str] = &[
        "no_current_reports",
        "no_verified_batch",
        // 2026-09-21 (grpc_handoffs 上游回复修订版 4): 上游 unary 路由层
        // 的 4 个 reason_code 显式纳表 — 此前未知 wire 值被 intern 成
        // "internal", 丢失「无 provider 应答」vs「应答但不合格」的区分,
        // 竞价窗口诊断无从下手。retryable 已由 detail 保真。
        "provider_route_exhausted",
        "provider_route_stopped",
        "provider_response_invalid",
        "source_precondition_failed",
        "invalid_request",
        "invalid_evidence",
        "unavailable",
        "partial",
        "internal",
        "tdx_board_membership_unsupported",
        "upper_limit_streak_missing",
        "manual_confirmation_contract_unavailable",
        "five_minute_gap",
        "exact_batch_join_accepted",
        "database_failure",
        "external_source_field_conflict",
        "external_response_wire_invalid",
        "external_acquisition_authority_missing",
        "external_connection_unqualified",
        "provider_authentication_rejected",
        "provider_rate_limited",
        "provider_unavailable",
        "external_query_rejected",
        "provider_response_invalid",
        "provider_transport",
        "blocking_task_failed",
        "acquisition_audit_unavailable",
        "benchmark_authoritative_days_invalid",
        "benchmark_bar_granularity_mismatch",
        "benchmark_bar_order_or_duplicate",
        "benchmark_bar_outside_range",
        "benchmark_batch_empty",
        "benchmark_canonical_identity_unavailable",
        "benchmark_coverage_kind_mismatch",
        "benchmark_daily_coverage_incomplete",
        "benchmark_datetime_conflict",
        "benchmark_identity_unverified",
        "benchmark_instrument_unsupported",
        "benchmark_minute_bar_invalid",
        "benchmark_minute_coverage_incomplete",
        "benchmark_minute_range_crosses_day",
        "benchmark_minute_range_off_grid",
        "benchmark_ohlc_inconsistent",
        "benchmark_ohlc_not_positive_finite",
        "benchmark_page_boundary_did_not_advance",
        "benchmark_page_did_not_advance",
        "benchmark_page_empty_before_range",
        "benchmark_page_offset_overflow",
        "benchmark_page_order_or_duplicate",
        "benchmark_page_size_invalid",
        "benchmark_range_reversed",
        "benchmark_raw_time_invalid",
        "benchmark_short_page_before_range",
        "benchmark_test_identity_rejected",
        "benchmark_time_semantics_unavailable",
        "benchmark_time_zone_invalid",
        "benchmark_trading_calendar_unavailable",
        "benchmark_turnover_not_finite_nonnegative",
        "benchmark_request_envelope_invalid",
        "benchmark_request_identity_missing",
        "benchmark_request_serialize_failed",
        "grpc_address_invalid",
        "grpc_connect_failed",
        "grpc_auth_metadata_invalid",
        "transport_outcome_unknown",
        "bridge_disabled",
    ];
    KNOWN
        .iter()
        .find(|k| **k == s)
        .copied()
        .unwrap_or("internal")
}

/// Read-only recognition for the raw GlobalNews recovery file. Reuses the
/// existing wire directory and the local reasons emitted by ordinary routed
/// query, External connection/query, capability and build-identity failures.
/// This does not classify an error, admit a source, or change retry policy.
pub fn is_known_global_news_recovery_reason(value: &str) -> bool {
    reason_code_static(value) == value
        || matches!(
            value,
            "unsupported_contract"
                | "operation_retired"
                | "external_bundle_unconfigured"
                | "external_bundle_invalid"
                | "external_authentication_failed"
                | "external_permission_denied"
                | "external_contract_unavailable"
                | "external_transport_unavailable"
                | "external_connection_failed"
                | "external_query_unavailable"
                | "external_contract_rejected"
                | "external_capability_missing"
                | "external_capability_unadmitted"
                | "external_capability_runtime_unavailable"
                | "external_health_not_ready"
                | "external_expected_identity_missing"
                | "external_build_identity_unverified"
                | "global_news_acquisition_timeout"
        )
}

/// 已挂桥的 op 清单 (与各网关文件内 `super::grpc_source::bridge_for("X")` 调用
/// 一一对应)。变更时必须同步 — hooked_ops_match_bridge_for_call_sites 单测
/// 直接扫 src/data_gateway 源码断言集合相等, 防 rot (Spec Evidence Rule)。
pub const HOOKED_OPS: &[&str] = &[
    "Announcements",
    "BlockTrades",
    "BoardConstituents",
    "BoardDirectory",
    "BoardFlows",
    "BoardRanking",
    "BenchmarkBars",
    "Consensus",
    "ChainBatch",
    "CorporateActions",
    "CurrentAuctionObservations",
    "DragonTiger",
    "EconomicReleaseObservations",
    "EconomicReleaseSchedule",
    "FinancialStatements",
    "ForeignExchange",
    "FundFlowSeries",
    "FuturesDelivery",
    "GlobalIndices",
    "GlobalNews",
    "HistoricalBars",
    "IndexQuotes",
    "InstrumentNews",
    "IntradayShape",
    "LimitPools",
    "MarketAnnouncements",
    "MarketStatistics",
    "MinuteData",
    "MoneyFlows",
    "NorthboundDaily",
    "OrderBooks",
    "OutcomeDailyBars",
    "ProviderTopNRankings",
    "RealtimeQuotes",
    "ResearchReports",
    "SecurityMetadata",
    "SemanticSearch",
    "StrongStockReasons",
    "T0Evidence",
    "UpperLimitPoolReview",
];

/// 服务端进程标记：delegate 只能走 library transport，不能把请求桥回自身。
///
/// 背景（2026-10-31）：master 的 `bridge_for` 已没有「未配置桥」状态（返回
/// `Result<Arc<_>>`），而 `grpc_market_server` 进程若走桥就是递归调用 —— 实测
/// MarketAnnouncements 返回 `operation was cancelled`（自己调自己）。分支版本
/// 用 `Result<Option<_>>` + `Ok(None)` 表示「无桥，走 library」。这里保留 master
/// 的签名不动，另加一个只给服务端路径用的入口。
static LIBRARY_ONLY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 由 `grpc_market_server` 在启动时调用；之后 `bridge_for_server` 恒返回 `Ok(None)`。
pub fn enter_library_only_mode() {
    LIBRARY_ONLY.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// 服务端取数入口：`Ok(None)` = 无桥，调用方走 library transport。
pub(crate) fn bridge_for_server(op: &str) -> Result<Option<Arc<GrpcSource>>, GatewayError> {
    if LIBRARY_ONLY.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok(None);
    }
    bridge_for(op).map(Some)
}

/// Return the process-wide remote bridge. Construction is lazy and connection
/// failures remain typed, retryable gateway errors at the operation boundary.
pub fn bridge_for(_op: &str) -> Result<Arc<GrpcSource>, GatewayError> {
    let cell = SOURCE.get_or_init(|| Mutex::new(None));
    if let Some(source) = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        return Ok(source.clone());
    }
    // 连接是惰性的: 此处只注册桥实例 (连接在首个方法调用 ensure_connected 做,
    // 避免 block_on 在 async 上下文 panic; 失败不缓存语义在方法层保持)。
    let arc = Arc::new(GrpcSource {
        addr: std::env::var("GRPC_MARKET_ADDR").unwrap_or_else(|_| DEFAULT_ADDR.to_string()),
        client: AsyncMutex::new(None),
        external_bundle: std::env::var_os("GRPC_MARKET_CLIENT_BUNDLE")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from),
        quote_book_external: std::env::var("DATA_GATEWAY_QUOTE_BOOK_ROUTE")
            .map(|value| value.eq_ignore_ascii_case("external"))
            .unwrap_or(false),
        external_client: AsyncMutex::new(None),
        local_initialization: Arc::new(tokio::sync::Semaphore::new(1)),
        external_initialization: Arc::new(tokio::sync::Semaphore::new(1)),
        external_verify_ttl: EXTERNAL_VERIFY_TTL,
    });
    *cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(arc.clone());
    Ok(arc)
}

/// 测试/重置用: 清空桥缓存 (重连)。
pub fn reset_bridge() {
    if let Some(cell) = SOURCE.get() {
        *cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

#[cfg(test)]
static TEST_GRPC_ENV_LOCK: Mutex<()> = Mutex::new(());

// Test-only external Query boundary. Validators, public Gateway methods and
// audit append remain real; no fixture can be enabled in a production build.
#[cfg(test)]
static TEST_QUERY_RESPONSES: Mutex<
    Option<std::collections::VecDeque<Result<QueryResult, GrpcError>>>,
> = Mutex::new(None);

#[cfg(test)]
pub(super) fn set_test_query_responses(responses: Vec<Result<QueryResult, GrpcError>>) {
    *TEST_QUERY_RESPONSES.lock().unwrap() = Some(responses.into());
}

#[cfg(test)]
fn take_test_query_response() -> Option<Result<QueryResult, GrpcError>> {
    TEST_QUERY_RESPONSES.lock().unwrap().as_mut().map(|queue| {
        queue
            .pop_front()
            .expect("TEST_CODE unexpected extra physical query")
    })
}

#[cfg(test)]
pub(crate) struct TestGrpcEnvGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    snapshot: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

#[cfg(test)]
pub(crate) fn test_grpc_env_guard() -> TestGrpcEnvGuard {
    const KEYS: &[&str] = &["GRPC_MARKET_ADDR", "GRPC_MARKET_CLIENT_BUNDLE"];
    let lock = TEST_GRPC_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let snapshot = KEYS
        .iter()
        .map(|key| (*key, std::env::var_os(key)))
        .collect();
    reset_bridge();
    TestGrpcEnvGuard {
        _lock: lock,
        snapshot,
    }
}

#[cfg(test)]
impl Drop for TestGrpcEnvGuard {
    fn drop(&mut self) {
        *TEST_QUERY_RESPONSES.lock().unwrap() = None;
        reset_bridge();
        for (key, value) in &self.snapshot {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        reset_bridge();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpeningRouteReadiness {
    pub route: &'static str,
    pub profile: &'static str,
    pub provider: ProviderId,
    pub source: String,
    pub source_at: Option<String>,
    pub observed_at: String,
    pub batch_id: String,
    pub records: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpeningRouteFailure {
    pub route: &'static str,
    pub provider: ProviderId,
    pub reason_code: &'static str,
    pub retryable: bool,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpeningReadinessReport {
    pub routes: Vec<OpeningRouteReadiness>,
    pub degraded_routes: Vec<OpeningRouteFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpeningDiagnosticFailure {
    pub route: &'static str,
    pub capability: &'static str,
    pub provider: Option<ProviderId>,
    pub audit_outcome: &'static str,
    pub reason_code: &'static str,
    pub retryable: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OpeningDiagnosticReport {
    attempts: Vec<&'static str>,
    ready_routes: Vec<OpeningRouteReadiness>,
    failures: Vec<OpeningDiagnosticFailure>,
}

impl OpeningDiagnosticReport {
    fn record_result(
        &mut self,
        route: &'static str,
        result: Result<OpeningRouteReadiness, GatewayError>,
    ) {
        match result {
            Ok(readiness) => self.record_ready(readiness),
            Err(error) => self.record_failure(route, error),
        }
    }

    fn record_ready(&mut self, route: OpeningRouteReadiness) {
        self.attempts.push(route.route);
        self.ready_routes.push(route);
    }

    fn record_failure(&mut self, route: &'static str, error: GatewayError) {
        self.attempts.push(route);
        self.failures.push(OpeningDiagnosticFailure {
            route,
            capability: error.capability(),
            provider: error.provider(),
            audit_outcome: error.audit_outcome(),
            reason_code: error.reason_code(),
            retryable: error.retryable(),
        });
    }

    pub fn attempted_route_names(&self) -> String {
        self.attempts.join(",")
    }

    pub fn failed_route_names(&self) -> String {
        if self.failures.is_empty() {
            return "none".to_owned();
        }
        self.failures
            .iter()
            .map(|failure| failure.route)
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn ready_routes(&self) -> &[OpeningRouteReadiness] {
        &self.ready_routes
    }

    pub fn failures(&self) -> &[OpeningDiagnosticFailure] {
        &self.failures
    }

    pub fn production_ready(&self) -> bool {
        let mut degraded_routes = Vec::with_capacity(self.failures.len());
        for failure in &self.failures {
            let Some(expected_provider) = expected_global_news_provider(failure.route) else {
                return false;
            };
            degraded_routes.push(OpeningRouteFailure {
                route: failure.route,
                provider: expected_provider,
                reason_code: failure.reason_code,
                retryable: failure.retryable,
                message: format!(
                    "diagnostic route failed with reason_code={}",
                    failure.reason_code
                ),
            });
        }
        require_external_static_readiness(&OpeningReadinessReport {
            routes: self.ready_routes.clone(),
            degraded_routes,
        })
        .is_ok()
    }
}

impl OpeningReadinessReport {
    pub fn route_names(&self) -> String {
        self.routes
            .iter()
            .map(|route| route.route)
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn degraded_route_names(&self) -> String {
        if self.degraded_routes.is_empty() {
            return "none".to_owned();
        }
        self.degraded_routes
            .iter()
            .map(|route| route.route)
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn global_news_routes(&self) -> usize {
        self.routes
            .iter()
            .filter(|route| route.route.starts_with("GlobalNews-"))
            .count()
    }
}

fn require_global_news_quorum(
    verified: usize,
    failures: &[OpeningRouteFailure],
) -> Result<(), GatewayError> {
    const MIN_VERIFIED_GLOBAL_NEWS_PROVIDERS: usize = 2;
    if verified >= MIN_VERIFIED_GLOBAL_NEWS_PROVIDERS {
        return Ok(());
    }
    Err(GatewayError::classified(
        "OpeningReadiness",
        None,
        "unavailable",
        "global_news_quorum_unavailable",
        failures.iter().any(|failure| failure.retryable),
        format!(
            "verified global-news provider count {verified} is below required quorum {MIN_VERIFIED_GLOBAL_NEWS_PROVIDERS}; failures={}",
            failures
                .iter()
                .map(|failure| format!(
                    "{}/{:?}/{}/{}",
                    failure.route,
                    failure.provider,
                    failure.reason_code,
                    failure.message
                ))
                .collect::<Vec<_>>()
                .join(" | ")
        ),
    ))
}

fn invalid_static_attempt_set(message: impl Into<String>) -> GatewayError {
    GatewayError::classified(
        "OpeningReadiness",
        None,
        "partial",
        "opening_static_attempt_set_invalid",
        false,
        message,
    )
}

/// BR-238 final static-gate proof. Capability aliases are discovery-only; the
/// report itself must contain each exact production route exactly once.
fn require_external_static_readiness(report: &OpeningReadinessReport) -> Result<(), GatewayError> {
    const EXPECTED_ROUTES: [&str; 9] = [
        "SecurityMetadata",
        "InstrumentNews",
        "GlobalNews-Eastmoney",
        "GlobalNews-CLS",
        "GlobalNews-Jin10",
        "GlobalNews-ThePaper",
        "Announcements",
        "BoardConstituents",
        "LimitPools",
    ];

    if report.routes.len() + report.degraded_routes.len() != EXPECTED_ROUTES.len() {
        return Err(invalid_static_attempt_set(format!(
            "opening static gate recorded {} attempts; expected {} exact routes",
            report.routes.len() + report.degraded_routes.len(),
            EXPECTED_ROUTES.len()
        )));
    }

    let mut seen = HashSet::with_capacity(EXPECTED_ROUTES.len());
    for route in &report.routes {
        if !EXPECTED_ROUTES.contains(&route.route) || !seen.insert(route.route) {
            return Err(invalid_static_attempt_set(format!(
                "opening static gate contains unexpected or duplicate route {}",
                route.route
            )));
        }
        let expected_profile = if matches!(
            route.route,
            "SecurityMetadata" | "InstrumentNews" | "BoardConstituents"
        ) || route.route.starts_with("GlobalNews-")
        {
            "ExternalV1"
        } else {
            "LocalBridgeV1"
        };
        if route.profile != expected_profile {
            return Err(invalid_static_attempt_set(format!(
                "opening route {} used profile {} instead of {}",
                route.route, route.profile, expected_profile
            )));
        }
        if let Some(expected_provider) = expected_global_news_provider(route.route) {
            if route.provider != expected_provider {
                return Err(invalid_static_attempt_set(format!(
                    "opening route {} used the wrong provider identity",
                    route.route
                )));
            }
        }
    }
    for failure in &report.degraded_routes {
        let Some(expected_provider) = expected_global_news_provider(failure.route) else {
            return Err(invalid_static_attempt_set(format!(
                "mandatory non-news route {} was not verified",
                failure.route
            )));
        };
        if failure.provider != expected_provider || !seen.insert(failure.route) {
            return Err(invalid_static_attempt_set(format!(
                "opening degraded route {} has conflicting identity",
                failure.route
            )));
        }
    }

    if EXPECTED_ROUTES.iter().any(|route| !seen.contains(route))
        || !report
            .routes
            .iter()
            .any(|route| route.route == "LimitPools")
    {
        return Err(invalid_static_attempt_set(
            "opening static gate did not verify every exact mandatory route",
        ));
    }
    require_global_news_quorum(report.global_news_routes(), &report.degraded_routes)
}

fn expected_global_news_provider(route: &str) -> Option<ProviderId> {
    expected_global_news_route_provider(route).map(GlobalNewsProvider::provider_id)
}

fn expected_global_news_route_provider(route: &str) -> Option<GlobalNewsProvider> {
    match route {
        "GlobalNews-Eastmoney" => Some(GlobalNewsProvider::Eastmoney),
        "GlobalNews-CLS" => Some(GlobalNewsProvider::Cailianpress),
        "GlobalNews-Jin10" => Some(GlobalNewsProvider::Jin10),
        "GlobalNews-ThePaper" => Some(GlobalNewsProvider::ThePaper),
        _ => None,
    }
}

/// Persist one BR-159 hash-chained row per admitted readiness route. The
/// monitor calls this before publishing a ready banner; the read-only bundle
/// probe intentionally does not mutate production audit state.
pub fn audit_opening_readiness_report(
    phase: &'static str,
    report: &OpeningReadinessReport,
) -> Result<(), GatewayError> {
    use crate::database::data_acquisition_audit::DataAcquisitionAuditRecord;
    use crate::database::DatabaseManager;

    let database = DatabaseManager::try_get().ok_or_else(|| {
        GatewayError::audit_failure(
            "OpeningReadiness",
            ProviderId::Custom,
            "database_unavailable",
            "opening readiness audit database is not initialized",
        )
    })?;
    for route in &report.routes {
        let capability = format!("{phase}-{}", route.route);
        let request_hash = crate::data_gateway::review::acquisition_request_hash(
            &capability,
            format!("{}:{}", route.profile, route.route),
        );
        let provider = format!("{:?}", route.provider);
        let accepted_count = i64::try_from(route.records).map_err(|_| {
            GatewayError::audit_failure(
                "OpeningReadiness",
                route.provider,
                "accepted_count_overflow",
                "opening readiness record count exceeds SQLite INTEGER",
            )
        })?;
        let outcome = if route.records == 0 {
            "verified_empty"
        } else {
            "available"
        };
        let reason_code = if route.records == 0 {
            "verified_empty"
        } else {
            "accepted"
        };
        let record = DataAcquisitionAuditRecord {
            capability: &capability,
            provider: &provider,
            source: &route.source,
            request_hash: &request_hash,
            source_at: route.source_at.as_deref(),
            observed_at: &route.observed_at,
            batch_id: Some(&route.batch_id),
            outcome,
            request_count: 1,
            accepted_count,
            rejected_count: 0,
            reason_code,
            retryable: false,
        };
        let receipt = database.record_data_acquisition(&record).map_err(|error| {
            GatewayError::audit_failure("OpeningReadiness", route.provider, reason_code, error)
        })?;
        log::info!(
            "[OpeningReadiness][BR-159][BR-238] phase={phase} route={} audit_id={} record_hash={}",
            route.route,
            receipt.audit_id,
            receipt.record_hash
        );
    }
    Ok(())
}

#[derive(Debug)]
struct OpeningDiagnosticAuditRow {
    route: &'static str,
    provider_id: ProviderId,
    capability: String,
    provider: String,
    source: String,
    request_hash: String,
    source_at: Option<String>,
    observed_at: String,
    batch_id: Option<String>,
    outcome: &'static str,
    accepted_count: i64,
    rejected_count: i64,
    reason_code: &'static str,
    retryable: bool,
}

fn invalid_opening_diagnostic_report(message: impl Into<String>) -> GatewayError {
    GatewayError::invalid_evidence("OpeningReadiness", Some(ProviderId::Custom), message.into())
}

fn opening_diagnostic_audit_rows(
    phase: &'static str,
    report: &OpeningDiagnosticReport,
) -> Result<Vec<OpeningDiagnosticAuditRow>, GatewayError> {
    let failure_observed_at =
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut seen_routes = std::collections::HashSet::with_capacity(report.attempts.len());
    let mut rows = Vec::with_capacity(report.attempts.len());

    for route_name in &report.attempts {
        if !seen_routes.insert(*route_name) {
            return Err(invalid_opening_diagnostic_report(format!(
                "opening diagnostic report repeats route {route_name}"
            )));
        }
        let ready = report
            .ready_routes
            .iter()
            .filter(|route| route.route == *route_name)
            .collect::<Vec<_>>();
        let failed = report
            .failures
            .iter()
            .filter(|failure| failure.route == *route_name)
            .collect::<Vec<_>>();
        match (ready.as_slice(), failed.as_slice()) {
            ([route], []) => {
                let accepted_count = i64::try_from(route.records).map_err(|_| {
                    GatewayError::audit_failure(
                        "OpeningReadiness",
                        route.provider,
                        "accepted_count_overflow",
                        "opening readiness record count exceeds SQLite INTEGER",
                    )
                })?;
                let capability = format!("{phase}-{}", route.route);
                let request_hash = crate::data_gateway::review::acquisition_request_hash(
                    &capability,
                    format!("{}:{}", route.profile, route.route),
                );
                let (outcome, reason_code) = if route.records == 0 {
                    ("verified_empty", "verified_empty")
                } else {
                    ("available", "accepted")
                };
                rows.push(OpeningDiagnosticAuditRow {
                    route: route.route,
                    provider_id: route.provider,
                    capability,
                    provider: format!("{:?}", route.provider),
                    source: route.source.clone(),
                    request_hash,
                    source_at: route.source_at.clone(),
                    observed_at: route.observed_at.clone(),
                    batch_id: Some(route.batch_id.clone()),
                    outcome,
                    accepted_count,
                    rejected_count: 0,
                    reason_code,
                    retryable: false,
                });
            }
            ([], [failure]) => {
                let provider_id = failure.provider.unwrap_or(ProviderId::Custom);
                let capability = format!("{phase}-{}", failure.route);
                let request_hash = crate::data_gateway::review::acquisition_request_hash(
                    &capability,
                    format!(
                        "{}:{}:{}",
                        failure.capability, failure.audit_outcome, failure.reason_code
                    ),
                );
                rows.push(OpeningDiagnosticAuditRow {
                    route: failure.route,
                    provider_id,
                    capability,
                    provider: format!("{provider_id:?}"),
                    source: "opening-readiness".to_owned(),
                    request_hash,
                    source_at: None,
                    observed_at: failure_observed_at.clone(),
                    batch_id: None,
                    outcome: failure.audit_outcome,
                    accepted_count: 0,
                    rejected_count: 1,
                    reason_code: failure.reason_code,
                    retryable: failure.retryable,
                });
            }
            _ => {
                return Err(invalid_opening_diagnostic_report(format!(
                    "opening diagnostic route {route_name} must have exactly one terminal outcome"
                )));
            }
        }
    }

    if rows.len() != report.ready_routes.len() + report.failures.len() {
        return Err(invalid_opening_diagnostic_report(
            "opening diagnostic report contains a terminal outcome without an attempt",
        ));
    }
    Ok(rows)
}

/// Persist one BR-159 hash-chained row for every static diagnostic attempt.
/// Unlike the strict release probe, this records partial readiness so the
/// resident monitor can remain alive without disguising a failed route.
pub fn audit_opening_diagnostic_report(
    phase: &'static str,
    report: &OpeningDiagnosticReport,
) -> Result<(), GatewayError> {
    use crate::database::data_acquisition_audit::DataAcquisitionAuditRecord;
    use crate::database::DatabaseManager;

    let rows = opening_diagnostic_audit_rows(phase, report)?;
    let database = DatabaseManager::try_get().ok_or_else(|| {
        GatewayError::audit_failure(
            "OpeningReadiness",
            ProviderId::Custom,
            "database_unavailable",
            "opening diagnostic audit database is not initialized",
        )
    })?;
    for row in rows {
        let record = DataAcquisitionAuditRecord {
            capability: &row.capability,
            provider: &row.provider,
            source: &row.source,
            request_hash: &row.request_hash,
            source_at: row.source_at.as_deref(),
            observed_at: &row.observed_at,
            batch_id: row.batch_id.as_deref(),
            outcome: row.outcome,
            request_count: 1,
            accepted_count: row.accepted_count,
            rejected_count: row.rejected_count,
            reason_code: row.reason_code,
            retryable: row.retryable,
        };
        let receipt = database.record_data_acquisition(&record).map_err(|error| {
            GatewayError::audit_failure("OpeningReadiness", row.provider_id, row.reason_code, error)
        })?;
        log::info!(
            "[OpeningReadiness][BR-159][BR-238][BR-246] phase={phase} route={} audit_id={} record_hash={}",
            row.route,
            receipt.audit_id,
            receipt.record_hash
        );
    }
    Ok(())
}

pub fn audit_opening_readiness_failure(
    phase: &'static str,
    error: &GatewayError,
) -> Result<(), GatewayError> {
    use crate::database::data_acquisition_audit::DataAcquisitionAuditRecord;
    use crate::database::DatabaseManager;

    let provider_id = error.provider().unwrap_or(ProviderId::Custom);
    let database = DatabaseManager::try_get().ok_or_else(|| {
        GatewayError::audit_failure(
            "OpeningReadiness",
            provider_id,
            error.reason_code(),
            "opening readiness audit database is not initialized",
        )
    })?;
    let capability = format!("{phase}-{}", error.capability());
    let request_hash = crate::data_gateway::review::acquisition_request_hash(
        &capability,
        format!("{}:{}", error.capability(), error.reason_code()),
    );
    let provider = format!("{provider_id:?}");
    let observed_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let record = DataAcquisitionAuditRecord {
        capability: &capability,
        provider: &provider,
        source: "opening-readiness",
        request_hash: &request_hash,
        source_at: None,
        observed_at: &observed_at,
        batch_id: None,
        outcome: error.audit_outcome(),
        request_count: 1,
        accepted_count: 0,
        rejected_count: 1,
        reason_code: error.reason_code(),
        retryable: error.retryable(),
    };
    let receipt = database
        .record_data_acquisition(&record)
        .map_err(|audit_error| {
            GatewayError::audit_failure(
                "OpeningReadiness",
                provider_id,
                error.reason_code(),
                audit_error,
            )
        })?;
    log::info!(
        "[OpeningReadiness][BR-159][BR-238] phase={phase} failure={} audit_id={} record_hash={}",
        error.reason_code(),
        receipt.audit_id,
        receipt.record_hash
    );
    Ok(())
}

fn required_opening_bridge(op_name: &'static str) -> Result<Arc<GrpcSource>, GatewayError> {
    bridge_for(op_name)
}

fn opening_route<T>(
    route: &'static str,
    profile: &'static str,
    batch: &GatewayBatch<T>,
    require_records: bool,
) -> Result<OpeningRouteReadiness, GatewayError> {
    let evidence = batch.evidence();
    if require_records && batch.records().is_empty() {
        return Err(GatewayError::classified(
            "OpeningReadiness",
            Some(evidence.provider),
            "unavailable",
            "opening_canary_empty",
            true,
            format!("{route} canary returned verified-empty"),
        ));
    }
    if evidence.source.trim().is_empty() || evidence.batch_id.trim().is_empty() {
        return Err(GatewayError::classified(
            "OpeningReadiness",
            Some(evidence.provider),
            "partial",
            "invalid_evidence",
            false,
            format!("{route} canary evidence is incomplete"),
        ));
    }
    let global_news_provider = expected_global_news_route_provider(route);
    if global_news_provider.is_some_and(|provider| provider.provider_id() != evidence.provider) {
        return Err(GatewayError::invalid_evidence(
            "OpeningReadiness",
            Some(evidence.provider),
            format!("{route} canary provider differs from its exact route"),
        ));
    }
    let observed_at = if let Some(provider) = global_news_provider {
        crate::data_gateway::global_news::parse_global_news_observed_at(
            provider,
            &evidence.observed_at,
        )?
    } else {
        crate::data_gateway::parse_evidence_instant(
            "OpeningReadiness",
            evidence.provider,
            "observed_at",
            &evidence.observed_at,
        )?
    };
    if let Some(source_at) = evidence.source_at.as_deref() {
        let source_at = if let Some(provider) = global_news_provider {
            crate::data_gateway::global_news::parse_global_news_provider_time(provider, source_at)?
        } else {
            crate::data_gateway::parse_evidence_instant(
                "OpeningReadiness",
                evidence.provider,
                "source_at",
                source_at,
            )?
        };
        if source_at > observed_at {
            return Err(GatewayError::invalid_evidence(
                "OpeningReadiness",
                Some(evidence.provider),
                format!("{route} canary source_at is later than observed_at"),
            ));
        }
    }
    Ok(OpeningRouteReadiness {
        route,
        profile,
        provider: evidence.provider,
        source: evidence.source.clone(),
        source_at: evidence.source_at.clone(),
        observed_at: evidence.observed_at.clone(),
        batch_id: evidence.batch_id.clone(),
        records: batch.records().len(),
    })
}

fn opening_limit_pools_route(
    batch: &GatewayBatch<LimitPoolEntry>,
    requested_date: NaiveDate,
) -> Result<OpeningRouteReadiness, GatewayError> {
    const ROUTE: &str = "LimitPools";
    let evidence = batch.evidence();
    if evidence.source.trim().is_empty() || evidence.batch_id.trim().is_empty() {
        return Err(GatewayError::invalid_evidence(
            "OpeningReadiness",
            Some(evidence.provider),
            format!("{ROUTE} canary evidence is incomplete"),
        ));
    }
    let observed_at = crate::data_gateway::parse_evidence_instant(
        "OpeningReadiness",
        evidence.provider,
        "observed_at",
        &evidence.observed_at,
    )?;
    let source_at = evidence.source_at.as_deref().ok_or_else(|| {
        GatewayError::invalid_evidence(
            "OpeningReadiness",
            Some(evidence.provider),
            format!("{ROUTE} daily source_at is missing"),
        )
    })?;
    let source_date = NaiveDate::parse_from_str(source_at, "%Y-%m-%d").map_err(|error| {
        GatewayError::invalid_evidence(
            "OpeningReadiness",
            Some(evidence.provider),
            format!("{ROUTE} source_at is not YYYY-MM-DD: {error}"),
        )
    })?;
    let shanghai = chrono::FixedOffset::east_opt(8 * 60 * 60).expect("valid Shanghai offset");
    let expected_date = requested_date.format("%Y-%m-%d").to_string();
    if source_date != requested_date
        || source_date > observed_at.with_timezone(&shanghai).date_naive()
        || batch.records().iter().any(|record| {
            record.kind != LimitPoolKind::Upper
                || record.trading_date.as_str() != expected_date.as_str()
        })
    {
        return Err(GatewayError::invalid_evidence(
            "OpeningReadiness",
            Some(evidence.provider),
            format!("{ROUTE} evidence does not match exact Upper pool date {requested_date}"),
        ));
    }
    Ok(OpeningRouteReadiness {
        route: ROUTE,
        profile: "LocalBridgeV1",
        provider: evidence.provider,
        source: evidence.source.clone(),
        source_at: evidence.source_at.clone(),
        observed_at: evidence.observed_at.clone(),
        batch_id: evidence.batch_id.clone(),
        records: batch.records().len(),
    })
}

fn exact_quote_canary(
    requested_code: &str,
    batch: &GatewayBatch<RealtimeMarketQuote>,
) -> Result<(), GatewayError> {
    if batch.records().len() != 1 || batch.records()[0].code != requested_code {
        return Err(GatewayError::classified(
            "OpeningReadiness",
            Some(batch.evidence().provider),
            "partial",
            "opening_canary_identity_mismatch",
            false,
            "RealtimeQuotes canary did not return the exact requested instrument",
        ));
    }
    Ok(())
}

fn exact_book_canary(
    requested_code: &str,
    batch: &GatewayBatch<MarketOrderBook>,
) -> Result<(), GatewayError> {
    if batch.records().len() != 1 || batch.records()[0].code != requested_code {
        return Err(GatewayError::classified(
            "OpeningReadiness",
            Some(batch.evidence().provider),
            "partial",
            "opening_canary_identity_mismatch",
            false,
            "OrderBooks canary did not return the exact requested instrument",
        ));
    }
    Ok(())
}

fn exact_membership_canary(
    requested_code: &str,
    batch: &GatewayBatch<BoardMembershipRecord>,
) -> Result<(), GatewayError> {
    if batch.records().is_empty()
        || batch
            .records()
            .iter()
            .any(|record| record.instrument_code != requested_code)
    {
        return Err(GatewayError::classified(
            "OpeningReadiness",
            Some(batch.evidence().provider),
            "partial",
            "opening_canary_identity_mismatch",
            false,
            "BoardConstituents canary did not return exact requested memberships",
        ));
    }
    Ok(())
}

fn exact_t0_canary(requested_code: &str, batch: &T0Batch) -> Result<(), GatewayError> {
    if !batch.rejections.is_empty()
        || batch.records.len() != 1
        || batch.records[0].code != requested_code
    {
        return Err(GatewayError::classified(
            "OpeningReadiness",
            Some(batch.provider),
            "partial",
            "opening_canary_identity_mismatch",
            false,
            "T0Evidence canary did not return one exact admitted instrument",
        ));
    }
    Ok(())
}

fn require_valid_requested_codes(
    capability: &'static str,
    requested: &[String],
) -> Result<(), GatewayError> {
    let unique = requested.iter().map(String::as_str).collect::<HashSet<_>>();
    if requested.is_empty()
        || unique.len() != requested.len()
        || requested
            .iter()
            .any(|code| code.trim().is_empty() || code != code.trim())
    {
        return Err(GatewayError::invalid_request(
            capability,
            "live request requires non-empty unique instrument codes",
        ));
    }
    Ok(())
}

fn require_exact_response_codes(
    capability: &'static str,
    requested: &[String],
    returned: &[String],
    provider: ProviderId,
) -> Result<(), GatewayError> {
    let requested_set = requested.iter().map(String::as_str).collect::<HashSet<_>>();
    let returned_set = returned.iter().map(String::as_str).collect::<HashSet<_>>();
    if returned_set.len() != returned.len() || returned_set != requested_set {
        return Err(GatewayError::invalid_evidence(
            capability,
            Some(provider),
            "live response identities do not exactly match the requested instrument set",
        ));
    }
    Ok(())
}

fn complete_t0_batch_proves_order_book(
    requested_len: usize,
    record_len: usize,
    rejection_len: usize,
) -> bool {
    requested_len > 0 && record_len == requested_len && rejection_len == 0
}

fn opening_t0_route(batch: &T0Batch) -> Result<OpeningRouteReadiness, GatewayError> {
    if batch.source.trim().is_empty() || batch.batch_id.trim().is_empty() {
        return Err(GatewayError::invalid_evidence(
            "OpeningReadiness",
            Some(batch.provider),
            "T0Evidence canary evidence is incomplete",
        ));
    }
    Ok(OpeningRouteReadiness {
        route: "T0Evidence",
        profile: "LocalBridgeV1",
        provider: batch.provider,
        source: batch.source.clone(),
        source_at: Some(batch.source_at.to_rfc3339()),
        observed_at: batch.observed_at.to_rfc3339(),
        batch_id: batch.batch_id.clone(),
        records: batch.records.len(),
    })
}

/// BR-238 static opening gate. Capabilities are discovery evidence only; the
/// nine static/auth/contract routes are exercised before producer loops start.
/// Live quote/book/T0 evidence is deliberately excluded and observed later by
/// the background live gate so it cannot suppress the 09:00--09:15 P-01 window.
pub async fn external_static_opening_diagnostics() -> Result<OpeningDiagnosticReport, GatewayError>
{
    const CANARY_CODE: &str = "600396";
    let source = required_opening_bridge("SecurityMetadata")?;
    let (_, capabilities) = source
        .ensure_external_connected(known_external_method(ExternalOperation::SecurityMetadata))
        .await?;
    require_external_static_capabilities(&capabilities)?;

    let code = CANARY_CODE.to_owned();
    let mut report = OpeningDiagnosticReport::default();

    let identities = source
        .security_identities_async(std::slice::from_ref(&code))
        .await
        .and_then(|batch| opening_route("SecurityMetadata", "ExternalV1", &batch, true));
    report.record_result("SecurityMetadata", identities);

    let instrument_news = match required_opening_bridge("InstrumentNews") {
        Ok(bridge) => bridge
            .instrument_news_canary_async(CANARY_CODE)
            .await
            .and_then(|batch| opening_route("InstrumentNews", "ExternalV1", &batch, false)),
        Err(error) => Err(error),
    };
    report.record_result("InstrumentNews", instrument_news);

    for (route, provider) in [
        ("GlobalNews-Eastmoney", GlobalNewsProvider::Eastmoney),
        ("GlobalNews-CLS", GlobalNewsProvider::Cailianpress),
        ("GlobalNews-Jin10", GlobalNewsProvider::Jin10),
        ("GlobalNews-ThePaper", GlobalNewsProvider::ThePaper),
    ] {
        let result = match required_opening_bridge("GlobalNews") {
            Ok(bridge) => bridge
                .global_news_async(provider, 1)
                .await
                .and_then(|batch| opening_route(route, "ExternalV1", &batch, false)),
            Err(error) => Err(error),
        };
        report.record_result(route, result);
    }

    let announcements = match required_opening_bridge("Announcements") {
        Ok(bridge) => bridge
            .announcements_async()
            .await
            .and_then(|batch| opening_route("Announcements", "LocalBridgeV1", &batch, false)),
        Err(error) => Err(error),
    };
    report.record_result("Announcements", announcements);

    let memberships = match required_opening_bridge("BoardConstituents") {
        Ok(bridge) => match bridge.tdx_memberships_async(CANARY_CODE).await {
            Ok(batch) => exact_membership_canary(CANARY_CODE, &batch)
                .and_then(|()| opening_route("BoardConstituents", "ExternalV1", &batch, true)),
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    report.record_result("BoardConstituents", memberships);

    let review_date = crate::calendar::prev_trading_day(chrono::Local::now().date_naive());
    let limit_pools = match required_opening_bridge("LimitPools") {
        Ok(bridge) => bridge
            .limit_pools_async(review_date)
            .await
            .and_then(|batch| opening_limit_pools_route(&batch, review_date)),
        Err(error) => Err(error),
    };
    report.record_result("LimitPools", limit_pools);

    Ok(report)
}

/// BR-238 production static opening gate. Unlike the read-only diagnostics
/// collector above, this remains fail-closed at each mandatory route.
pub async fn external_static_opening_readiness() -> Result<OpeningReadinessReport, GatewayError> {
    const CANARY_CODE: &str = "600396";
    let source = required_opening_bridge("SecurityMetadata")?;
    let (_, capabilities) = source
        .ensure_external_connected(known_external_method(ExternalOperation::SecurityMetadata))
        .await?;
    require_external_static_capabilities(&capabilities)?;

    let code = CANARY_CODE.to_string();
    let mut routes = Vec::with_capacity(9);
    let mut degraded_routes = Vec::with_capacity(2);

    let identities = source
        .security_identities_async(std::slice::from_ref(&code))
        .await?;
    routes.push(opening_route(
        "SecurityMetadata",
        "ExternalV1",
        &identities,
        true,
    )?);

    let instrument_news = required_opening_bridge("InstrumentNews")?
        .instrument_news_canary_async(CANARY_CODE)
        .await?;
    routes.push(opening_route(
        "InstrumentNews",
        "ExternalV1",
        &instrument_news,
        false,
    )?);

    let global_news_bridge = required_opening_bridge("GlobalNews")?;
    for (route, provider) in [
        ("GlobalNews-Eastmoney", GlobalNewsProvider::Eastmoney),
        ("GlobalNews-CLS", GlobalNewsProvider::Cailianpress),
        ("GlobalNews-Jin10", GlobalNewsProvider::Jin10),
        ("GlobalNews-ThePaper", GlobalNewsProvider::ThePaper),
    ] {
        let result = global_news_bridge
            .global_news_async(provider, 1)
            .await
            .and_then(|batch| opening_route(route, "ExternalV1", &batch, false));
        match result {
            Ok(readiness) => routes.push(readiness),
            Err(error) => {
                log::warn!(
                    "[BR-238] opening GlobalNews route degraded route={} provider={:?} reason_code={} retryable={}",
                    route,
                    provider.provider_id(),
                    error.reason_code(),
                    error.retryable()
                );
                degraded_routes.push(OpeningRouteFailure {
                    route,
                    provider: provider.provider_id(),
                    reason_code: error.reason_code(),
                    retryable: error.retryable(),
                    message: error.message().to_owned(),
                });
            }
        }
    }
    let verified_global_news = 4_usize.saturating_sub(degraded_routes.len());
    require_global_news_quorum(verified_global_news, &degraded_routes)?;

    let announcements = required_opening_bridge("Announcements")?
        .announcements_async()
        .await?;
    routes.push(opening_route(
        "Announcements",
        "LocalBridgeV1",
        &announcements,
        false,
    )?);

    let memberships = required_opening_bridge("BoardConstituents")?
        .tdx_memberships_async(CANARY_CODE)
        .await?;
    exact_membership_canary(CANARY_CODE, &memberships)?;
    routes.push(opening_route(
        "BoardConstituents",
        "ExternalV1",
        &memberships,
        true,
    )?);

    let review_date = crate::calendar::prev_trading_day(chrono::Local::now().date_naive());
    let limit_pools = required_opening_bridge("LimitPools")?
        .limit_pools_async(review_date)
        .await?;
    routes.push(opening_limit_pools_route(&limit_pools, review_date)?);

    let report = OpeningReadinessReport {
        routes,
        degraded_routes,
    };
    require_external_static_readiness(&report)?;
    Ok(report)
}

/// BR-238 live-session observation. This is not a transferable startup permit:
/// each method below repeats the exact consumer-clock gate after its own RPC.
pub async fn external_live_opening_readiness() -> Result<OpeningReadinessReport, GatewayError> {
    const CANARY_CODE: &str = "600396";
    let source = required_opening_bridge("RealtimeQuotes")?;
    let (_, capabilities) = source
        .ensure_external_connected(known_external_method(ExternalOperation::RealtimeQuotes))
        .await?;
    require_external_live_capabilities(&capabilities)?;

    let code = CANARY_CODE.to_string();
    let mut routes = Vec::with_capacity(3);

    let quotes = source
        .realtime_quotes_async(std::slice::from_ref(&code))
        .await?;
    exact_quote_canary(CANARY_CODE, &quotes)?;
    routes.push(opening_route(
        "RealtimeQuotes",
        "LocalBridgeV1",
        &quotes,
        true,
    )?);

    // 探测指定路由，避免把 Windows 回退成功误报成本地桥就绪。
    let book_bridge = required_opening_bridge("OrderBooks")?;
    let books = book_bridge
        .order_books_with_fallback(std::slice::from_ref(&code), false)
        .await?;
    exact_book_canary(CANARY_CODE, &books)?;
    let profile = if book_bridge.quote_book_external {
        "ExternalV1"
    } else {
        "LocalBridgeV1"
    };
    routes.push(opening_route("OrderBooks", profile, &books, true)?);

    let t0 = required_opening_bridge("T0Evidence")?
        .t0_evidence_batch_async(std::slice::from_ref(&code))
        .await?;
    exact_t0_canary(CANARY_CODE, &t0)?;
    routes.push(opening_t0_route(&t0)?);

    Ok(OpeningReadinessReport {
        routes,
        degraded_routes: Vec::new(),
    })
}

/// Startup banner for the single remote provider-host mode.
pub fn startup_banner() -> String {
    let server = std::env::var("GRPC_MARKET_ADDR").unwrap_or_else(|_| DEFAULT_ADDR.to_string());
    let external =
        if std::env::var_os("GRPC_MARKET_CLIENT_BUNDLE").is_some_and(|value| !value.is_empty()) {
            "configured"
        } else {
            "unconfigured"
        };
    format!(
        "[data_gateway] 数据源模式 = grpc | provider-host = {server} | \
         external-v1 = {external} | 远端 {} ops",
        HOOKED_OPS.len()
    )
}

fn bridge_runtime() -> &'static tokio::runtime::Runtime {
    BRIDGE_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .expect("grpc bridge runtime 创建失败")
    })
}

fn grpc_bridge_sync_timeout_error() -> GatewayError {
    GatewayError::classified(
        "GrpcBridge",
        None,
        "unavailable",
        "grpc_bridge_sync_timeout",
        true,
        "gRPC 同步桥完整 future 超过 20 秒总期限",
    )
}

trait GrpcBridgeSyncError {
    fn grpc_bridge_sync_timeout() -> Self;
}

impl GrpcBridgeSyncError for GatewayError {
    fn grpc_bridge_sync_timeout() -> Self {
        grpc_bridge_sync_timeout_error()
    }
}

impl GrpcBridgeSyncError for OutcomeTransportFailure {
    fn grpc_bridge_sync_timeout() -> Self {
        Self::new(grpc_bridge_sync_timeout_error(), Vec::new())
    }
}

fn run_on_bridge_runtime_with_timeout<F, T, E>(fut: F, timeout: std::time::Duration) -> Result<T, E>
where
    F: std::future::Future<Output = Result<T, E>> + Send,
    T: Send,
    E: GrpcBridgeSyncError + Send,
{
    bridge_runtime().block_on(async move {
        let outcome = tokio::time::timeout(timeout, fut).await;
        outcome.unwrap_or_else(|_| Err(E::grpc_bridge_sync_timeout()))
    })
}

fn block_on_with_timeout<F, T, E>(fut: F, timeout: std::time::Duration) -> Result<T, E>
where
    F: std::future::Future<Output = Result<T, E>> + Send,
    T: Send,
    E: GrpcBridgeSyncError + Send,
{
    match tokio::runtime::Handle::try_current() {
        Ok(_) => std::thread::scope(|scope| {
            scope
                .spawn(move || run_on_bridge_runtime_with_timeout(fut, timeout))
                .join()
                .unwrap_or_else(|_| panic!("grpc 桥 blocking 线程 panic (runtime 上下文路径)"))
        }),
        Err(_) => run_on_bridge_runtime_with_timeout(fut, timeout),
    }
}

/// block_on 判别器 (两路, 任何线程上下文都安全 — 生产 monitor 的同步网关调用
/// 直接在 runtime 线程上发生, library 模式就是阻塞该线程, 桥必须保持同语义
/// 而不是 panic):
/// - runtime 上下文 (Handle 命中): 一律走独立 std 线程 + BRIDGE_RUNTIME 并
///   join。不做 Handle::block_on 是因为这些线程里它要么必 panic — worker task
///   (tokio 红线 "Cannot start a runtime from within a runtime", 2026-08-15
///   生产事故根因) 或 block_on 驱动主线程 (#[tokio::main]/#[tokio::test],
///   try_id 无法区分) — 要么只是碰巧合法 (spawn_blocking)。统一独立线程无
///   上下文误判风险。完整 future 在 owning runtime 内受 BR-243 的 20 秒总期限
///   约束；timeout 先 drop future，再 join helper，禁止 detached worker。
/// - 纯同步线程 (Handle 未命中): 静态 BRIDGE_RUNTIME 直接执行同一总期限。
fn block_on<F, T, E>(fut: F) -> Result<T, E>
where
    F: std::future::Future<Output = Result<T, E>> + Send,
    T: Send,
    E: GrpcBridgeSyncError + Send,
{
    block_on_with_timeout(fut, GRPC_BRIDGE_SYNC_TIMEOUT)
}

/// Reuse the bounded bridge runtime for synchronous Gateway finalizers that
/// need async lifecycle evidence. This does not create another transport owner.
pub(super) fn block_on_gateway<F, T>(future: F) -> Result<T, GatewayError>
where
    F: std::future::Future<Output = Result<T, GatewayError>> + Send,
    T: Send,
{
    block_on(future)
}

/// `realtime_quotes_with_isolation` 的结果。
///
/// 刻意不用 `GatewayBatch`：不同子批的 `batch_id` 不同，把多批结果拼进一个
/// `GatewayBatch` 会伪造批次身份（BR-159 验链会失效）。隔离出来的票单独列，
/// 由调用方决定是走 OrderBooks 兜底还是本轮丢弃。
#[derive(Debug, Clone, Default)]
pub(crate) struct RealtimeQuoteIsolation {
    /// 成功取到的行情（可能来自多个子批，各自带自己的 batch_id）。
    pub quotes: Vec<RealtimeMarketQuote>,
    /// 需要调用方兜底的票：单票仍报 no_last_traded_price，或整批非该原因失败，
    /// 或二分请求数触顶。**没有价格**，不要当 0 用。
    pub isolated: Vec<String>,
    /// 实际发出的请求数，用于观测二分代价。
    pub requests: usize,
    pub failed_requests: usize,
    pub last_failure: Option<&'static str>,
}

/// gRPC 客户端桥: 每 op 一个查询方法, 内部 client.query (§10 重试语义) + convert。
/// 连接是惰性 async (`ensure_connected`, 在方法层做) — 同步方法在 blocking 线程
/// 经 block_on 调用, async 方法在 runtime worker 调用; 首连放在方法层避免
/// bridge_for 里 block_on 在 async 上下文 panic (tokio 禁止)。
pub struct GrpcSource {
    addr: String,
    /// 连接态缓存: None = 尚未连接成功 (失败不缓存, 下次调用重试)。
    /// The cache lock is released before connection/control/query awaits.
    client: AsyncMutex<Option<GrpcMarketClient>>,
    /// Optional authenticated ExternalV1 bundle. The path is never logged.
    external_bundle: Option<PathBuf>,
    /// Opt-in route for ordinary quote/book reads through ExternalV1.
    /// T0Evidence remains on the local bridge; this flag never widens it.
    quote_book_external: bool,
    /// ExternalV1 has a separate channel/profile from the normalized local bridge.
    external_client: AsyncMutex<Option<ExternalClientState>>,
    local_initialization: Arc<tokio::sync::Semaphore>,
    external_initialization: Arc<tokio::sync::Semaphore>,
    /// 2026-11-17：ExternalV1 health/capability 复验有效期。生产为
    /// `EXTERNAL_VERIFY_TTL`（30s）；测试夹具设 0 以保留逐次复验的调用计数断言。
    external_verify_ttl: std::time::Duration,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum LocalSemanticSearchConnectionState {
    Connected { endpoint: String },
    Disconnected,
    Busy,
}

#[derive(Clone)]
pub(crate) struct ConnectedBoardQueries {
    client: GrpcMarketClient,
}

pub(crate) struct RestoredMembershipRequest {
    code: String,
    request_id: String,
    request: QueryRequest,
    profile: ContractProfile,
    acquisition_authority: Option<String>,
    retry_policy: (u32, u64, u64, u64),
    next_attempt: u32,
}

impl RestoredMembershipRequest {
    pub(crate) fn new(
        code: String,
        request_id: String,
        request: QueryRequest,
        profile: ContractProfile,
        acquisition_authority: Option<String>,
        retry_policy: (u32, u64, u64, u64),
        next_attempt: u32,
    ) -> Self {
        Self {
            code,
            request_id,
            request,
            profile,
            acquisition_authority,
            retry_policy,
            next_attempt,
        }
    }
}

pub(crate) struct RestoredDragonTigerRequest {
    date: NaiveDate,
    disclosure_limit: u32,
    stock_limit: usize,
    request_id: String,
    request: QueryRequest,
    profile: ContractProfile,
    acquisition_authority: Option<String>,
    retry_policy: (u32, u64, u64, u64),
    next_attempt: u32,
}

impl RestoredDragonTigerRequest {
    pub(crate) fn new(
        date: NaiveDate,
        disclosure_limit: u32,
        stock_limit: usize,
        request_id: String,
        request: QueryRequest,
        profile: ContractProfile,
        acquisition_authority: Option<String>,
        retry_policy: (u32, u64, u64, u64),
        next_attempt: u32,
    ) -> Self {
        Self {
            date,
            disclosure_limit,
            stock_limit,
            request_id,
            request,
            profile,
            acquisition_authority,
            retry_policy,
            next_attempt,
        }
    }
}

impl ConnectedBoardQueries {
    pub(crate) fn directory_session(
        &self,
        kind: BoardKind,
        limit: u32,
    ) -> Result<BoardQuerySession, GatewayError> {
        self.client
            .board_directory_query(
                serde_json::json!({ "kind": format!("{kind:?}"), "limit": limit }),
            )
            .map_err(|error| map_legacy_durable_query_error(Operation::BoardDirectory, &error))
    }

    pub(crate) fn resume_directory_session(
        &self,
        request: QueryRequest,
        profile: ContractProfile,
        acquisition_authority: Option<&str>,
        retry_policy: (u32, u64, u64, u64),
        next_attempt: u32,
    ) -> Result<BoardQuerySession, GatewayError> {
        self.client
            .resume_board_directory_query(
                request,
                profile,
                acquisition_authority,
                retry_policy,
                next_attempt,
            )
            .map_err(|error| map_legacy_durable_query_error(Operation::BoardDirectory, &error))
    }

    pub(crate) fn memberships_session(
        &self,
        code: &str,
        preferred_provider: Option<&str>,
    ) -> Result<BoardQuerySession, GatewayError> {
        let request = MembershipRequest::try_new(code)?;
        self.client
            .board_memberships_query(request.code().to_owned(), preferred_provider)
            .map_err(|error| map_legacy_durable_query_error(Operation::BoardConstituents, &error))
    }

    pub(crate) fn resume_memberships_session(
        &self,
        restored: RestoredMembershipRequest,
    ) -> Result<BoardQuerySession, GatewayError> {
        let request = MembershipRequest::try_new(&restored.code)?;
        self.client
            .resume_board_memberships_query(
                request.code().to_owned(),
                &restored.request_id,
                restored.request,
                restored.profile,
                restored.acquisition_authority.as_deref(),
                restored.retry_policy,
                restored.next_attempt,
            )
            .map_err(|error| map_legacy_durable_query_error(Operation::BoardConstituents, &error))
    }

    pub(crate) fn directory_completion(
        completion: BoardAttemptCompletion,
    ) -> Result<GatewayBatch<BoardDirectoryFact>, GatewayError> {
        let query = completion
            .processed
            .map_err(|error| map_legacy_durable_query_error(Operation::BoardDirectory, &error))?;
        convert::board_directory(&query)
    }

    pub(crate) fn restore_directory_response(
        profile: ContractProfile,
        acquisition_authority: Option<&str>,
        request_id: &str,
        response: QueryResponse,
    ) -> Result<GatewayBatch<BoardDirectoryFact>, GatewayError> {
        let query = crate::grpc_client::client::board_attempt::project_board_response(
            profile,
            acquisition_authority,
            request_id,
            response,
        )
        .map_err(|error| map_legacy_durable_query_error(Operation::BoardDirectory, &error))?;
        convert::board_directory(&query)
    }

    pub(crate) fn restore_directory_status(
        profile: ContractProfile,
        request_id: &str,
        code: i32,
        details: &[u8],
        trailer: crate::grpc_client::errors::PersistedErrorDetailTrailer<'_>,
        diagnostic: Option<&str>,
    ) -> Option<GatewayError> {
        let method = crate::grpc_contract::methods::MethodIdentity::from_client_operation(
            profile,
            Operation::BoardDirectory,
        )
        .ok()?;
        crate::grpc_client::errors::restore_persisted_status_error(
            code,
            details,
            trailer,
            diagnostic,
            crate::grpc_client::errors::StatusErrorContext::data(method, request_id),
        )
        .map(|error| map_legacy_durable_query_error(Operation::BoardDirectory, &error))
    }

    pub(crate) fn memberships_completion(
        completion: BoardAttemptCompletion,
    ) -> Result<GatewayBatch<BoardMembershipRecord>, GatewayError> {
        let query = completion.processed.map_err(|error| {
            map_legacy_durable_query_error(Operation::BoardConstituents, &error)
        })?;
        convert::board_constituents(&query)
    }

    pub(crate) fn restore_memberships_response(
        profile: ContractProfile,
        acquisition_authority: Option<&str>,
        request_id: &str,
        response: QueryResponse,
    ) -> Result<GatewayBatch<BoardMembershipRecord>, GatewayError> {
        let query = crate::grpc_client::client::board_attempt::project_board_membership_response(
            profile,
            acquisition_authority,
            request_id,
            response,
        )
        .map_err(|error| map_legacy_durable_query_error(Operation::BoardConstituents, &error))?;
        convert::board_constituents(&query)
    }

    pub(crate) fn restore_memberships_status(
        profile: ContractProfile,
        request_id: &str,
        code: i32,
        details: &[u8],
        trailer: crate::grpc_client::errors::PersistedErrorDetailTrailer<'_>,
        diagnostic: Option<&str>,
    ) -> Option<GatewayError> {
        let method = crate::grpc_contract::methods::MethodIdentity::from_client_operation(
            profile,
            Operation::BoardConstituents,
        )
        .ok()?;
        crate::grpc_client::errors::restore_persisted_status_error(
            code,
            details,
            trailer,
            diagnostic,
            crate::grpc_client::errors::StatusErrorContext::data(method, request_id),
        )
        .map(|error| map_legacy_durable_query_error(Operation::BoardConstituents, &error))
    }
}

struct ExternalClientState {
    client: GrpcMarketClient,
    prepared: crate::grpc_client::client::PreparedExternalEndpoint,
    /// 上次 health+capability 复验成功的时刻；None = 从未复验（legacy 发布）。
    verified_at: Option<std::time::SystemTime>,
    /// 最近一次复验通过的 capability 目录，供 TTL 内复用。
    capabilities: Vec<ExternalCapability>,
}

fn market_announcements_request(trading_date: NaiveDate, limit: u32) -> (Operation, Value) {
    let date = trading_date.format("%Y-%m-%d").to_string();
    (
        Operation::MarketAnnouncements,
        serde_json::json!({"start": date, "end": date, "limit": limit}),
    )
}

impl GrpcSource {
    #[cfg(test)]
    pub(crate) fn from_macro_loopback_test_client(client: GrpcMarketClient, addr: String) -> Self {
        Self {
            addr,
            client: AsyncMutex::new(Some(client)),
            external_bundle: None,
            quote_book_external: false,
            external_client: AsyncMutex::new(None),
            local_initialization: Arc::new(tokio::sync::Semaphore::new(1)),
            external_initialization: Arc::new(tokio::sync::Semaphore::new(1)),
            external_verify_ttl: std::time::Duration::ZERO,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_board_loopback_test_client(client: GrpcMarketClient) -> Self {
        Self {
            addr: "http://127.0.0.1:board-loopback-test".to_owned(),
            client: AsyncMutex::new(Some(client)),
            external_bundle: None,
            quote_book_external: false,
            external_client: AsyncMutex::new(None),
            local_initialization: Arc::new(tokio::sync::Semaphore::new(1)),
            external_initialization: Arc::new(tokio::sync::Semaphore::new(1)),
            external_verify_ttl: std::time::Duration::ZERO,
        }
    }

    async fn ensure_connected(&self) -> Result<(), GatewayError> {
        // 2026-10-16 15:06 盘后卡死复盘：这三处 await 原本全无超时，而
        // local_initialization 是 Semaphore::new(1) —— 一处卡住，后续所有 gateway
        // 调用在 acquire_owned() 永久排队，盘后 5.5 小时定时任务全停、15:30 产业链漏发。
        // 每步都加超时 + 耗时日志：超时防住无限挂，日志让下次复现能分清卡在哪一步。
        let permit_started = std::time::Instant::now();
        let _qualification = tokio::time::timeout(
            LOCAL_INIT_PERMIT_TIMEOUT,
            Arc::clone(&self.local_initialization).acquire_owned(),
        )
        .await
        .map_err(|_| {
            GatewayError::unavailable(
                "GrpcBridge",
                None,
                true,
                format!(
                    "local initialization permit 等待超过 {LOCAL_INIT_PERMIT_TIMEOUT:?}（已有调用卡在建连）"
                ),
            )
        })?
        .map_err(|_| {
            GatewayError::unavailable(
                "GrpcBridge",
                None,
                false,
                "Local initialization qualification closed",
            )
        })?;
        let permit_wait_ms = permit_started.elapsed().as_millis();

        {
            let guard = tokio::time::timeout(CLIENT_LOCK_TIMEOUT, self.client.lock())
                .await
                .map_err(|_| {
                    GatewayError::unavailable(
                        "GrpcBridge",
                        None,
                        true,
                        format!("client mutex 等待超过 {CLIENT_LOCK_TIMEOUT:?}"),
                    )
                })?;
            if guard.is_some() {
                if permit_wait_ms > 100 {
                    log::warn!(
                        "[data_gateway] 建连排队耗时 {permit_wait_ms}ms（client 已存在，permit 竞争）"
                    );
                }
                return Ok(());
            }
        }

        let connect_started = std::time::Instant::now();
        let client = tokio::time::timeout(CONNECT_TIMEOUT, GrpcMarketClient::connect(&self.addr))
            .await
            .map_err(|_| {
                GatewayError::unavailable(
                    "GrpcBridge",
                    None,
                    true,
                    format!("gRPC 服务端 {} 建连超过 {CONNECT_TIMEOUT:?}", self.addr),
                )
            })?
            .map_err(|e| {
                GatewayError::unavailable(
                    "GrpcBridge",
                    None,
                    true,
                    format!("gRPC 服务端 {} 不可达: {e}", self.addr),
                )
            })?;
        let connect_ms = connect_started.elapsed().as_millis();

        {
            let mut guard = tokio::time::timeout(CLIENT_LOCK_TIMEOUT, self.client.lock())
                .await
                .map_err(|_| {
                    GatewayError::unavailable(
                        "GrpcBridge",
                        None,
                        true,
                        format!("client mutex 写入等待超过 {CLIENT_LOCK_TIMEOUT:?}"),
                    )
                })?;
            *guard = Some(client);
        }
        log::info!(
            "[data_gateway] gRPC 桥已连接: server={} permit_wait={}ms connect={}ms",
            self.addr,
            permit_wait_ms,
            connect_ms
        );
        Ok(())
    }

    pub(crate) async fn connected_board_queries(
        &self,
    ) -> Result<ConnectedBoardQueries, GatewayError> {
        self.ensure_connected().await?;
        let client = {
            let guard = self.client.lock().await;
            guard
                .as_ref()
                .expect("ensure_connected 后必有 client")
                .clone()
        };
        Ok(ConnectedBoardQueries { client })
    }

    pub fn addr(&self) -> &str {
        &self.addr
    }

    async fn query_op(&self, op: Operation, params: Value) -> Result<QueryResult, GatewayError> {
        self.query_op_with_provider(op, params, None).await
    }

    /// ExternalV1 的时间戳由 Windows 主机生成；Mac/Windows 时钟不是同一时钟，
    /// 实测 observed_at 可比 Mac 的 now 早/晚几十毫秒。只给外部 quote/book
    /// 的 consumer 时间门留 2s 未来偏斜；本地桥仍使用精确 now。
    fn quote_book_conversion_now(&self) -> DateTime<chrono::Utc> {
        let now = chrono::Utc::now();
        if self.quote_book_external {
            now + chrono::Duration::seconds(2)
        } else {
            now
        }
    }

    /// Same as [`Self::query_op`] with an explicit provider route. Only the
    /// ExternalV1 profile carries it; LocalBridgeV1 ignores the hint.
    async fn query_op_with_provider(
        &self,
        op: Operation,
        params: Value,
        preferred_provider: Option<&str>,
    ) -> Result<QueryResult, GatewayError> {
        #[cfg(test)]
        if let Some(result) = take_test_query_response() {
            return result.map_err(|error| map_current_routed_query_error(op, &error));
        }
        if self.quote_book_external
            && preferred_provider.is_none()
            && matches!(op, Operation::RealtimeQuotes | Operation::OrderBooks)
        {
            let codes = params
                .get("codes")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    GatewayError::invalid_request(
                        "GrpcExternalV1",
                        "RealtimeQuotes/OrderBooks 需要 codes 数组",
                    )
                })?
                .iter()
                .map(|value| {
                    value.as_str().map(str::to_owned).ok_or_else(|| {
                        GatewayError::invalid_request(
                            "GrpcExternalV1",
                            "RealtimeQuotes/OrderBooks 的 codes 必须是字符串",
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let external_op = match op {
                Operation::RealtimeQuotes => ExternalOperation::RealtimeQuotes,
                Operation::OrderBooks => ExternalOperation::OrderBooks,
                _ => unreachable!(),
            };
            return self
                .query_external_native_op(
                    external_op,
                    crate::grpc_contract::params::instruments_for(&codes),
                )
                .await;
        }
        self.ensure_connected().await?;
        // BR-243: 锁只保护惰性连接初始化, 查询必须并发。全局锁覆盖整个
        // query await 会让一个慢 op (如 tdx-smart failover 20s+) 阻塞所有
        // 排队请求, 排队者超过 GRPC_BRIDGE_SYNC_TIMEOUT 后全部超时取消。
        let mut client = {
            let guard = tokio::time::timeout(CLIENT_LOCK_TIMEOUT, self.client.lock())
                .await
                .map_err(|_| {
                    GatewayError::unavailable(
                        "GrpcBridge",
                        None,
                        true,
                        format!("query_op client mutex 等待超过 {CLIENT_LOCK_TIMEOUT:?}"),
                    )
                })?;
            guard
                .as_ref()
                .expect("ensure_connected 后必有 client")
                .clone()
        };
        client
            .query_with_provider(op, params, preferred_provider)
            .await
            .map_err(|e| map_current_routed_query_error(op, &e))
    }

    pub(crate) async fn board_directory_query_session(
        &self,
        kind: BoardKind,
        limit: u32,
    ) -> Result<BoardQuerySession, GatewayError> {
        self.connected_board_queries()
            .await?
            .directory_session(kind, limit)
    }

    pub(crate) async fn resume_board_directory_query_session(
        &self,
        request: QueryRequest,
        profile: ContractProfile,
        acquisition_authority: Option<&str>,
        retry_policy: (u32, u64, u64, u64),
        next_attempt: u32,
    ) -> Result<BoardQuerySession, GatewayError> {
        self.connected_board_queries()
            .await?
            .resume_directory_session(
                request,
                profile,
                acquisition_authority,
                retry_policy,
                next_attempt,
            )
    }

    pub(crate) async fn dragon_tiger_query_session(
        &self,
        date: NaiveDate,
        disclosure_limit: u32,
        stock_limit: usize,
    ) -> Result<BoardQuerySession, GatewayError> {
        self.ensure_connected().await?;
        let client = {
            let guard = self.client.lock().await;
            guard
                .as_ref()
                .expect("ensure_connected 后必有 client")
                .clone()
        };
        client
            .dragon_tiger_query(
                date.format("%Y-%m-%d").to_string(),
                disclosure_limit,
                stock_limit,
            )
            .map_err(|error| map_legacy_durable_query_error(Operation::DragonTiger, &error))
    }

    pub(crate) async fn resume_dragon_tiger_query_session(
        &self,
        restored: RestoredDragonTigerRequest,
    ) -> Result<BoardQuerySession, GatewayError> {
        self.ensure_connected().await?;
        let client = {
            let guard = self.client.lock().await;
            guard
                .as_ref()
                .expect("ensure_connected 后必有 client")
                .clone()
        };
        let RestoredDragonTigerRequest {
            date,
            disclosure_limit,
            stock_limit,
            request_id,
            request,
            profile,
            acquisition_authority,
            retry_policy,
            next_attempt,
        } = restored;
        let date = date.format("%Y-%m-%d").to_string();
        client
            .resume_dragon_tiger_query(
                &date,
                disclosure_limit,
                stock_limit,
                &request_id,
                request,
                profile,
                acquisition_authority.as_deref(),
                retry_policy,
                next_attempt,
            )
            .map_err(|error| map_legacy_durable_query_error(Operation::DragonTiger, &error))
    }

    pub(crate) fn dragon_tiger_completion(
        completion: BoardAttemptCompletion,
    ) -> Result<GatewayBatch<DragonTigerStockReview>, GatewayError> {
        let query = completion
            .processed
            .map_err(|error| map_legacy_durable_query_error(Operation::DragonTiger, &error))?;
        convert::dragon_tiger(&query)
    }

    pub(crate) fn restore_dragon_tiger_response(
        profile: ContractProfile,
        acquisition_authority: Option<&str>,
        request_id: &str,
        response: QueryResponse,
    ) -> Result<GatewayBatch<DragonTigerStockReview>, GatewayError> {
        let query = crate::grpc_client::client::board_attempt::project_dragon_tiger_response(
            profile,
            acquisition_authority,
            request_id,
            response,
        )
        .map_err(|error| map_legacy_durable_query_error(Operation::DragonTiger, &error))?;
        convert::dragon_tiger(&query)
    }

    pub(crate) fn restore_dragon_tiger_status(
        profile: ContractProfile,
        request_id: &str,
        code: i32,
        details: &[u8],
        trailer: crate::grpc_client::errors::PersistedErrorDetailTrailer<'_>,
        diagnostic: Option<&str>,
    ) -> Option<GatewayError> {
        let method = crate::grpc_contract::methods::MethodIdentity::from_client_operation(
            profile,
            Operation::DragonTiger,
        )
        .ok()?;
        crate::grpc_client::errors::restore_persisted_status_error(
            code,
            details,
            trailer,
            diagnostic,
            crate::grpc_client::errors::StatusErrorContext::data(method, request_id),
        )
        .map(|error| map_legacy_durable_query_error(Operation::DragonTiger, &error))
    }

    pub(crate) fn board_directory_completion(
        completion: BoardAttemptCompletion,
    ) -> Result<GatewayBatch<BoardDirectoryFact>, GatewayError> {
        ConnectedBoardQueries::directory_completion(completion)
    }

    pub(crate) fn restore_board_directory_response(
        profile: ContractProfile,
        acquisition_authority: Option<&str>,
        request_id: &str,
        response: QueryResponse,
    ) -> Result<GatewayBatch<BoardDirectoryFact>, GatewayError> {
        ConnectedBoardQueries::restore_directory_response(
            profile,
            acquisition_authority,
            request_id,
            response,
        )
    }

    pub(crate) fn restore_board_directory_status(
        profile: ContractProfile,
        request_id: &str,
        code: i32,
        details: &[u8],
        trailer: crate::grpc_client::errors::PersistedErrorDetailTrailer<'_>,
        diagnostic: Option<&str>,
    ) -> Option<GatewayError> {
        ConnectedBoardQueries::restore_directory_status(
            profile, request_id, code, details, trailer, diagnostic,
        )
    }

    /// BR-251 has a local-only generated RPC that is intentionally absent from
    /// `GrpcMarketClient::data_call`: R-13 keeps that production router frozen.
    /// This narrow client still uses the shared envelope/auth contract and
    /// returns the server's real BR-159 receipt for client-side re-admission.
    async fn query_benchmark_op(&self, params: Value) -> Result<QueryResult, BenchmarkGrpcFailure> {
        let request =
            crate::grpc_client::envelope::build_query_request(Operation::BenchmarkBars, params)
                .map_err(|error| {
                    local_benchmark_failure(benchmark_transport_error(
                        "invalid_request",
                        "benchmark_request_envelope_invalid",
                        false,
                        format!("BenchmarkBars request envelope rejected: {error}"),
                    ))
                })?;
        let request_id = request
            .context
            .as_ref()
            .map(|context| context.request_id.clone())
            .ok_or_else(|| {
                local_benchmark_failure(benchmark_transport_error(
                    "invalid_request",
                    "benchmark_request_identity_missing",
                    false,
                    "BenchmarkBars request envelope has no request_id",
                ))
            })?;
        let endpoint = tonic::transport::Endpoint::from_shared(self.addr.clone())
            .map_err(|error| {
                local_benchmark_failure(benchmark_transport_error(
                    "invalid_request",
                    "grpc_address_invalid",
                    false,
                    format!("BenchmarkBars gRPC address rejected: {error}"),
                ))
            })?
            .timeout(GRPC_BRIDGE_SYNC_TIMEOUT);
        let channel = endpoint.connect().await.map_err(|error| {
            local_benchmark_failure(benchmark_transport_error(
                "unavailable",
                "grpc_connect_failed",
                true,
                format!(
                    "BenchmarkBars gRPC server {} unavailable: {error}",
                    self.addr
                ),
            ))
        })?;
        let mut client = crate::grpc_client::pb::magic::market::v1::market_data_service_client::MarketDataServiceClient::new(channel);
        let mut request = tonic::Request::new(request);
        crate::grpc_client::auth::attach_bearer(&mut request).map_err(|error| {
            local_benchmark_failure(benchmark_transport_error(
                "invalid_request",
                "grpc_auth_metadata_invalid",
                false,
                format!("BenchmarkBars bearer metadata rejected: {error}"),
            ))
        })?;
        let response = client
            .benchmark_bars(request)
            .await
            .map_err(|status| classify_benchmark_status(&request_id, status))?
            .into_inner();
        parse_benchmark_query_response(&request_id, response)
    }

    async fn ensure_external_connected(
        &self,
        method: ExternalMethod,
    ) -> Result<(GrpcMarketClient, Vec<ExternalCapability>), GatewayError> {
        // 2026-11-17（审查修复）：TTL 快路径必须在 permit 之前。只把频率降到
        // 每 30s 一次仍然会在复验慢时把 permit 占满 10s，并发消费者照样饿死；
        // 只有不取 permit 才算把饥饿消掉。
        if let Some((client, capabilities)) = self.cached_external_verification().await? {
            require_external_capability(&capabilities, method)?;
            return Ok((client, capabilities));
        }

        // 与 ensure_connected 同样的防护（2026-10-17）：permit 与建连原本无超时。
        let _qualification = tokio::time::timeout(
            LOCAL_INIT_PERMIT_TIMEOUT,
            Arc::clone(&self.external_initialization).acquire_owned(),
        )
        .await
        .map_err(|_| {
            GatewayError::unavailable(
                "GrpcExternalV1",
                None,
                true,
                format!("external initialization permit 等待超过 {LOCAL_INIT_PERMIT_TIMEOUT:?}"),
            )
        })?
        .map_err(|_| {
            GatewayError::unavailable(
                "GrpcExternalV1",
                None,
                false,
                "External initialization qualification closed",
            )
        })?;
        // Remove the cached generation before awaiting. Failure or cancellation
        // spends this cache entry; the next acquisition makes one fresh dial
        // and repeats every gate. Never retry this acquisition transparently.
        let cached = tokio::time::timeout(CLIENT_LOCK_TIMEOUT, self.external_client.lock())
            .await
            .map_err(|_| {
                GatewayError::unavailable(
                    "GrpcExternalV1",
                    None,
                    true,
                    format!("external_client mutex 等待超过 {CLIENT_LOCK_TIMEOUT:?}"),
                )
            })?
            .take();
        if let Some(mut state) = cached {
            let health = state
                .client
                .get_external_health()
                .await
                .map_err(map_external_connection_error)?;
            require_external_health_qualified(&health)?;
            let capabilities = state
                .client
                .get_external_capabilities()
                .await
                .map_err(map_external_connection_error)?;
            require_external_capability(&capabilities, method)?;
            state.verified_at = Some(std::time::SystemTime::now());
            state.capabilities = capabilities.clone();
            let client = state.client.clone();
            self.store_external_state(state).await?;
            return Ok((client, capabilities));
        }
        let bundle = self.external_bundle.as_ref().ok_or_else(|| {
            GatewayError::classified(
                "GrpcExternalV1",
                None,
                "unavailable",
                "external_bundle_unconfigured",
                false,
                "ExternalV1 client-bundle 未配置",
            )
        })?;
        if !bundle.is_absolute() {
            return Err(GatewayError::classified(
                "GrpcExternalV1",
                None,
                "invalid_request",
                "external_bundle_invalid",
                false,
                "ExternalV1 client-bundle 必须是绝对路径",
            ));
        }

        let prepared = GrpcMarketClient::prepare_client_bundle(bundle)
            .map_err(map_external_connection_error)?;
        let mut client = tokio::time::timeout(CONNECT_TIMEOUT, prepared.connect_once())
            .await
            .map_err(|_| {
                GatewayError::unavailable(
                    "GrpcExternalV1",
                    None,
                    true,
                    format!("ExternalV1 建连超过 {CONNECT_TIMEOUT:?}"),
                )
            })?
            .map_err(map_external_connection_error)?;
        let health = client
            .get_external_health()
            .await
            .map_err(map_external_connection_error)?;
        require_external_health_qualified(&health)?;
        let capabilities = client
            .get_external_capabilities()
            .await
            .map_err(map_external_connection_error)?;
        require_external_capability(&capabilities, method)?;
        log::info!(
            "[data_gateway] ExternalV1 已通过 health/capability gate: method={}",
            method.as_str_name()
        );
        self.store_external_state(ExternalClientState {
            client: client.clone(),
            prepared,
            verified_at: Some(std::time::SystemTime::now()),
            capabilities: capabilities.clone(),
        })
        .await?;
        Ok((client, capabilities))
    }

    /// TTL 内已复验的客户端快照。不取 permit、不消费缓存；只读拷贝。
    ///
    /// 时钟用 `SystemTime`（墙钟）而不是 `Instant`：Darwin 的 Instant 是
    /// mach_absolute_time，macOS 睡眠期间不递增，会让“30 秒陈旧上界”在睡眠后失效。
    async fn cached_external_verification(
        &self,
    ) -> Result<Option<(GrpcMarketClient, Vec<ExternalCapability>)>, GatewayError> {
        if self.external_verify_ttl.is_zero() {
            return Ok(None);
        }
        let guard = tokio::time::timeout(CLIENT_LOCK_TIMEOUT, self.external_client.lock())
            .await
            .map_err(|_| {
                GatewayError::unavailable(
                    "GrpcExternalV1",
                    None,
                    true,
                    format!("external_client mutex 等待超过 {CLIENT_LOCK_TIMEOUT:?}"),
                )
            })?;
        let Some(state) = guard.as_ref() else {
            return Ok(None);
        };
        let fresh = state
            .verified_at
            .map(|at| match std::time::SystemTime::now().duration_since(at) {
                Ok(age) => age <= self.external_verify_ttl,
                Err(_) => false, // 墙钟回拨：按陈旧处理
            })
            .unwrap_or(false);
        if !fresh {
            return Ok(None);
        }
        Ok(Some((state.client.clone(), state.capabilities.clone())))
    }

    async fn store_external_state(&self, state: ExternalClientState) -> Result<(), GatewayError> {
        let mut guard = tokio::time::timeout(CLIENT_LOCK_TIMEOUT, self.external_client.lock())
            .await
            .map_err(|_| {
                GatewayError::unavailable(
                    "GrpcExternalV1",
                    None,
                    true,
                    format!("external_client mutex 回写等待超过 {CLIENT_LOCK_TIMEOUT:?}"),
                )
            })?;
        *guard = Some(state);
        Ok(())
    }

    /// 查询失败即作废已验证状态：死连接/失格 service 不再在 TTL 内被复用。
    async fn invalidate_external_verification(&self) {
        match tokio::time::timeout(CLIENT_LOCK_TIMEOUT, self.external_client.lock()).await {
            Ok(mut guard) => {
                *guard = None;
            }
            Err(_) => log::warn!(
                "[data_gateway] ExternalV1 缓存作废超时（{CLIENT_LOCK_TIMEOUT:?}），下一次仍会重新复验"
            ),
        }
    }

    async fn query_external_op(
        &self,
        operation: Operation,
        params: Value,
    ) -> Result<QueryResult, GatewayError> {
        #[cfg(test)]
        if let Some(result) = take_test_query_response() {
            return result.map_err(|error| map_external_query_error(operation, &error));
        }
        let method = external_query_method(operation)?;
        crate::grpc_client::external_v1::build_external_query_request(operation, params.clone())
            .map_err(|_| {
                GatewayError::classified(
                    "GrpcExternalV1",
                    None,
                    "invalid_request",
                    "external_contract_rejected",
                    false,
                    "ExternalV1 operation 或参数未在交付合同中冻结",
                )
            })?;
        let (mut client, _) = self.ensure_external_connected(method).await?;
        match client.query(operation, params).await {
            Ok(result) => Ok(result),
            Err(error) => {
                self.invalidate_external_verification().await;
                Err(map_external_query_error(operation, &error))
            }
        }
    }

    fn normalize_external_quote_book_records(
        result: &mut QueryResult,
        operation: ExternalOperation,
        fallback_now: Option<DateTime<chrono::Utc>>,
    ) -> Result<(), GatewayError> {
        const CAPABILITY: &str = "ExternalQuoteBook";
        let (schema, quote) = match operation {
            ExternalOperation::RealtimeQuotes => ("market.realtime_quotes", true),
            ExternalOperation::OrderBooks => ("market.order_books", false),
            _ => return Ok(()),
        };
        let provider = convert::parse_provider(&result.selected_provider)?;
        let observed_at = super::parse_evidence_instant(
            CAPABILITY,
            provider,
            "observed_at",
            &result.observed_at,
        )?;
        let batch_source_at = result.source_at.clone();
        let mut values = Vec::with_capacity(result.records.len());
        for record in &result.records {
            let value: Value = serde_json::from_slice(&record.data).map_err(|error| {
                GatewayError::invalid_evidence(
                    CAPABILITY,
                    None,
                    format!("external record is not canonical JSON: {error}"),
                )
            })?;
            // 规范化要投影成共享批次时间，不能让较早的首条掩盖另一只票的未来时间。
            let invalid = || {
                GatewayError::invalid_evidence(
                    CAPABILITY,
                    Some(provider),
                    "ExternalV1 单票时间、单位或批次身份不符",
                )
            };
            let source_at = super::parse_evidence_instant(
                CAPABILITY,
                provider,
                "record.source_at",
                value["source_at"].as_str().ok_or_else(invalid)?,
            )?;
            if source_at > observed_at
                || value
                    .get("observed_at")
                    .is_some_and(|v| v.as_str() != Some(result.observed_at.as_str()))
            {
                return Err(invalid());
            }
            if let Some(now) = fallback_now {
                if value["batch_id"].as_str() != Some(result.batch_id.as_str())
                    || value["provider"].as_str() != Some(result.selected_provider.as_str())
                    || (quote && value["change_percent"]["unit"] != "Percent")
                    || now - source_at > chrono::Duration::seconds(5)
                    || source_at - now > chrono::Duration::seconds(2)
                {
                    return Err(invalid());
                }
                let instrument = &value["instrument"];
                let code = instrument["code"].as_str().ok_or_else(invalid)?;
                let expected_schema = if quote {
                    "magic.market.quote"
                } else {
                    "magic.market.order_book"
                };
                if provider != ProviderId::Tencent
                    || record.schema != expected_schema
                    || record.schema_version != 1
                    || record.content_type != "application/json; charset=utf-8"
                    || value["status"] != "Available"
                    || value["observed_at"] != result.observed_at
                    || code.len() != 6
                    || !code.bytes().all(|c| c.is_ascii_digit())
                    || serde_json::from_value::<crate::market_domain::InstrumentId>(
                        instrument.clone(),
                    )
                    .map_err(|_| invalid())?
                        != convert::instrument_for(code, CAPABILITY)?
                {
                    return Err(invalid());
                }
            }
            let code = value
                .get("instrument")
                .and_then(|instrument| instrument.get("code"))
                .and_then(Value::as_str)
                .or_else(|| value.get("code").and_then(Value::as_str))
                .ok_or_else(|| {
                    GatewayError::invalid_evidence(
                        CAPABILITY,
                        None,
                        "external record has no instrument.code",
                    )
                })?;
            let mut normalized = serde_json::Map::new();
            normalized.insert("code".to_owned(), Value::String(code.to_owned()));
            if quote {
                if let Some(name) = value.get("name").and_then(Value::as_str) {
                    normalized.insert("name".to_owned(), Value::String(name.to_owned()));
                }
                for key in ["price", "previous_close"] {
                    if let Some(field) = value.get(key) {
                        normalized.insert(key.to_owned(), field.clone());
                    }
                }
                let change_percent = value
                    .get("change_pct")
                    .filter(|_| fallback_now.is_none())
                    .cloned()
                    .or_else(|| {
                        value
                            .get("change_percent")
                            .and_then(|percent| percent.get("value"))
                            .cloned()
                    })
                    .unwrap_or(Value::Null);
                normalized.insert("change_pct".to_owned(), change_percent);
            } else {
                for key in ["bids", "asks", "total_bid_quantity", "total_ask_quantity"] {
                    if let Some(field) = value.get(key) {
                        normalized.insert(key.to_owned(), field.clone());
                    }
                }
            }
            normalized.insert(
                "source_at".to_owned(),
                Value::String(batch_source_at.clone()),
            );
            values.push(Value::Object(normalized));
        }
        let data = serde_json::to_vec(&Value::Array(values)).map_err(|error| {
            GatewayError::invalid_evidence(
                CAPABILITY,
                None,
                format!("cannot encode canonical external array: {error}"),
            )
        })?;
        result.records = vec![crate::grpc_client::envelope::CanonicalRecord {
            schema: schema.to_owned(),
            schema_version: 1,
            content_type: "application/json; charset=utf-8".to_owned(),
            data,
        }];
        Ok(())
    }

    async fn query_external_native_op(
        &self,
        operation: ExternalOperation,
        params: Value,
    ) -> Result<QueryResult, GatewayError> {
        #[cfg(test)]
        if let Some(result) = take_test_query_response() {
            return result.map_err(|error| {
                map_external_query_error_named(&format!("{operation:?}"), &error)
            });
        }
        crate::grpc_client::external_v1::build_external_native_query_request(
            operation,
            params.clone(),
        )
        .map_err(|_| {
            GatewayError::classified(
                "GrpcExternalV1",
                None,
                "invalid_request",
                "external_contract_rejected",
                false,
                "ExternalV1 operation 或参数未在交付合同中冻结",
            )
        })?;
        let (mut client, _) = self
            .ensure_external_connected(known_external_method(operation))
            .await?;
        let mut result = match client.query_external_native(operation, params).await {
            Ok(result) => result,
            Err(error) => {
                self.invalidate_external_verification().await;
                return Err(map_external_query_error_named(
                    &format!("{operation:?}"),
                    &error,
                ));
            }
        };
        let fallback_now = (matches!(
            operation,
            ExternalOperation::RealtimeQuotes | ExternalOperation::OrderBooks
        ) && !self.quote_book_external)
            .then(chrono::Utc::now);
        Self::normalize_external_quote_book_records(&mut result, operation, fallback_now)?;
        Ok(result)
    }

    /// op 67 QualifiedTradingFacts（provider-observed 观察值）。
    ///
    /// 与 `trading_facts_authority`（Authority 语义）**不是一回事**：
    /// 这里拿到的是对端观察值（delisted 不产出、裸 f64 价带、无 suspension），
    /// 解析必须走 `provider_observed_trading_facts::parse_fact`，不得塞进权威模型。
    pub async fn qualified_trading_facts_async(
        &self,
        params: Value,
    ) -> Result<QueryResult, GatewayError> {
        self.query_external_native_op(ExternalOperation::QualifiedTradingFacts, params)
            .await
    }

    /// op 67 的同步封装（paper 执行价的 provider-observed 价带兜底用）。
    ///
    /// 与 `trading_facts_authority`（Authority 语义）**不是一回事**；返回的是
    /// 对端观察值，调用方必须走 `provider_observed_trading_facts::parse_fact`。
    pub fn qualified_trading_facts(&self, params: Value) -> Result<QueryResult, GatewayError> {
        block_on_with_timeout(
            self.qualified_trading_facts_async(params),
            GRPC_BRIDGE_SYNC_TIMEOUT,
        )
    }

    pub async fn current_auction_observations_async(
        &self,
        request: &crate::data_gateway::current_auction_observations::CurrentAuctionRequest,
    ) -> Result<
        GatewayBatch<crate::data_gateway::current_auction_observations::CurrentAuctionObservation>,
        GatewayError,
    > {
        let response = self
            .query_external_native_op(
                ExternalOperation::CurrentAuctionObservations,
                request.params(),
            )
            .await?;
        crate::data_gateway::current_auction_observations::convert_response(request, &response)
    }

    pub async fn economic_release_observations_async(
        &self,
        request: &crate::data_gateway::economic_release_observations::EconomicReleaseObservationsRequest,
    ) -> Result<GatewayBatch<EconomicReleaseFact>, GatewayError> {
        let response = self
            .query_external_native_op(
                ExternalOperation::EconomicReleaseObservations,
                request.params(),
            )
            .await?;
        crate::data_gateway::economic_release_observations::convert_response(request, &response)
    }

    pub async fn economic_release_schedule_async(
        &self,
        request: &crate::data_gateway::economic_release_schedule::EconomicReleaseScheduleRequest,
    ) -> Result<
        GatewayBatch<crate::data_gateway::economic_release_schedule::EconomicReleaseScheduleEntry>,
        GatewayError,
    > {
        let response = self
            .query_external_native_op(ExternalOperation::EconomicReleaseSchedule, request.params())
            .await?;
        crate::data_gateway::economic_release_schedule::convert_response(request, &response)
    }

    // ---------- 6 个首批 op (M2) ----------

    pub async fn realtime_quotes_async(
        &self,
        codes: &[String],
    ) -> Result<GatewayBatch<RealtimeMarketQuote>, GatewayError> {
        require_valid_requested_codes("RealtimeMarketQuotes", codes)?;
        let q = self
            .query_op(
                Operation::RealtimeQuotes,
                serde_json::json!({ "codes": codes }),
            )
            .await?;
        let batch = convert::realtime_quotes_at(&q, self.quote_book_conversion_now())?;
        let returned = batch
            .records()
            .iter()
            .map(|record| record.code.clone())
            .collect::<Vec<_>>();
        require_exact_response_codes(
            "RealtimeMarketQuotes",
            codes,
            &returned,
            batch.evidence().provider,
        )?;
        Ok(batch)
    }

    /// 仅用于允许逐票降级的消费者。先遍历所有合法页，再二分失败页，
    /// 防止前面一只停牌股票耗尽预算。每条报价保留实际子批次的证据。
    pub(crate) async fn realtime_quotes_with_isolation(
        &self,
        codes: &[String],
    ) -> RealtimeQuoteIsolation {
        self.isolate_quotes(codes, crate::calendar::can_trade_now())
            .await
    }

    async fn isolate_quotes(&self, codes: &[String], trading: bool) -> RealtimeQuoteIsolation {
        const MAX_REQUESTS: usize = 64;
        const PAGE_SIZE: usize = 50;
        let mut result = RealtimeQuoteIsolation::default();
        let mut queue: std::collections::VecDeque<_> =
            codes.chunks(PAGE_SIZE).map(|page| (page, true)).collect();
        while let Some((chunk, original)) = queue.pop_front() {
            if result.requests >= MAX_REQUESTS {
                result.isolated.extend_from_slice(chunk);
                continue;
            }
            result.requests += 1;
            match self.realtime_quotes_async(chunk).await {
                Ok(GatewayBatch::Available { records, .. }) => result.quotes.extend(records),
                Ok(GatewayBatch::VerifiedEmpty(_)) => result.isolated.extend_from_slice(chunk),
                Err(error) => {
                    result.failed_requests += 1;
                    result.last_failure = Some(error.reason_code());
                    // 只为原始页尝试一次完整替代，保留尚未访问的本地页预算。
                    // 二分出的子页不再访问 Windows，两端报价从不拼成一个批次。
                    if original
                        && result.requests + queue.len() < MAX_REQUESTS
                        && trading
                        && !self.quote_book_external
                        && self.external_bundle.is_some()
                        && error.retryable()
                        && error.reason_code() == "no_verified_batch"
                    {
                        result.requests += 1;
                        match self.external_quote_page(chunk).await {
                            Ok(GatewayBatch::Available { records, .. }) => {
                                result.quotes.extend(records);
                                continue;
                            }
                            Ok(GatewayBatch::VerifiedEmpty(_)) => {}
                            Err(fallback) => {
                                result.failed_requests += 1;
                                result.last_failure = Some(fallback.reason_code());
                            }
                        }
                    }
                    if chunk.len() == 1 {
                        result.isolated.extend_from_slice(chunk);
                    } else {
                        let (left, right) = chunk.split_at(chunk.len() / 2);
                        queue.push_back((left, false));
                        queue.push_back((right, false));
                    }
                }
            }
        }
        result
    }

    /// Quote-only permissive ingress. Shared evidence stays strict while
    /// missing rows and bindable record-local failures are classified by the
    /// quote-specific coverage layer.
    pub(crate) async fn realtime_quote_candidates_async(
        &self,
        codes: &[String],
    ) -> Result<GatewayBatch<RealtimeMarketQuote>, GatewayError> {
        require_valid_requested_codes("RealtimeMarketQuotes", codes)?;
        let local = self
            .query_op(
                Operation::RealtimeQuotes,
                serde_json::json!({ "codes": codes }),
            )
            .await;
        match local {
            Ok(q) => convert::realtime_quote_candidates_at(&q, self.quote_book_conversion_now()),
            Err(error)
                if !self.quote_book_external
                    && self.external_bundle.is_some()
                    && codes.len() <= 50
                    && error.reason_code() == "no_verified_batch"
                    && crate::calendar::can_trade_now() =>
            {
                // 保持原请求整体性。只允许完整、新鲜的另一批行情，不合并两端的子集。
                log::warn!(
                    "[行情] 本地整批不可用，尝试 ExternalV1 count={} reason={error}",
                    codes.len()
                );
                self.external_quote_page(codes).await
            }
            Err(error) => Err(error),
        }
    }

    async fn external_quote_page(
        &self,
        codes: &[String],
    ) -> Result<GatewayBatch<RealtimeMarketQuote>, GatewayError> {
        let q = self
            .query_external_native_op(
                ExternalOperation::RealtimeQuotes,
                crate::grpc_contract::params::instruments_for(codes),
            )
            .await?;
        Self::fresh_external_quote_batch(codes, &q, chrono::Utc::now())
    }

    fn fresh_external_quote_batch(
        codes: &[String],
        q: &QueryResult,
        now: DateTime<chrono::Utc>,
    ) -> Result<GatewayBatch<RealtimeMarketQuote>, GatewayError> {
        let batch = convert::realtime_quotes_at(q, now + chrono::Duration::seconds(2))?;
        let returned: Vec<_> = batch.records().iter().map(|r| r.code.clone()).collect();
        require_exact_response_codes(
            "RealtimeMarketQuotes",
            codes,
            &returned,
            batch.evidence().provider,
        )?;
        if batch
            .records()
            .iter()
            .any(|r| now - r.source_at > chrono::Duration::seconds(5))
        {
            return Err(GatewayError::classified(
                "RealtimeMarketQuotes",
                Some(batch.evidence().provider),
                "stale",
                "realtime_source_stale",
                true,
                "ExternalV1 报价来源时间超过 5 秒",
            ));
        }
        Ok(batch)
    }

    pub(crate) fn realtime_quote_candidates(
        &self,
        codes: &[String],
    ) -> Result<GatewayBatch<RealtimeMarketQuote>, GatewayError> {
        block_on(self.realtime_quote_candidates_async(codes))
    }

    /// 同步包装 (spawn_blocking / 纯同步线程)。
    pub fn realtime_quotes(
        &self,
        codes: &[String],
    ) -> Result<GatewayBatch<RealtimeMarketQuote>, GatewayError> {
        block_on(self.realtime_quotes_async(codes))
    }

    pub async fn minute_data_async(
        &self,
        code: &str,
    ) -> Result<GatewayBatch<MarketMinutePoint>, GatewayError> {
        let q = self
            .query_op(
                Operation::MinuteData,
                serde_json::json!({ "codes": [code] }),
            )
            .await?;
        convert::minute_data(&q)
    }

    pub fn minute_data(&self, code: &str) -> Result<GatewayBatch<MarketMinutePoint>, GatewayError> {
        block_on(self.minute_data_async(code))
    }

    /// 7.4：分钟线走 ExternalV1（Sina）。date 为 None 时由服务端选最近交易日。
    pub async fn minute_data_external_async(
        &self,
        code: &str,
        date: Option<NaiveDate>,
    ) -> Result<GatewayBatch<MarketMinutePoint>, GatewayError> {
        let instrument = production_equity_instrument(code)?;
        let mut params = serde_json::json!({ "instrument": instrument });
        if let Some(date) = date {
            params["date"] = Value::String(date.format("%Y-%m-%d").to_string());
        }
        let q = self
            .query_external_native_op(ExternalOperation::MinuteData, params)
            .await?;
        convert::external_minute_data(&q, code)
    }

    pub fn minute_data_external(
        &self,
        code: &str,
        date: Option<NaiveDate>,
    ) -> Result<GatewayBatch<MarketMinutePoint>, GatewayError> {
        block_on(self.minute_data_external_async(code, date))
    }

    pub async fn order_books_async(
        &self,
        codes: &[String],
    ) -> Result<GatewayBatch<MarketOrderBook>, GatewayError> {
        self.order_books_with_fallback(codes, crate::calendar::can_trade_now())
            .await
    }

    async fn order_books_with_fallback(
        &self,
        codes: &[String],
        allow_fallback: bool,
    ) -> Result<GatewayBatch<MarketOrderBook>, GatewayError> {
        require_valid_requested_codes("MarketOrderBooks", codes)?;
        let result = self
            .query_op(Operation::OrderBooks, serde_json::json!({ "codes": codes }))
            .await;
        let batch = match result {
            Ok(q) => convert::order_books_at(&q, self.quote_book_conversion_now())?,
            Err(error)
                if allow_fallback
                    && !self.quote_book_external
                    && self.external_bundle.is_some()
                    && codes.len() <= 50
                    && (error.reason_code() == "no_verified_batch"
                        || (error.provider() == Some(ProviderId::Tencent)
                            && matches!(
                                error.reason_code(),
                                "invalid_evidence" | "provider_transport" | "provider_unavailable"
                            ))) =>
            {
                log::warn!(
                    "[盘口] 本地整批查询失败，回退 ExternalV1 count={} reason={error}",
                    codes.len()
                );
                let q = self
                    .query_external_native_op(
                        ExternalOperation::OrderBooks,
                        crate::grpc_contract::params::instruments_for(codes),
                    )
                    .await?;
                let now = chrono::Utc::now();
                let batch = convert::order_books_at(&q, now + chrono::Duration::seconds(2))?;
                if batch
                    .records()
                    .iter()
                    .any(|r| now - r.source_at > chrono::Duration::seconds(5))
                {
                    return Err(GatewayError::invalid_evidence(
                        "MarketOrderBooks",
                        Some(batch.evidence().provider),
                        "回退盘口批次超过 5 秒",
                    ));
                }
                batch
            }
            Err(error) => return Err(error),
        };
        let returned = batch
            .records()
            .iter()
            .map(|record| record.code.clone())
            .collect::<Vec<_>>();
        require_exact_response_codes(
            "MarketOrderBooks",
            codes,
            &returned,
            batch.evidence().provider,
        )?;
        // 2026-11-14 operator 批准：腾讯五档盘口可用时也标 OrderBook capability，
        // 不再只由 T0 严格批次标记（T0 断供会让可用五档恒 missing）。
        if batch.evidence().provider == crate::market_domain::ProviderId::Tencent {
            crate::monitor::data_mode::mark_capability_success(
                crate::monitor::data_mode::Capability::OrderBook,
            )
            .map_err(|error| {
                GatewayError::unavailable(
                    "MarketOrderBooks",
                    Some(batch.evidence().provider),
                    false,
                    error,
                )
            })?;
        }
        Ok(batch)
    }

    pub fn order_books(
        &self,
        codes: &[String],
    ) -> Result<GatewayBatch<MarketOrderBook>, GatewayError> {
        block_on(self.order_books_async(codes))
    }

    pub(super) async fn minute_money_flow(
        &self,
        code: &str,
    ) -> Result<GatewayBatch<MarketMoneyFlow>, GatewayError> {
        let instrument = production_equity_instrument(code)?;
        let q = self
            .query_external_native_op(
                ExternalOperation::FundFlowSeries,
                serde_json::json!({"instrument": instrument}),
            )
            .await?;
        super::external_flow::admit_minute_flow(&instrument, &q, chrono::Utc::now())
    }

    pub async fn money_flows_async(
        &self,
        codes: &[String],
    ) -> Result<GatewayBatch<MarketMoneyFlow>, GatewayError> {
        let q = self
            .query_op(Operation::MoneyFlows, serde_json::json!({ "codes": codes }))
            .await?;
        convert::money_flows(&q)
    }

    pub fn money_flows(
        &self,
        codes: &[String],
    ) -> Result<GatewayBatch<MarketMoneyFlow>, GatewayError> {
        block_on(self.money_flows_async(codes))
    }

    pub async fn security_metadata_async(
        &self,
        codes: &[String],
    ) -> Result<GatewayBatch<MarketSecurityMetadata>, GatewayError> {
        // 文档 §8 契约: instruments 对象数组 (exchange 由 code 前缀推导)。
        let params = crate::grpc_contract::params::instruments_for(codes);
        let q = self.query_op(Operation::SecurityMetadata, params).await?;
        convert::security_metadata(&q)
    }

    pub fn security_metadata(
        &self,
        codes: &[String],
    ) -> Result<GatewayBatch<MarketSecurityMetadata>, GatewayError> {
        block_on(self.security_metadata_async(codes))
    }

    /// BR-238: the narrow identity projection is the only metadata consumer
    /// permitted to use the authenticated ExternalV1 partial contract.
    pub async fn security_identities_async(
        &self,
        codes: &[String],
    ) -> Result<GatewayBatch<MarketSecurityIdentity>, GatewayError> {
        let instruments = production_equity_instruments(codes)?;
        let result = self
            .query_external_op(
                Operation::SecurityMetadata,
                serde_json::json!({ "instruments": instruments }),
            )
            .await?;
        convert::security_identities(codes, &result, chrono::Utc::now())
    }

    pub async fn daily_bars_async(
        &self,
        code: &str,
        days: usize,
    ) -> Result<GatewayBatch<KlineData>, GatewayError> {
        let q = self
            .query_op(
                Operation::HistoricalBars,
                serde_json::json!({ "codes": [code], "days": days }),
            )
            .await?;
        convert::historical_bars(code, &q)
    }

    pub(crate) async fn benchmark_bars_async(
        &self,
        request: &crate::data_gateway::BenchmarkRequest,
    ) -> Result<crate::data_gateway::review::AuditedBenchmarkBatch, BenchmarkGrpcFailure> {
        benchmark_bars_with_query(request, |params| self.query_benchmark_op(params)).await
    }

    pub(crate) async fn benchmark_bars_async_for_local_readmission(
        &self,
        request: &crate::data_gateway::BenchmarkRequest,
    ) -> Result<crate::data_gateway::review::AuditedBenchmarkBatch, BenchmarkGrpcFailure> {
        benchmark_bars_with_query_for_local_readmission(request, |params| {
            self.query_benchmark_op(params)
        })
        .await
    }

    /// 同步包装。
    pub fn daily_bars(
        &self,
        code: &str,
        days: usize,
    ) -> Result<GatewayBatch<KlineData>, GatewayError> {
        block_on(self.daily_bars_async(code, days))
    }

    // ---------- M3 批次 1: 全球市场/日历/公告/新闻/交割 ----------

    pub async fn global_indices_async(
        &self,
    ) -> Result<GatewayBatch<GlobalIndexFact>, GatewayError> {
        let q = self
            .query_op(Operation::GlobalIndices, serde_json::json!({}))
            .await?;
        convert::global_indices(&q)
    }

    pub async fn foreign_exchange_async(
        &self,
    ) -> Result<GatewayBatch<ForeignExchangeFact>, GatewayError> {
        let q = self
            .query_op(Operation::ForeignExchange, serde_json::json!({}))
            .await?;
        convert::foreign_exchange(&q)
    }

    pub async fn announcements_async(
        &self,
    ) -> Result<GatewayBatch<EventAnnouncement>, GatewayError> {
        let q = self
            .query_op(Operation::Announcements, serde_json::json!({}))
            .await?;
        convert::announcements(&q)
    }

    /// 按票公告（ExternalV1）：instrument + 日期范围。要求 external bundle，
    /// 本地全市场 feed 不支持按票，不能把它当按票结果返回。
    pub async fn announcements_for_instrument_async(
        &self,
        instrument: Value,
        start: &str,
        end: &str,
        limit: u32,
    ) -> Result<GatewayBatch<EventAnnouncement>, GatewayError> {
        if self.external_bundle.is_none() {
            return Err(GatewayError::classified(
                "Announcements",
                Some(ProviderId::Cninfo),
                "unavailable",
                "external_bundle_unconfigured",
                false,
                "按票公告需要 ExternalV1 client bundle",
            ));
        }
        let params = serde_json::json!({
            "instrument": instrument,
            "start": start,
            "end": end,
            "limit": limit,
        });
        let q = self
            .query_external_op(Operation::Announcements, params)
            .await?;
        convert::announcements(&q)
    }

    /// R-08 whole-market discovery. The single-security `Announcements` RPC
    /// cannot represent a trading date without an instrument.
    pub async fn market_announcements_async(
        &self,
        trading_date: NaiveDate,
        limit: u32,
    ) -> Result<GatewayBatch<EventAnnouncement>, GatewayError> {
        let (operation, params) = market_announcements_request(trading_date, limit);
        let external = self.external_bundle.is_some();
        let q = if external {
            self.query_external_op(operation, params).await?
        } else {
            self.query_op(operation, params).await?
        };
        let provenance_matches_route = match (&q.provenance, external) {
            (AcquisitionProvenance::ExternalMtlsAuthority(authority), true) => authority
                .strip_prefix("grpc-mtls:")
                .is_some_and(|server_name| {
                    !server_name.is_empty()
                        && server_name.trim() == server_name
                        && !server_name.chars().any(char::is_whitespace)
                        && url::Host::parse(server_name).is_ok()
                }),
            (AcquisitionProvenance::LocalWireSource(source), false) => source == "cninfo-market",
            _ => false,
        };
        if !provenance_matches_route {
            return Err(GatewayError::invalid_evidence(
                "MarketAnnouncements",
                None,
                "acquisition provenance does not match selected route",
            ));
        }
        let batch = convert::market_announcements(&q)?;
        if batch.records().len() > limit as usize {
            return Err(GatewayError::invalid_evidence(
                "MarketAnnouncements",
                Some(batch.evidence().provider),
                format!(
                    "market announcement record count {} exceeds requested limit {limit}",
                    batch.records().len()
                ),
            ));
        }
        // 2026-10-26：外部侧按页预算返回（batch_id 里带 pages/total），单日可达 1000+ 条，
        // limit 必然被打满。此前一律 fail-closed → 公告类链路长期全灭。
        // 现按「有界前缀」接纳：保留完整批次证据，只显式告警覆盖率未验证，
        // 由消费方标注可能不全（与 convert 层 complete=false 的处理口径一致）。
        if external && batch.records().len() == limit as usize {
            log::warn!(
                "[BR-161] MarketAnnouncements 外部批次数达到请求上限 {limit}，覆盖率未验证；按有界前缀接纳 batch_id={}",
                q.batch_id
            );
        }
        Ok(batch)
    }

    pub async fn global_news_async(
        &self,
        provider: GlobalNewsProvider,
        limit: u32,
    ) -> Result<GatewayBatch<GlobalNewsRecord>, GatewayError> {
        let params = serde_json::json!({
            "provider": provider.wire_name(),
            "limit": limit,
        });
        let external = self.external_bundle.is_some();
        let q = if external {
            self.query_external_op(Operation::GlobalNews, params)
                .await?
        } else {
            self.query_op(Operation::GlobalNews, params).await?
        };
        Self::current_global_news_query_result(provider, limit, external, &q)
    }

    /// Ordinary routed acquisition: preserve admission and error fields, but
    /// attribute a rejected success envelope to its actual selected provider.
    pub(crate) fn current_global_news_query_result(
        provider: GlobalNewsProvider,
        limit: u32,
        external: bool,
        q: &QueryResult,
    ) -> Result<GatewayBatch<GlobalNewsRecord>, GatewayError> {
        Self::legacy_durable_global_news_query_result(provider, limit, external, q).map_err(
            |error| {
                GatewayError::classified(
                    error.capability(),
                    convert::parse_provider(&q.selected_provider).ok(),
                    error.audit_outcome(),
                    error.reason_code(),
                    error.retryable(),
                    error.message(),
                )
            },
        )
    }

    /// Frozen durable native projection. Its requested-provider rejection is
    /// part of historical bytes; ordinary Gateway / settle must use current.
    pub(crate) fn legacy_durable_global_news_query_result(
        provider: GlobalNewsProvider,
        limit: u32,
        external: bool,
        q: &QueryResult,
    ) -> Result<GatewayBatch<GlobalNewsRecord>, GatewayError> {
        let batch = if external {
            convert::external_global_news(provider, q)?
        } else {
            convert::global_news(q)?
        };
        if batch.evidence().provider != provider.provider_id()
            || batch.evidence().source != provider.source()
        {
            return Err(GatewayError::invalid_evidence(
                "GlobalNews",
                Some(provider.provider_id()),
                format!(
                    "global-news response evidence does not match request provider={} source={}",
                    provider.wire_name(),
                    provider.source()
                ),
            ));
        }
        if batch.records().len() > limit as usize {
            return Err(GatewayError::invalid_evidence(
                "GlobalNews",
                Some(provider.provider_id()),
                format!(
                    "global-news response record count {} exceeds requested limit {limit}",
                    batch.records().len()
                ),
            ));
        }
        Ok(batch)
    }

    pub async fn economic_calendar_async(
        &self,
    ) -> Result<GatewayBatch<EconomicReleaseFact>, GatewayError> {
        Err(GatewayError::retired_operation(
            crate::data_gateway::economic_calendar::CAPABILITY,
            Some(ProviderId::Jin10),
        ))
    }

    pub async fn futures_delivery_async(
        &self,
    ) -> Result<GatewayBatch<FuturesDeliveryFact>, GatewayError> {
        Err(GatewayError::classified(
            "FuturesDelivery",
            None,
            "unavailable",
            crate::data_gateway::futures_delivery::FUTURES_DELIVERY_CONTRACT_UNAVAILABLE_V1,
            false,
            "raw FuturesDelivery bypass is disabled; use the explicit planned-calendar Gateway, while confirmed delivery remains unavailable",
        ))
    }

    pub(super) async fn futures_delivery_planned_2026_async(
        &self,
        request: crate::data_gateway::futures_delivery::FuturesDeliveryRequest,
    ) -> Result<GatewayBatch<FuturesDeliveryPlannedFact>, GatewayError> {
        let response = self
            .query_external_native_op(ExternalOperation::FuturesDelivery, request.params())
            .await?;
        crate::data_gateway::futures_delivery::convert_response(request, &response)
    }

    // ---------- M3 批次 2: 龙虎榜/大宗/一致预期/板块/研报/北向/财务/技术/资金流/排行/指数/个股新闻/形态/涨停复盘/T0 ----------

    /// 龙虎榜: 参数与本地 DragonTigerGateway::market_review 对齐 (date +
    /// disclosure_limit + stock_limit)。
    pub async fn dragon_tiger_async(
        &self,
        trading_date: NaiveDate,
        disclosure_limit: u32,
        stock_limit: usize,
    ) -> Result<GatewayBatch<DragonTigerStockReview>, GatewayError> {
        #[cfg(test)]
        if let Some(result) = take_test_query_response() {
            return result
                .map_err(|error| map_current_routed_query_error(Operation::DragonTiger, &error))
                .and_then(|query| convert::dragon_tiger(&query));
        }
        let mut session = self
            .dragon_tiger_query_session(trading_date, disclosure_limit, stock_limit)
            .await?;
        loop {
            let authorized = session
                .authorize_next()
                .map_err(|error| map_current_routed_query_error(Operation::DragonTiger, &error))?;
            let completion = authorized.execute().await;
            match completion.continuation {
                BoardContinuation::Retry { backoff_ms } => {
                    tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                }
                BoardContinuation::Terminal => {
                    // Ordinary acquisition has current routed attribution. Durable
                    // drivers call the frozen dragon_tiger_completion separately.
                    return completion
                        .processed
                        .map_err(|error| {
                            map_current_routed_query_error(Operation::DragonTiger, &error)
                        })
                        .and_then(|query| convert::dragon_tiger(&query));
                }
            }
        }
    }

    pub async fn market_dragon_tiger_async(
        &self,
    ) -> Result<GatewayBatch<DragonTigerStockReview>, GatewayError> {
        let q = self
            .query_op(Operation::MarketDragonTiger, serde_json::json!({}))
            .await?;
        convert::market_dragon_tiger(&q)
    }

    /// 大宗交易: 参数与本地 BlockTradesGateway::market_review 对齐 (codes + date)。
    pub async fn block_trades_async(
        &self,
        codes: &[String],
        trading_date: NaiveDate,
    ) -> Result<GatewayBatch<BlockTradeReview>, GatewayError> {
        let q = self
            .query_op(
                Operation::BlockTrades,
                serde_json::json!({
                    "codes": codes,
                    "date": trading_date.format("%Y-%m-%d").to_string(),
                }),
            )
            .await?;
        convert::block_trades(&q)
    }

    /// 一致预期: 逐代码 (与本地 ConsensusDataGateway::fetch 对齐)。
    pub async fn consensus_async(
        &self,
        code: &str,
    ) -> Result<GatewayBatch<ConsensusData>, GatewayError> {
        let q = self
            .query_op(Operation::Consensus, serde_json::json!({ "codes": [code] }))
            .await?;
        convert::consensus(&q)
    }

    /// 配置 Windows 客户端包后，TDX 查询只允许 ExternalV1。
    /// 未配置客户端包的独立 LocalBridgeV1 实例保留原协议。
    pub(crate) fn external_boards(&self) -> bool {
        self.external_bundle.is_some()
    }

    /// 板块目录: kind + limit (与本地 BoardDataGateway::directory 对齐)。
    pub async fn board_directory_async(
        &self,
        kind: BoardKind,
        limit: u32,
    ) -> Result<GatewayBatch<BoardDirectoryFact>, GatewayError> {
        if self.external_boards() {
            let q = self
                .query_external_native_op(
                    ExternalOperation::BoardDirectory,
                    serde_json::json!({"category":format!("{kind:?}"),"limit":limit}),
                )
                .await?;
            return convert::tdx_directory(&q, kind, limit);
        }
        let q = self
            .query_op(
                Operation::BoardDirectory,
                serde_json::json!({ "kind": format!("{kind:?}"), "limit": limit }),
            )
            .await?;
        convert::board_directory(&q)
    }

    /// 板块成分归属: 逐代码 (与本地 BoardDataGateway::memberships 对齐)。
    pub async fn board_constituents_async(
        &self,
        code: &str,
    ) -> Result<GatewayBatch<BoardMembershipRecord>, GatewayError> {
        if self.external_boards() {
            return self.tdx_memberships_async(code).await;
        }
        let q = self
            .query_op(
                Operation::BoardConstituents,
                serde_json::json!({ "codes": [code] }),
            )
            .await?;
        let batch = convert::board_constituents(&q)?;
        if batch
            .records()
            .iter()
            .any(|row| row.instrument_code != code)
        {
            return Err(GatewayError::invalid_evidence(
                "BoardConstituents",
                Some(batch.evidence().provider),
                "板块归属返回了其他证券",
            ));
        }
        Ok(batch)
    }

    async fn tdx_memberships_async(
        &self,
        code: &str,
    ) -> Result<GatewayBatch<BoardMembershipRecord>, GatewayError> {
        let instrument = convert::instrument_for(code, "BoardMemberships")?;
        let q = self
            .query_external_native_op(
                ExternalOperation::BoardMemberships,
                serde_json::json!({"instruments":[instrument]}),
            )
            .await?;
        convert::tdx_memberships(&q, convert::TdxLookup::Stock(code))
    }

    /// BR-238 每次只查一只。同一份源快照可以产生多个独立响应，禁止拼接响应。
    pub async fn board_constituents_many_async(
        &self,
        codes: &[String],
    ) -> Result<GatewayBatch<BoardMembershipRecord>, GatewayError> {
        let [code] = codes else {
            return Err(GatewayError::invalid_request(
                "BoardConstituents",
                "请逐只调用 board_constituents_async",
            ));
        };
        self.board_constituents_async(code).await
    }

    /// 板块成分归属: 按板块代码查成分股（真方向）。
    ///
    /// Windows 侧 `TdxBoardProvider::board_constituents` 收的是
    /// `BoardConstituentRequest { board_code, limit }`，按板块名过滤后返回成分股。
    /// 之前 `board_constituents_async` 传的是 `codes`（instrument 口径），
    /// 于是拿到的是 code→board 的反向归属，方向用反了。
    pub async fn board_constituents_by_board_async(
        &self,
        board_code: &str,
        limit: u32,
    ) -> Result<GatewayBatch<BoardMembershipRecord>, GatewayError> {
        self.constituents_for_board(board_code, limit, None).await
    }

    pub(crate) async fn constituents_for_board(
        &self,
        board_code: &str,
        limit: u32,
        industry_name: Option<&str>,
    ) -> Result<GatewayBatch<BoardMembershipRecord>, GatewayError> {
        let mut params = serde_json::json!({ "board_code": board_code, "limit": limit });
        if self.external_boards() && board_code.starts_with("tdx:") {
            let q = self
                .query_external_native_op(ExternalOperation::BoardConstituents, params)
                .await?;
            return convert::tdx_memberships(&q, convert::TdxLookup::Board(board_code, limit));
        }
        let op = Operation::BoardConstituents;
        match self.query_op(op, params.clone()).await {
            Ok(q) => convert::board_constituents(&q),
            Err(error) => {
                let Some(code) = crate::grpc_client::external_v1::canonical_board_code(board_code)
                else {
                    return Err(error);
                };
                log::warn!("本地桥 BK 成分失败 {board_code}: {error}，回退 ExternalV1");
                params["preferred_provider"] = "Eastmoney".into();
                let q = self.query_external_op(op, params).await?;
                convert::external_board_constituents(&q, &code, limit, industry_name)
            }
        }
    }

    /// 同步包装：供已经位于 blocking 调用链的板块归属消费者复用同一桥。
    pub fn board_constituents(
        &self,
        code: &str,
    ) -> Result<GatewayBatch<BoardMembershipRecord>, GatewayError> {
        block_on(self.board_constituents_async(code))
    }

    /// 板块资金流: kind + limit (与本地 BoardDataGateway::day1_flows 对齐)。
    pub async fn board_flows_async(
        &self,
        kind: BoardKind,
        limit: u32,
    ) -> Result<GatewayBatch<BoardFlowFact>, GatewayError> {
        // 2026-10-18: 参数名必须同时带两套。
        //
        // - Mac LocalBridge 的 fetch_board_flows 读 `kind`（resolve_enum_str(params,"kind",...)）
        // - Windows 服务端 schema `magic.market.board_flows.request` 读
        //   `category` + `interval` + `limit`（见
        //   client-bundle/windows-grpc-production-e2319f5-20261018.1/public/
        //   WINDOWS_EXTERNALV1_RELEASE_IDENTITY_E2319F5_20261018_V1.md）
        //
        // 之前只传 kind，走 bundle 到 Windows 时参数解析失败 → 服务端内部错误，
        // 被误判成「东财网络被拦」。两套都传，两条通道都能用。
        let label = format!("{kind:?}");
        let q = self
            .query_op(
                Operation::BoardFlows,
                serde_json::json!({
                    "kind": label,
                    "category": label,
                    "interval": "Day1",
                    "limit": limit,
                }),
            )
            .await?;
        convert::board_flows(&q)
    }

    /// 同步包装 (spawn_blocking / 纯同步线程), 与本地 day1_flows_blocking 对齐。
    pub fn board_flows(
        &self,
        kind: BoardKind,
        limit: u32,
    ) -> Result<GatewayBatch<BoardFlowFact>, GatewayError> {
        block_on(self.board_flows_async(kind, limit))
    }

    /// 板块排行: fid 路由 (f3 → ConceptHits, f62 → MarketRankings) + top_n
    /// (与本地 BoardRankingGateway::fetch_top 对齐; 非法 fid fail-closed)。
    pub async fn board_ranking_async(
        &self,
        fid: &str,
        top_n: usize,
    ) -> Result<GatewayBatch<BoardRankingFact>, GatewayError> {
        let operation = match fid {
            "f3" => Operation::ConceptHits,
            "f62" => Operation::MarketRankings,
            _ => {
                return Err(GatewayError::invalid_request(
                    "GrpcBridge",
                    format!("板块排行 fid 非法: {fid:?} (允许 f3/f62)"),
                ))
            }
        };
        let q = self
            .query_op(operation, serde_json::json!({ "top_n": top_n }))
            .await?;
        convert::board_ranking(&q)
    }

    /// 同步包装 (spawn_blocking / 纯同步线程)。
    pub fn board_ranking(
        &self,
        fid: &str,
        top_n: usize,
    ) -> Result<GatewayBatch<BoardRankingFact>, GatewayError> {
        block_on(self.board_ranking_async(fid, top_n))
    }

    /// 研报: 逐代码 + page_size (与本地 ResearchDataGateway::instrument_reports
    /// 对齐; 服务端 fetch_research_reports 收 codes+page_size)。
    pub async fn research_reports_async(
        &self,
        code: &str,
        page_size: u32,
    ) -> Result<GatewayBatch<ResearchReportFact>, GatewayError> {
        let q = self
            .query_op(
                Operation::ResearchReports,
                serde_json::json!({ "codes": [code], "page_size": page_size }),
            )
            .await?;
        convert::research_reports(&q)
    }

    /// 北向日数据: date + channel (与本地 CapitalDataGateway::northbound_daily
    /// 对齐; 服务端 fetch_northbound_daily 收 date+channel)。
    pub async fn northbound_daily_async(
        &self,
        trading_date: NaiveDate,
        channel: NorthboundChannel,
    ) -> Result<GatewayBatch<NorthboundDailyFact>, GatewayError> {
        let q = self
            .query_op(
                Operation::NorthboundDaily,
                serde_json::json!({
                    "date": trading_date.format("%Y-%m-%d").to_string(),
                    "channel": format!("{channel:?}"),
                }),
            )
            .await?;
        convert::northbound_daily(&q)
    }

    /// 财务报告: codes + kind (与本地 CompanyDataGateway::financial_statements
    /// 对齐; 服务端 fetch_financial_statements 的 kind 是 snake_case 字面量)。
    pub async fn financial_statements_async(
        &self,
        codes: &[String],
        kind: StatementKind,
    ) -> Result<GatewayBatch<FinancialStatement>, GatewayError> {
        let kind = match kind {
            StatementKind::Balance => "balance",
            StatementKind::Income => "income",
            StatementKind::CashFlow => "cash_flow",
        };
        let q = self
            .query_op(
                Operation::FinancialStatements,
                serde_json::json!({ "codes": codes, "kind": kind }),
            )
            .await?;
        convert::financial_statements(&q)
    }

    /// 6.6 预取专用：不写 BR-159 审计、不要求 DatabaseManager 已初始化。
    /// 只用于盘后缓存构建；缓存文件自带 batch_id，决策包引用它。
    pub async fn financial_statements_external_prefetch(
        instruments: Vec<Value>,
        kind: StatementKind,
    ) -> Result<GatewayBatch<FinancialStatement>, GatewayError> {
        let source = bridge_for("FinancialStatements")?;
        source
            .financial_statements_external_async(instruments, kind)
            .await
    }

    /// 6.6：ExternalV1 财报（Balance/Income/CashFlow），单请求最多 10 只。
    /// 本地桥的 CompanyFinancialStatements 在 Mac 侧不可用时，这是唯一可用路径。
    pub async fn financial_statements_external_async(
        &self,
        instruments: Vec<Value>,
        kind: StatementKind,
    ) -> Result<GatewayBatch<FinancialStatement>, GatewayError> {
        if self.external_bundle.is_none() {
            return Err(GatewayError::classified(
                "FinancialStatements",
                Some(ProviderId::Sina),
                "unavailable",
                "external_bundle_unconfigured",
                false,
                "财报需要 ExternalV1 client bundle",
            ));
        }
        let kind_text = match kind {
            StatementKind::Balance => "Balance",
            StatementKind::Income => "Income",
            StatementKind::CashFlow => "CashFlow",
        };
        let params = serde_json::json!({
            "instruments": instruments,
            "kind": kind_text,
        });
        let q = self
            .query_external_op(Operation::FinancialStatements, params)
            .await?;
        convert::external_financial_statements(&q)
    }

    /// 估值统计: codes (与本地 CompanyDataGateway::market_statistics 对齐)。
    pub async fn market_statistics_async(
        &self,
        codes: &[String],
    ) -> Result<GatewayBatch<MarketStatistics>, GatewayError> {
        let q = self
            .query_op(
                Operation::MarketStatistics,
                serde_json::json!({ "codes": codes }),
            )
            .await?;
        convert::market_statistics(&q)
    }

    /// 15 分钟线: codes + count (与本地 HistoricalBarsGateway::fifteen_min_bars
    /// 对齐)。
    pub async fn technical_bars_async(
        &self,
        codes: &[String],
        count: u32,
    ) -> Result<GatewayBatch<SecurityBar>, GatewayError> {
        let q = self
            .query_op(
                Operation::TechnicalBars,
                serde_json::json!({ "codes": codes, "count": count }),
            )
            .await?;
        convert::technical_bars(&q)
    }

    /// 同步包装 (spawn_blocking / 纯同步线程)。
    pub fn technical_bars(
        &self,
        codes: &[String],
        count: u32,
    ) -> Result<GatewayBatch<SecurityBar>, GatewayError> {
        block_on(self.technical_bars_async(codes, count))
    }

    /// 资金流序列: 逐代码 + interval + limit (与本地
    /// CapitalDataGateway::instrument_fund_flow 对齐; 服务端
    /// fetch_fund_flow_series 收 codes+interval+limit)。
    pub async fn fund_flow_series_async(
        &self,
        code: &str,
        interval: FlowInterval,
        limit: u32,
    ) -> Result<GatewayBatch<InstrumentFundFlowFact>, GatewayError> {
        let q = self
            .query_op(
                Operation::FundFlowSeries,
                serde_json::json!({
                    "codes": [code],
                    "interval": format!("{interval:?}").to_ascii_lowercase(),
                    "limit": limit,
                }),
            )
            .await?;
        convert::fund_flow_series(&q)
    }

    /// 头部排行双路 (volume_ratio + main_net_inflow): 与本地
    /// CapitalDataGateway::provider_top_n_pair 对齐 — 客户端 convert 按 metric
    /// 分组重建两个 GatewayBatch (request evidence 由本地方法构造, 桥只换
    /// transport 数据)。
    pub async fn provider_top_n_pair_async(
        &self,
        trading_date: NaiveDate,
    ) -> Result<
        (
            GatewayBatch<ProviderTopNFact>,
            GatewayBatch<ProviderTopNFact>,
        ),
        GatewayError,
    > {
        let q = self
            .query_op(
                Operation::ProviderTopNRankings,
                serde_json::json!({ "date": trading_date.format("%Y-%m-%d").to_string() }),
            )
            .await?;
        convert::provider_top_n_pair(&q)
    }

    /// 指数实时行情: codes (与本地 IndexDataGateway::realtime_quotes 对齐)。
    pub async fn index_quotes_async(
        &self,
        codes: &[String],
    ) -> Result<GatewayBatch<RealtimeIndexQuote>, GatewayError> {
        let q = self
            .query_op(
                Operation::IndexQuotes,
                serde_json::json!({ "codes": codes }),
            )
            .await?;
        convert::index_quotes(&q)
    }

    /// 同步包装 (spawn_blocking / 纯同步线程)。
    pub fn index_quotes(
        &self,
        codes: &[String],
    ) -> Result<GatewayBatch<RealtimeIndexQuote>, GatewayError> {
        block_on(self.index_quotes_async(codes))
    }

    /// 个股新闻: codes + from_days (与本地 SinaInstrumentNewsGateway
    /// instrument_news_in_range 对齐; 范围终点=服务端当前时刻, 同机等价)。
    pub async fn instrument_news_async(
        &self,
        codes: &[String],
        from_days: u32,
    ) -> Result<GatewayBatch<SinaInstrumentNewsRecord>, GatewayError> {
        let [code] = codes else {
            return Err(GatewayError::invalid_request(
                "GrpcExternalV1",
                "ExternalV1 InstrumentNews requires exactly one canonical instrument",
            ));
        };
        if !(1..=30).contains(&from_days) {
            return Err(GatewayError::invalid_request(
                "GrpcExternalV1",
                "ExternalV1 InstrumentNews from_days must be within 1..=30",
            ));
        }
        let instrument = production_equity_instrument(code)?;
        let captured_at = chrono::Local::now().fixed_offset();
        let captured_through = captured_at.with_timezone(&chrono::Utc);
        let end = captured_at.date_naive();
        let start = end
            .checked_sub_signed(chrono::Duration::days(i64::from(from_days)))
            .ok_or_else(|| {
                GatewayError::invalid_request(
                    "GrpcExternalV1",
                    "ExternalV1 InstrumentNews date range overflow",
                )
            })?;
        let q = self
            .query_external_op(
                Operation::InstrumentNews,
                instrument_news_request_params(&instrument, start, end, 100, captured_at),
            )
            .await?;
        convert::external_instrument_news_in_range_at(
            code,
            &instrument,
            &q,
            convert::ExternalInstrumentNewsRequestContext::new(
                start,
                end,
                100,
                captured_through,
                chrono::Utc::now(),
            ),
        )
    }

    /// BR-238 startup canary exercises the same start/end contract as the real
    /// post-close consumer. It never persists the returned item and limit=1
    /// bounds startup traffic.
    async fn instrument_news_canary_async(
        &self,
        code: &str,
    ) -> Result<GatewayBatch<SinaInstrumentNewsRecord>, GatewayError> {
        let instrument = production_equity_instrument(code)?;
        let captured_at = chrono::Local::now().fixed_offset();
        let captured_through = captured_at.with_timezone(&chrono::Utc);
        let end = captured_at.date_naive();
        let start = crate::calendar::prev_trading_day(end);
        let q = self
            .query_external_op(
                Operation::InstrumentNews,
                instrument_news_request_params(&instrument, start, end, 1, captured_at),
            )
            .await?;
        convert::external_instrument_news_in_range_at(
            code,
            &instrument,
            &q,
            convert::ExternalInstrumentNewsRequestContext::new(
                start,
                end,
                1,
                captured_through,
                chrono::Utc::now(),
            ),
        )
    }

    /// 日内形态: 逐代码 (与本地 IntradayShapeGateway::current_shape 对齐;
    /// 服务端 fetch_intraday_shape 收 codes)。
    pub async fn intraday_shape_async(
        &self,
        code: &str,
    ) -> Result<GatewayBatch<IntradayShapeFact>, GatewayError> {
        let q = self
            .query_op(
                Operation::IntradayShape,
                serde_json::json!({ "codes": [code] }),
            )
            .await?;
        convert::intraday_shape(&q)
    }

    /// 涨停复盘: date (与本地 ReviewGateway::r03_upper_limit_pool 对齐)。
    pub async fn upper_limit_pool_review_async(
        &self,
        trading_date: NaiveDate,
    ) -> Result<GatewayBatch<UpperLimitRecord>, GatewayError> {
        let q = self
            .query_op(
                Operation::UpperLimitPoolReview,
                serde_json::json!({ "date": trading_date.format("%Y-%m-%d").to_string() }),
            )
            .await?;
        convert::upper_limit_pool_review(&q)
    }

    /// P-01 exact-date complete upper-limit pool. The LocalBridge request is
    /// deliberately fixed to the provider's whole-pool bound; callers own
    /// only the trading date.
    pub async fn limit_pools_async(
        &self,
        trading_date: NaiveDate,
    ) -> Result<GatewayBatch<LimitPoolEntry>, GatewayError> {
        let q = self
            .query_op(Operation::LimitPools, limit_pools_request(trading_date))
            .await?;
        convert::limit_pools(&q, trading_date)
    }

    /// Runtime-safe blocking seam retained by the synchronous P-01 consumer.
    pub fn limit_pools(
        &self,
        trading_date: NaiveDate,
    ) -> Result<GatewayBatch<LimitPoolEntry>, GatewayError> {
        block_on(self.limit_pools_async(trading_date))
    }

    /// T0 证据批: 返回 T0Batch (records + rejections 全量)，拒绝项不能丢。
    pub async fn t0_evidence_batch_async(&self, codes: &[String]) -> Result<T0Batch, GatewayError> {
        let q = self
            .query_op(Operation::T0Evidence, serde_json::json!({ "codes": codes }))
            .await?;
        let batch = convert::t0_evidence_batch_at(&q, chrono::Utc::now())?;
        let requested = codes.iter().map(String::as_str).collect::<HashSet<_>>();
        let outcomes = batch
            .records
            .iter()
            .map(|record| record.code.as_str())
            .chain(
                batch
                    .rejections
                    .iter()
                    .map(|rejection| rejection.code.as_str()),
            )
            .collect::<Vec<_>>();
        let outcome_set = outcomes.iter().copied().collect::<HashSet<_>>();
        if requested.is_empty()
            || requested.len() != codes.len()
            || outcome_set.len() != outcomes.len()
            || outcome_set != requested
        {
            return Err(GatewayError::invalid_evidence(
                "T0Evidence",
                Some(batch.provider),
                "T0Evidence outcomes do not exactly match the requested instrument set",
            ));
        }
        // BR-253: only strict v2 conversion plus exact outcomes for a nonempty,
        // all-record, zero-rejection batch may refresh OrderBook.
        if complete_t0_batch_proves_order_book(
            codes.len(),
            batch.records.len(),
            batch.rejections.len(),
        ) {
            crate::monitor::data_mode::mark_capability_success(
                crate::monitor::data_mode::Capability::OrderBook,
            )
            .map_err(|error| {
                GatewayError::unavailable("T0Evidence", Some(batch.provider), false, error)
            })?;
        }
        Ok(batch)
    }

    /// 同步包装 (spawn_blocking / 纯同步线程)。
    pub fn t0_evidence_batch(&self, codes: &[String]) -> Result<T0Batch, GatewayError> {
        block_on(self.t0_evidence_batch_async(codes))
    }

    /// 联网检索: exact provider + query + limit (BR-242)。
    pub async fn semantic_search_async(
        &self,
        provider: GeneralWebResearchProvider,
        query: &str,
        limit: usize,
    ) -> Result<GeneralWebResearchBatch, GatewayError> {
        let q = self
            .query_op(
                Operation::SemanticSearch,
                serde_json::json!({
                    "provider": provider.wire_name(),
                    "query": query,
                    "limit": limit,
                }),
            )
            .await?;
        convert::semantic_search(&q, query, provider, limit)
    }

    /// 公司行动: code + window (与本地 SecurityLifecycleGateway::acquire 的
    /// corporate_actions 部分对齐; 服务端 fetch_corporate_actions 收
    /// code+window_start+window_end, 已服务端侧完成 Implemented 投影)。
    pub async fn corporate_actions_async(
        &self,
        code: &str,
        window_start: NaiveDate,
        window_end: NaiveDate,
    ) -> Result<GatewayBatch<ImplementedCorporateAction>, GatewayError> {
        let q = self
            .query_op(
                Operation::CorporateActions,
                serde_json::json!({
                    "code": code,
                    "window_start": window_start.format("%Y-%m-%d").to_string(),
                    "window_end": window_end.format("%Y-%m-%d").to_string(),
                }),
            )
            .await?;
        convert::corporate_actions(&q)
    }

    /// outcome 复盘日线 (P4 M3): 服务端执行 adaptive 抓取 (claim 台账留客户端),
    /// 视图重建 RawOutcomeFetch / OutcomeTransportFailure (error+attempts 保真)。
    /// instrument 对象必须完整 round-trip。
    pub async fn outcome_daily_bars_async(
        &self,
        instrument: InstrumentId,
        market: String,
        code: String,
        expected_bar_count: u16,
        maximum_latest_n: u16,
        window_start: NaiveDate,
    ) -> Result<RawOutcomeFetch, OutcomeTransportFailure> {
        let q = self
            .query_op(
                Operation::OutcomeDailyBars,
                serde_json::json!({
                    "instrument": instrument,
                    "market": market,
                    "code": code,
                    "expected_bar_count": expected_bar_count,
                    "maximum_latest_n": maximum_latest_n,
                    "window_start": window_start.format("%Y-%m-%d").to_string(),
                }),
            )
            .await
            .map_err(|e| OutcomeTransportFailure::new(e, Vec::new()))?;
        convert::outcome_daily_bars(&q)
    }

    /// 同步包装 (spawn_blocking / 纯同步线程)。
    pub fn outcome_daily_bars_adaptive(
        &self,
        instrument: InstrumentId,
        market: String,
        code: String,
        expected_bar_count: u16,
        maximum_latest_n: u16,
        window_start: NaiveDate,
    ) -> Result<RawOutcomeFetch, OutcomeTransportFailure> {
        block_on(self.outcome_daily_bars_async(
            instrument,
            market,
            code,
            expected_bar_count,
            maximum_latest_n,
            window_start,
        ))
    }

    /// M4c: A-10 完整 batch (op 61, market.chain_batch)。服务端执行
    /// build_for_date 计算+stage+publish (单写方), 本方法只重建 VisibleChainBatch。
    pub async fn chain_batch_async(
        &self,
        date: &str,
    ) -> Result<crate::database::chain_intelligence::VisibleChainBatch, GatewayError> {
        let q = self
            .query_op(Operation::ChainBatch, serde_json::json!({ "date": date }))
            .await
            .map_err(|e| {
                GatewayError::classified(
                    "A-10",
                    Some(ProviderId::Custom),
                    "unavailable",
                    "chain_batch_fetch",
                    true,
                    format!("A-10 chain_batch op 61 查询失败: {e}"),
                )
            })?;
        let record = q.records.first().ok_or_else(|| {
            GatewayError::classified(
                "A-10",
                Some(ProviderId::Custom),
                "unavailable",
                "empty_chain_batch",
                true,
                "A-10 chain_batch 响应无记录".to_string(),
            )
        })?;
        let batch: crate::database::chain_intelligence::VisibleChainBatch =
            serde_json::from_slice(&record.data).map_err(|e| {
                GatewayError::classified(
                    "A-10",
                    Some(ProviderId::Custom),
                    "unavailable",
                    "chain_batch_parse",
                    true,
                    format!("VisibleChainBatch 反序列化失败: {e}"),
                )
            })?;
        if batch.trading_date.format("%Y-%m-%d").to_string() != date {
            return Err(GatewayError::classified(
                "A-10",
                Some(ProviderId::Custom),
                "unavailable",
                "chain_batch_date_mismatch",
                true,
                format!(
                    "A-10 visible batch as_of={} differs from requested {}",
                    batch.trading_date, date
                ),
            ));
        }
        Ok(batch)
    }
}

/// A-10 complete-batch remote entry point.
pub async fn fetch_chain_batch_grpc(
    date: &str,
) -> Result<crate::database::chain_intelligence::VisibleChainBatch, GatewayError> {
    bridge_for("ChainBatch")?.chain_batch_async(date).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grpc_client::client::external_query_wire_fixture::ExternalQueryWireFixture;
    use crate::grpc_client::errors::{ErrorDetail, GrpcError};
    use crate::grpc_client::pb::magic::market::v1 as pb;
    use crate::grpc_client::pb::magic::market::v1::AdmissionState;
    use crate::market_domain::ProviderId;
    use chrono::TimeZone;
    use futures::FutureExt as _;
    use prost::Message; // pb::ErrorDetail::encode_to_vec
                        // env 是进程级: 这些测试并行时会互相看到对方的 env (race)。
                        // 共享锁串行化 env 敏感的测试 (M3 全量并行跑时暴露)。

    #[tokio::test(flavor = "current_thread")]
    async fn retired_economic_calendar_does_not_initialize_transport() {
        assert!(!HOOKED_OPS.contains(&"EconomicCalendar"));
        let source = GrpcSource {
            addr: "http://127.0.0.1:1".to_owned(),
            client: AsyncMutex::new(None),
            external_bundle: None,
            quote_book_external: false,
            external_client: AsyncMutex::new(None),
            local_initialization: Arc::new(tokio::sync::Semaphore::new(1)),
            external_initialization: Arc::new(tokio::sync::Semaphore::new(1)),
            external_verify_ttl: std::time::Duration::ZERO,
        };
        let error = source.economic_calendar_async().await.unwrap_err();
        assert_eq!(error.reason_code(), "operation_retired");
        assert!(!error.retryable());
        assert!(source.client.lock().await.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn external_cached_transport_restart_recovers_on_next_acquisition() {
        let mut fixture = ExternalQueryWireFixture::bind_generated_routes()
            .await
            .unwrap();
        let body = std::panic::AssertUnwindSafe(tokio::time::timeout(
            std::time::Duration::from_secs(30),
            async {
                let source = GrpcSource::from_external_macro_bundle_for_test(
                    fixture.bundle_path().to_path_buf(),
                );
                fixture.release_capabilities();
                fixture.release();
                source
                    .query_external_op(
                        Operation::GlobalNews,
                        serde_json::json!({"provider":"Eastmoney","limit":20}),
                    )
                    .await
                    .unwrap();
                let original = source
                    .external_client
                    .lock()
                    .await
                    .as_ref()
                    .unwrap()
                    .client
                    .external_connection_identity()
                    .unwrap();
                fixture.restart_transport().await.unwrap();
                let before = fixture.snapshot();
                // The failed acquisition neither sends data nor secretly redials.
                source
                    .query_external_op(
                        Operation::GlobalNews,
                        serde_json::json!({"provider":"Eastmoney","limit":20}),
                    )
                    .await
                    .unwrap_err();
                assert!(source.external_client.lock().await.is_none());
                assert_eq!(fixture.snapshot().calls, before.calls);
                assert_eq!(fixture.snapshot().tcp_accepts, before.tcp_accepts);
                fixture.release_capabilities();
                fixture.release();
                source
                    .query_external_op(
                        Operation::GlobalNews,
                        serde_json::json!({"provider":"Eastmoney","limit":20}),
                    )
                    .await
                    .unwrap();
                let recovered = source
                    .external_client
                    .lock()
                    .await
                    .as_ref()
                    .unwrap()
                    .client
                    .external_connection_identity()
                    .unwrap();
                assert_ne!(original.epoch, recovered.epoch);
                let observed = fixture.snapshot();
                assert_eq!(observed.tcp_accepts, 2);
                assert_eq!(observed.health_calls, 2);
                assert_eq!(observed.capabilities_calls, 2);
                assert_eq!(observed.calls, 2);
                assert!(observed.authorized.iter().all(|authorized| *authorized));
            },
        ))
        .catch_unwind()
        .await;
        fixture.finish().await.unwrap();
        match body {
            Ok(result) => result.expect("TEST_CODE restart recovery deadline"),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn external_cached_identity_failure_never_authorizes_a_query() {
        let fixture = ExternalQueryWireFixture::bind_generated_routes()
            .await
            .unwrap();
        let body = std::panic::AssertUnwindSafe(tokio::time::timeout(
            std::time::Duration::from_secs(30),
            async {
                let source = GrpcSource::from_external_macro_bundle_for_test(
                    fixture.bundle_path().to_path_buf(),
                );
                let method = known_external_method(ExternalOperation::GlobalNews);
                fixture.release_capabilities();
                source.ensure_external_connected(method).await.unwrap();
                fixture.set_invalid_health_identity(true);
                for _ in 0..2 {
                    let error = source
                        .query_external_op(
                            Operation::GlobalNews,
                            serde_json::json!({"provider":"Eastmoney","limit":20}),
                        )
                        .await
                        .unwrap_err();
                    assert_eq!(error.reason_code(), "external_connection_unqualified");
                    assert!(!error.retryable());
                    assert!(source.external_client.lock().await.is_none());
                    assert_eq!(fixture.snapshot().calls, 0);
                    assert_eq!(fixture.snapshot().capabilities_calls, 1);
                }
                fixture.set_invalid_health_identity(false);
                fixture.release_capabilities();
                fixture.release();
                source
                    .query_external_op(
                        Operation::GlobalNews,
                        serde_json::json!({"provider":"Eastmoney","limit":20}),
                    )
                    .await
                    .unwrap();
                assert_eq!(fixture.snapshot().health_calls, 4);
                assert_eq!(fixture.snapshot().calls, 1);
                assert_eq!(fixture.snapshot().tcp_accepts, 3);
            },
        ))
        .catch_unwind()
        .await;
        fixture.finish().await.unwrap();
        match body {
            Ok(result) => result.expect("TEST_CODE identity refusal deadline"),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// 2026-11-17 审查修复回归：TTL 内的第二次 acquisition 不得再发
    /// health/capability，也不得新建连接；且快路径发生在 permit 之前。
    #[tokio::test(flavor = "current_thread")]
    async fn external_verify_ttl_reuses_verification_without_extra_rpc() {
        let fixture = ExternalQueryWireFixture::bind_generated_routes()
            .await
            .unwrap();
        let mut source =
            GrpcSource::from_external_macro_bundle_for_test(fixture.bundle_path().to_path_buf());
        source.external_verify_ttl = std::time::Duration::from_secs(30);
        let method = known_external_method(ExternalOperation::GlobalNews);
        fixture.release_capabilities();
        source.ensure_external_connected(method).await.unwrap();
        let first = fixture.snapshot();
        assert_eq!(first.health_calls, 1);
        assert_eq!(first.capabilities_calls, 1);
        assert_eq!(first.tcp_accepts, 1);
        source.ensure_external_connected(method).await.unwrap();
        let second = fixture.snapshot();
        assert_eq!(second.health_calls, first.health_calls);
        assert_eq!(second.capabilities_calls, first.capabilities_calls);
        assert_eq!(second.tcp_accepts, first.tcp_accepts);
        fixture.release();
        fixture.finish().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn external_cached_cancelled_qualification_releases_cache_and_owner() {
        let fixture = ExternalQueryWireFixture::bind_generated_routes()
            .await
            .unwrap();
        let body = std::panic::AssertUnwindSafe(tokio::time::timeout(
            std::time::Duration::from_secs(30),
            async {
                let source = GrpcSource::from_external_macro_bundle_for_test(
                    fixture.bundle_path().to_path_buf(),
                );
                let method = known_external_method(ExternalOperation::GlobalNews);
                fixture.release_capabilities();
                source.ensure_external_connected(method).await.unwrap();
                let cancelled = tokio::time::timeout(
                    std::time::Duration::from_millis(500),
                    source.ensure_external_connected(method),
                )
                .await;
                assert!(cancelled.is_err());
                assert_eq!(fixture.snapshot().capabilities_calls, 2);
                assert!(source.external_client.lock().await.is_none());
                // Release both the abandoned server handler and the fresh one.
                fixture.release_capabilities();
                fixture.release_capabilities();
                fixture.release();
                source
                    .query_external_op(
                        Operation::GlobalNews,
                        serde_json::json!({"provider":"Eastmoney","limit":20}),
                    )
                    .await
                    .unwrap();
                assert_eq!(fixture.snapshot().tcp_accepts, 2);
                assert_eq!(fixture.snapshot().calls, 1);
            },
        ))
        .catch_unwind()
        .await;
        fixture.finish().await.unwrap();
        match body {
            Ok(result) => result.expect("TEST_CODE cancellation recovery deadline"),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn external_cached_missing_capability_does_not_reuse_previous_permission() {
        let fixture = ExternalQueryWireFixture::bind_generated_routes()
            .await
            .unwrap();
        let body = std::panic::AssertUnwindSafe(tokio::time::timeout(
            std::time::Duration::from_secs(30),
            async {
                let source = GrpcSource::from_external_macro_bundle_for_test(
                    fixture.bundle_path().to_path_buf(),
                );
                fixture.release_capabilities();
                source
                    .ensure_external_connected(known_external_method(ExternalOperation::GlobalNews))
                    .await
                    .unwrap();
                fixture.release_capabilities();
                let error = source
                    .ensure_external_connected(known_external_method(
                        ExternalOperation::SecurityMetadata,
                    ))
                    .await
                    .map(|_| ())
                    .unwrap_err();
                assert!(!error.retryable());
                assert!(source.external_client.lock().await.is_none());
                assert_eq!(fixture.snapshot().calls, 0);
                fixture.release_capabilities();
                fixture.release();
                source
                    .query_external_op(
                        Operation::GlobalNews,
                        serde_json::json!({"provider":"Eastmoney","limit":20}),
                    )
                    .await
                    .unwrap();
                assert_eq!(fixture.snapshot().tcp_accepts, 2);
                assert_eq!(fixture.snapshot().capabilities_calls, 3);
                assert_eq!(fixture.snapshot().calls, 1);
            },
        ))
        .catch_unwind()
        .await;
        fixture.finish().await.unwrap();
        match body {
            Ok(result) => result.expect("TEST_CODE missing capability deadline"),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn external_cached_capabilities_refresh_updates_status_catalog() {
        let mut fixture = Some(
            ExternalQueryWireFixture::bind_catalog_lifecycle_requested_provider()
                .await
                .unwrap(),
        );
        let body = std::panic::AssertUnwindSafe(tokio::time::timeout(
            std::time::Duration::from_secs(45),
            async {
                let fixture = fixture.as_ref().unwrap();
                let source = GrpcSource::from_external_macro_bundle_for_test(
                    fixture.bundle_path().to_path_buf(),
                );
                let method = known_external_method(ExternalOperation::GlobalNews);

                fixture.release_capabilities();
                source
                    .ensure_external_connected(method)
                    .await
                    .map(|_| ())
                    .expect_err("TEST_CODE first Capabilities request ID is wrong");
                fixture.release_capabilities();
                source.ensure_external_connected(method).await.unwrap();
                let mut initial = source
                    .external_client
                    .lock()
                    .await
                    .as_ref()
                    .unwrap()
                    .client
                    .clone();
                fixture.release();
                let eastmoney = initial
                    .query(
                        Operation::GlobalNews,
                        serde_json::json!({"provider":"Eastmoney","limit":20}),
                    )
                    .await
                    .expect_err("TEST_CODE catalog status");
                assert!(eastmoney.details().provider_attempts.accepted().is_some());

                fixture.release_capabilities();
                source
                    .ensure_external_connected(method)
                    .await
                    .map(|_| ())
                    .expect_err("TEST_CODE Capabilities refresh unavailable");
                fixture.release_capabilities();
                source
                    .ensure_external_connected(method)
                    .await
                    .map(|_| ())
                    .expect_err("TEST_CODE replacement Capabilities request ID is wrong");
                fixture.release_capabilities();
                source.ensure_external_connected(method).await.unwrap();

                let mut refreshed = source
                    .external_client
                    .lock()
                    .await
                    .as_ref()
                    .unwrap()
                    .client
                    .clone();
                fixture.release();
                let cailianpress = refreshed
                    .query(
                        Operation::GlobalNews,
                        serde_json::json!({"provider":"Cailianpress","limit":20}),
                    )
                    .await
                    .expect_err("TEST_CODE replacement catalog status");
                assert!(cailianpress
                    .details()
                    .provider_attempts
                    .accepted()
                    .is_some());
                fixture.release();
                let removed = refreshed
                    .query(
                        Operation::GlobalNews,
                        serde_json::json!({"provider":"Eastmoney","limit":20}),
                    )
                    .await
                    .expect_err("TEST_CODE removed catalog status");
                assert!(removed.details().provider_attempts.accepted().is_none());
                assert_eq!(fixture.snapshot().capabilities_calls, 5);
            },
        ))
        .catch_unwind()
        .await;

        fixture.take().unwrap().finish().await.unwrap();
        match body {
            Ok(result) => result.expect("TEST_CODE catalog refresh deadline"),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    #[test]
    fn br161_market_announcements_request_binds_business_date_and_limit_to_wire() {
        let date = NaiveDate::from_ymd_opt(2026, 9, 22).unwrap();
        let (operation, params) = market_announcements_request(date, 300);
        assert_eq!(operation, Operation::MarketAnnouncements);
        assert_eq!(
            params,
            serde_json::json!({"start":"2026-09-22","end":"2026-09-22","limit":300})
        );
    }

    #[test]
    fn br253_t0_order_book_requires_a_nonempty_all_record_batch() {
        assert!(complete_t0_batch_proves_order_book(7, 7, 0));
        assert!(!complete_t0_batch_proves_order_book(7, 6, 1));
        assert!(!complete_t0_batch_proves_order_book(7, 7, 1));
        assert!(!complete_t0_batch_proves_order_book(0, 0, 0));
    }

    #[test]
    fn br243_sync_context_returns_typed_retryable_timeout() {
        let started = std::time::Instant::now();
        let error = block_on_with_timeout(
            std::future::pending::<Result<(), GatewayError>>(),
            std::time::Duration::from_millis(25),
        )
        .expect_err("pending gRPC bridge future must hit the complete-future deadline");

        assert_eq!(error.capability(), "GrpcBridge");
        assert_eq!(error.audit_outcome(), "unavailable");
        assert_eq!(error.reason_code(), "grpc_bridge_sync_timeout");
        assert!(error.retryable());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "timeout must return promptly instead of waiting for the future"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn br243_tokio_runtime_context_returns_typed_retryable_timeout() {
        let error = block_on_with_timeout(
            std::future::pending::<Result<(), GatewayError>>(),
            std::time::Duration::from_millis(25),
        )
        .expect_err("runtime caller must use the joined helper-thread timeout path");

        assert_eq!(error.reason_code(), "grpc_bridge_sync_timeout");
        assert!(error.retryable());
    }

    #[test]
    fn br243_timeout_drops_future_before_sync_helper_returns() {
        struct DropProbeFuture {
            dropped: std::sync::Arc<std::sync::atomic::AtomicBool>,
        }

        impl std::future::Future for DropProbeFuture {
            type Output = Result<(), GatewayError>;

            fn poll(
                self: std::pin::Pin<&mut Self>,
                _context: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Self::Output> {
                std::task::Poll::Pending
            }
        }

        impl Drop for DropProbeFuture {
            fn drop(&mut self) {
                self.dropped
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let error = block_on_with_timeout(
            DropProbeFuture {
                dropped: std::sync::Arc::clone(&dropped),
            },
            std::time::Duration::from_millis(25),
        )
        .expect_err("drop probe must time out");

        assert_eq!(error.reason_code(), "grpc_bridge_sync_timeout");
        assert!(
            dropped.load(std::sync::atomic::Ordering::SeqCst),
            "owning runtime must drop the timed-out future before the joined helper returns"
        );
    }

    #[test]
    fn br243_normal_result_is_preserved_and_production_deadline_is_literal() {
        assert_eq!(
            GRPC_BRIDGE_SYNC_TIMEOUT,
            std::time::Duration::from_secs(35),
            "BR-243 pins one literal 35-second complete-future deadline \
             (20s caused BoardConstituents TDX block-file download edge timeouts)"
        );

        let expected = "TEST_CODE bridge payload".to_string();
        let actual = block_on_with_timeout(
            std::future::ready(Ok::<String, GatewayError>(expected.clone())),
            std::time::Duration::from_secs(1),
        )
        .expect("ready result must pass through unchanged");
        assert_eq!(actual, expected);
    }

    #[test]
    fn br243_completed_error_classification_is_preserved() {
        let original = GatewayError::classified(
            "TEST_CODE_Capability",
            Some(ProviderId::Tdx),
            "partial",
            "TEST_CODE_original_reason",
            false,
            "TEST_CODE original message",
        );
        let actual = block_on_with_timeout(
            std::future::ready(Err::<(), GatewayError>(original)),
            std::time::Duration::from_secs(1),
        )
        .expect_err("completed gateway error must remain an error");

        assert_eq!(actual.capability(), "TEST_CODE_Capability");
        assert_eq!(actual.provider(), Some(ProviderId::Tdx));
        assert_eq!(actual.audit_outcome(), "partial");
        assert_eq!(actual.reason_code(), "TEST_CODE_original_reason");
        assert!(!actual.retryable());
        assert_eq!(actual.message(), "TEST_CODE original message");
    }

    #[test]
    fn br243_outcome_transport_timeout_keeps_typed_failure_envelope() {
        let failure = block_on_with_timeout(
            std::future::pending::<Result<(), OutcomeTransportFailure>>(),
            std::time::Duration::from_millis(25),
        )
        .expect_err("outcome wrapper must expose the same typed sync timeout");

        assert_eq!(failure.error.reason_code(), "grpc_bridge_sync_timeout");
        assert!(failure.error.retryable());
        assert!(
            failure.attempts.is_empty(),
            "a timed-out future cannot fabricate provider attempts"
        );
    }

    /// D2 核心: Fetch 失败 (Internal + ErrorDetail) 按 detail 重建分类 —
    /// provider/reason_code/retryable 保真, 不折叠 (BR-170 pre-fix 形态回归)。
    #[test]
    fn map_query_error_restores_fetch_classification() {
        let err = GrpcError::Internal {
            details: Box::new(ErrorDetail {
                code: "internal".to_string(),
                request_id: Some("req-1".to_string()),
                provider: Some("Tdx".to_string()),
                reason_code: Some("no_verified_batch".to_string()),
                retryable: Some(true),
                diagnostic_message: None,
                ..Default::default()
            }),
        };
        let g = map_legacy_durable_query_error(Operation::BoardConstituents, &err);
        assert_eq!(g.capability(), "GrpcBridge");
        assert_eq!(g.provider(), Some(ProviderId::Tdx));
        assert_eq!(g.reason_code(), "no_verified_batch");
        assert_eq!(g.audit_outcome(), "unavailable");
        assert!(g.retryable());
        assert!(g.message().contains("BoardConstituents"));
    }

    #[test]
    fn current_money_flow_keeps_typed_unsupported_contract_without_retry() {
        let detail = ErrorDetail {
            code: "internal".to_owned(),
            provider: Some("Eastmoney".to_owned()),
            reason_code: Some("unsupported_contract".to_owned()),
            retryable: Some(false),
            ..Default::default()
        };
        let error = GrpcError::Internal {
            details: Box::new(detail.clone()),
        };
        let current = map_current_routed_query_error(Operation::MoneyFlows, &error);
        assert_eq!(current.provider(), Some(ProviderId::Eastmoney));
        assert_eq!(current.audit_outcome(), "unsupported");
        assert_eq!(current.reason_code(), "unsupported_contract");
        assert!(!current.retryable());

        let legacy = map_legacy_durable_query_error(Operation::MoneyFlows, &error);
        assert_eq!(legacy.audit_outcome(), "unavailable");
        assert_eq!(legacy.reason_code(), "internal");

        let missing_detail = GrpcError::Internal {
            details: Box::default(),
        };
        let unproven = map_current_routed_query_error(Operation::MoneyFlows, &missing_detail);
        assert_eq!(unproven.reason_code(), "no_verified_batch");
        assert_eq!(unproven.audit_outcome(), "unavailable");

        let contradictory = GrpcError::Internal {
            details: Box::new(ErrorDetail {
                retryable: Some(true),
                ..detail
            }),
        };
        let unproven = map_current_routed_query_error(Operation::MoneyFlows, &contradictory);
        assert_ne!(unproven.audit_outcome(), "unsupported");

        let permission_denied = GrpcError::PermissionDenied {
            details: Box::new(ErrorDetail {
                reason_code: Some("unsupported_contract".to_owned()),
                retryable: Some(false),
                ..Default::default()
            }),
        };
        let rejected = map_current_routed_query_error(Operation::MoneyFlows, &permission_denied);
        assert_eq!(rejected.audit_outcome(), "invalid_request");
        assert_ne!(rejected.reason_code(), "unsupported_contract");
    }

    #[test]
    fn map_query_error_preserves_retired_economic_calendar_reason() {
        let error = GrpcError::Unimplemented {
            details: Box::new(ErrorDetail {
                provider: Some("Jin10".to_owned()),
                reason_code: Some("operation_retired".to_owned()),
                retryable: Some(false),
                ..Default::default()
            }),
        };
        let gateway = map_legacy_durable_query_error(Operation::EconomicCalendar, &error);
        assert_eq!(gateway.reason_code(), "operation_retired");
        assert_eq!(gateway.provider(), Some(ProviderId::Jin10));
        assert!(!gateway.retryable());
    }

    /// D2: 服务端未知 provider 名 (新增 provider 未同步 parse_provider) →
    /// provider=None 但 reason_code/retryable 仍保真 (fail-closed, 不猜默认)。
    #[test]
    fn map_query_error_unknown_provider_keeps_rest() {
        let err = GrpcError::Internal {
            details: Box::new(ErrorDetail {
                code: "internal".to_string(),
                provider: Some("NewProvider".to_string()),
                reason_code: Some("database_failure".to_string()),
                retryable: Some(false),
                ..Default::default()
            }),
        };
        let g = map_legacy_durable_query_error(Operation::RealtimeQuotes, &err);
        assert_eq!(g.provider(), None);
        assert_eq!(g.reason_code(), "database_failure");
        assert!(!g.retryable());
    }

    /// D2: 请求/权限类错误码 → invalid_request 不重试 (重试不会变好)。
    #[test]
    fn map_query_error_request_class_codes_no_retry() {
        for code in [
            GrpcError::InvalidArgument {
                details: Box::default(),
            },
            GrpcError::Unimplemented {
                details: Box::default(),
            },
            GrpcError::PermissionDenied {
                details: Box::default(),
            },
            GrpcError::Unauthenticated {
                details: Box::default(),
            },
            GrpcError::ResourceExhausted {
                details: Box::default(),
            },
            GrpcError::FailedPrecondition {
                details: Box::default(),
            },
        ] {
            let g = map_legacy_durable_query_error(Operation::RealtimeQuotes, &code);
            assert_eq!(g.audit_outcome(), "invalid_request", "{code:?}");
            assert!(!g.retryable(), "{code:?}");
        }
    }

    #[test]
    fn d15_attribution_frozen_durable_invalid_request_bytes_still_restore() {
        let wire = pb::ErrorDetail {
            request_id: "TEST_CODE_legacy_request".into(),
            operation: Operation::Consensus as i32,
            provider: "Sina".into(),
            reason_code: "provider_transport".into(),
            retryable: true,
            ..Default::default()
        };
        let status = tonic::Status::with_details(
            tonic::Code::InvalidArgument,
            "TEST_CODE error",
            wire.encode_to_vec().into(),
        );
        let error = map_legacy_durable_query_error(Operation::Consensus, &GrpcError::from(status));
        assert_eq!(
            error.provider(),
            None,
            "frozen durable v1 projection must keep its original bytes"
        );
        let stored = crate::data_gateway::review::store_gateway_error(&error);
        let bytes = serde_json::to_vec(&stored).unwrap();
        assert_eq!(
            String::from_utf8(bytes.clone()).unwrap(),
            r#"{"capability":"GrpcBridge","provider":null,"audit_outcome":"invalid_request","reason_code":"invalid_request","retryable":false,"message":"gRPC Consensus 查询失败: 请求参数错误 (不重试)"}"#
        );
        let restored = crate::data_gateway::review::restore_gateway_error(&stored).unwrap();
        assert_eq!(
            serde_json::to_vec(&crate::data_gateway::review::store_gateway_error(&restored))
                .unwrap(),
            bytes
        );
        assert_eq!(
            restored.message(),
            "gRPC Consensus 查询失败: 请求参数错误 (不重试)"
        );
    }

    /// D2: Unavailable 无 ErrorDetail (服务端不可达, connect 失败) →
    /// 默认 reason_code=no_verified_batch + retryable=true (原有语义不变)。
    #[test]
    fn map_query_error_unavailable_without_detail_keeps_defaults() {
        let err = GrpcError::Unavailable {
            details: Box::default(),
        };
        let g = map_legacy_durable_query_error(Operation::HistoricalBars, &err);
        assert_eq!(g.reason_code(), "no_verified_batch");
        assert!(g.retryable());
    }

    #[test]
    fn benchmark_reason_codes_are_closed_without_internal_folding() {
        for reason in [
            "benchmark_instrument_unsupported",
            "benchmark_test_identity_rejected",
            "benchmark_range_reversed",
            "benchmark_identity_unverified",
            "benchmark_time_semantics_unavailable",
            "benchmark_trading_calendar_unavailable",
            "benchmark_page_empty_before_range",
            "benchmark_ohlc_inconsistent",
        ] {
            assert_eq!(reason_code_static(reason), reason, "reason={reason}");
        }
    }

    /// BR-159: 服务器分类 no_current_reports (业务态: 180 天窗口无报告) 必须过
    /// reason_code_static 保真还原, 不折叠成 internal (2026-08-30 诊断: 13 只
    /// 股票被折叠显示为 internal)。
    #[test]
    fn no_current_reports_survives_reason_code_static() {
        assert_eq!(
            reason_code_static("no_current_reports"),
            "no_current_reports"
        );
    }

    #[test]
    fn external_response_wire_failure_keeps_its_reason_at_gateway() {
        let error = GrpcError::FailedPrecondition {
            details: Box::new(crate::grpc_client::errors::ErrorDetail {
                code: "external_response_wire_invalid".to_owned(),
                reason_code: Some("external_response_wire_invalid".to_owned()),
                retryable: Some(false),
                ..Default::default()
            }),
        };
        let mapped = map_external_query_error_named("FuturesDelivery", &error);
        assert_eq!(mapped.reason_code(), "external_response_wire_invalid");
        assert!(!mapped.retryable());
    }

    #[test]
    fn benchmark_transport_ownership_is_explicit_not_reason_derived() {
        let same_error = GatewayError::classified(
            "GrpcBridge",
            None,
            "unavailable",
            "provider_transport",
            true,
            "TEST_CODE identical taxonomy",
        );
        let local = BenchmarkGrpcFailure::client_before_send(same_error.clone());
        assert_eq!(local.ownership(), BenchmarkGrpcOwnership::ClientBeforeSend);
        assert_eq!(local.reason_code(), "provider_transport");

        let server = benchmark_typed_failure_for_test(GatewayError::classified(
            "GrpcBridge",
            Some(ProviderId::Tdx),
            "unavailable",
            "provider_transport",
            true,
            "TEST_CODE identical taxonomy with typed provider marker",
        ));
        assert_eq!(server.ownership(), BenchmarkGrpcOwnership::ServerHandled);
        assert_eq!(server.reason_code(), "provider_transport");

        let unknown = classify_benchmark_status(
            "TEST_CODE_wrong_request",
            tonic::Status::with_details(
                tonic::Code::Internal,
                "TEST_CODE same reason without valid marker",
                pb::BenchmarkErrorDetail {
                    error: Some(pb::ErrorDetail {
                        request_id: "TEST_CODE_different_request".to_owned(),
                        operation: Operation::BenchmarkBars as i32,
                        provider: "Tdx".to_owned(),
                        reason_code: "provider_transport".to_owned(),
                        retryable: true,
                        ..Default::default()
                    }),
                    audit_outcome: "unavailable".to_owned(),
                    audit_state: BenchmarkServerAuditState::Persisted.as_proto(),
                }
                .encode_to_vec()
                .into(),
            ),
        );
        assert_eq!(unknown.ownership(), BenchmarkGrpcOwnership::OutcomeUnknown);
        assert_eq!(unknown.reason_code(), "transport_outcome_unknown");
    }

    #[test]
    fn benchmark_typed_server_failures_preserve_outcome_reason_and_retryability() {
        let request_id = "TEST_CODE_benchmark_request";
        for spec in BENCHMARK_SERVER_FAILURES {
            let outcome = spec.audit_outcome;
            let reason = spec.reason_code;
            let retryable = spec.retryable;
            let audit_state = spec.audit_state;
            let detail = pb::BenchmarkErrorDetail {
                error: Some(pb::ErrorDetail {
                    request_id: request_id.to_owned(),
                    operation: Operation::BenchmarkBars as i32,
                    provider: "Tdx".to_owned(),
                    reason_code: reason.to_owned(),
                    retryable,
                    ..Default::default()
                }),
                audit_outcome: outcome.to_owned(),
                audit_state: audit_state.as_proto(),
            };
            let failure = classify_benchmark_status(
                request_id,
                tonic::Status::with_details(
                    tonic::Code::Internal,
                    "TEST_CODE typed server failure",
                    detail.encode_to_vec().into(),
                ),
            );
            let ownership = match audit_state {
                BenchmarkServerAuditState::Persisted => BenchmarkGrpcOwnership::ServerHandled,
                BenchmarkServerAuditState::AppendFailed => {
                    BenchmarkGrpcOwnership::ServerAuditAppendFailed
                }
            };
            assert_eq!(failure.ownership(), ownership);
            assert_eq!(failure.audit_outcome(), outcome);
            assert_eq!(failure.reason_code(), reason);
            assert_eq!(failure.retryable(), retryable);
        }
    }

    #[test]
    fn benchmark_server_failure_marker_rejects_client_reasons_and_illegal_tuples() {
        let request_id = "TEST_CODE_benchmark_request";
        for (outcome, reason, retryable, audit_state) in [
            (
                "unavailable",
                "bridge_disabled",
                false,
                BenchmarkServerAuditState::Persisted,
            ),
            (
                "partial",
                "provider_transport",
                false,
                BenchmarkServerAuditState::Persisted,
            ),
            (
                "unavailable",
                "acquisition_audit_unavailable",
                true,
                BenchmarkServerAuditState::Persisted,
            ),
            (
                "unavailable",
                "provider_transport",
                true,
                BenchmarkServerAuditState::AppendFailed,
            ),
        ] {
            let detail = pb::BenchmarkErrorDetail {
                error: Some(pb::ErrorDetail {
                    request_id: request_id.to_owned(),
                    operation: Operation::BenchmarkBars as i32,
                    provider: "Tdx".to_owned(),
                    reason_code: reason.to_owned(),
                    retryable,
                    ..Default::default()
                }),
                audit_outcome: outcome.to_owned(),
                audit_state: audit_state.as_proto(),
            };
            let failure = classify_benchmark_status(
                request_id,
                tonic::Status::with_details(
                    tonic::Code::Internal,
                    "TEST_CODE invalid typed server tuple",
                    detail.encode_to_vec().into(),
                ),
            );
            assert_eq!(failure.ownership(), BenchmarkGrpcOwnership::OutcomeUnknown);
            assert_eq!(failure.reason_code(), "transport_outcome_unknown");
        }
    }

    #[test]
    fn benchmark_unverified_status_has_ambiguous_transport_ownership() {
        let failure = classify_benchmark_status(
            "TEST_CODE_benchmark_request",
            tonic::Status::unavailable("TEST_CODE response lost"),
        );
        assert_eq!(failure.ownership(), BenchmarkGrpcOwnership::OutcomeUnknown);
        assert_eq!(failure.audit_outcome(), "unavailable");
        assert_eq!(failure.reason_code(), "transport_outcome_unknown");
        assert!(failure.retryable());
    }

    #[test]
    fn benchmark_typed_failure_without_provider_marker_is_outcome_unknown() {
        let request_id = "TEST_CODE_benchmark_request";
        let detail = pb::BenchmarkErrorDetail {
            error: Some(pb::ErrorDetail {
                request_id: request_id.to_owned(),
                operation: Operation::BenchmarkBars as i32,
                provider: String::new(),
                reason_code: "provider_transport".to_owned(),
                retryable: true,
                ..Default::default()
            }),
            audit_outcome: "unavailable".to_owned(),
            audit_state: BenchmarkServerAuditState::Persisted.as_proto(),
        };

        let failure = classify_benchmark_status(
            request_id,
            tonic::Status::with_details(
                tonic::Code::Internal,
                "TEST_CODE missing provider marker",
                detail.encode_to_vec().into(),
            ),
        );

        assert_eq!(failure.ownership(), BenchmarkGrpcOwnership::OutcomeUnknown);
        assert_eq!(failure.audit_outcome(), "unavailable");
        assert_eq!(failure.reason_code(), "transport_outcome_unknown");
        assert!(failure.retryable());
    }

    #[test]
    fn benchmark_test_helper_roundtrips_absent_provider_without_inventing_tdx() {
        let failure = benchmark_typed_failure_for_test(GatewayError::classified(
            "GrpcBridge",
            None,
            "unavailable",
            "provider_transport",
            true,
            "TEST_CODE absent provider",
        ));
        assert_eq!(failure.ownership(), BenchmarkGrpcOwnership::OutcomeUnknown);
        assert_eq!(failure.reason_code(), "transport_outcome_unknown");
        assert!(failure.retryable());
    }

    #[test]
    fn benchmark_unverified_response_envelope_has_ambiguous_ownership() {
        let response = pb::QueryResponse {
            request_id: "TEST_CODE_wrong_request".to_owned(),
            operation: Operation::BenchmarkBars as i32,
            admission: AdmissionState::Admitted as i32,
            selected_provider: "Tdx".to_owned(),
            batch_id: "TEST_CODE_unverified_envelope".to_owned(),
            complete: true,
            observed_at: "2026-08-21T15:01:00+08:00".to_owned(),
            source_at: String::new(),
            records: Vec::new(),
            source: "TEST_CODE benchmark response".to_owned(),
            diagnostic_blocker: String::new(),
        };
        let failure = parse_benchmark_query_response("TEST_CODE_expected_request", response)
            .expect_err("unverified request echo cannot prove server audit ownership");
        assert_eq!(failure.ownership(), BenchmarkGrpcOwnership::OutcomeUnknown);
        assert_eq!(failure.audit_outcome(), "unavailable");
        assert_eq!(failure.reason_code(), "transport_outcome_unknown");
        assert!(failure.retryable());
    }

    #[tokio::test]
    async fn benchmark_request_validation_precedes_wire_and_transport() {
        let transport_calls = std::sync::atomic::AtomicUsize::new(0);
        let shanghai = chrono::FixedOffset::east_opt(8 * 60 * 60).expect("Shanghai offset");
        let day = NaiveDate::from_ymd_opt(2026, 8, 21).expect("TEST_CODE date");
        let off_grid = crate::data_gateway::BenchmarkRequest {
            instrument: crate::data_gateway::HS300_CANONICAL.to_owned(),
            range: crate::data_gateway::BenchmarkRange::Minute1 {
                from: shanghai
                    .with_ymd_and_hms(2026, 8, 21, 9, 31, 30)
                    .single()
                    .expect("TEST_CODE second"),
                to: shanghai
                    .with_ymd_and_hms(2026, 8, 21, 9, 32, 0)
                    .single()
                    .expect("TEST_CODE minute"),
            },
        };
        let reversed = crate::data_gateway::BenchmarkRequest {
            instrument: crate::data_gateway::HS300_CANONICAL.to_owned(),
            range: crate::data_gateway::BenchmarkRange::Daily {
                from: day,
                to: day.pred_opt().expect("TEST_CODE previous day"),
            },
        };

        for (request, expected_reason) in [
            (off_grid, "benchmark_minute_range_off_grid"),
            (reversed, "benchmark_range_reversed"),
        ] {
            let error = benchmark_bars_with_query(&request, |_| {
                transport_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(Err(unknown_benchmark_transport_failure()))
            })
            .await
            .expect_err("invalid request must stop before transport construction");
            assert_eq!(error.ownership(), BenchmarkGrpcOwnership::ClientBeforeSend);
            assert_eq!(error.capability(), "BenchmarkBars");
            assert_eq!(error.audit_outcome(), "invalid_request");
            assert_eq!(error.reason_code(), expected_reason);
            assert!(!error.retryable());
        }
        assert_eq!(
            transport_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "invalid requests must not invoke the transport closure"
        );
    }

    #[tokio::test]
    async fn pure_nanosecond_minute_request_fails_before_transport() {
        let transport_calls = std::sync::atomic::AtomicUsize::new(0);
        let request = crate::data_gateway::BenchmarkRequest {
            instrument: crate::data_gateway::HS300_CANONICAL.to_owned(),
            range: crate::data_gateway::BenchmarkRange::Minute1 {
                from: DateTime::parse_from_rfc3339("2026-08-21T09:31:00.000000001+08:00")
                    .expect("TEST_CODE nanosecond minute"),
                to: DateTime::parse_from_rfc3339("2026-08-21T09:32:00+08:00")
                    .expect("TEST_CODE minute"),
            },
        };

        let error = benchmark_bars_with_query(&request, |_| {
            transport_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::ready(Err(unknown_benchmark_transport_failure()))
        })
        .await
        .expect_err("pure nanosecond off-grid request must stop before transport");

        assert_eq!(error.ownership(), BenchmarkGrpcOwnership::ClientBeforeSend);
        assert_eq!(error.audit_outcome(), "invalid_request");
        assert_eq!(error.reason_code(), "benchmark_minute_range_off_grid");
        assert!(!error.retryable());
        assert_eq!(transport_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn br238_external_errors_preserve_retryability_but_close_unknown_reason_codes() {
        let detail = ErrorDetail {
            provider: Some("Sina".to_string()),
            reason_code: Some("TEST_CODE_upstream_retry".to_string()),
            retryable: Some(true),
            ..Default::default()
        };
        let query = map_external_query_error(
            Operation::SecurityMetadata,
            &GrpcError::Internal {
                details: Box::new(detail.clone()),
            },
        );
        assert_eq!(query.provider(), Some(ProviderId::Sina));
        assert_eq!(query.reason_code(), "internal");
        assert!(query.retryable());
        assert!(!query.message().contains("TEST_CODE_upstream_retry"));

        let connection = map_external_connection_error(GrpcError::Internal {
            details: Box::new(detail),
        });
        assert_eq!(connection.provider(), Some(ProviderId::Sina));
        assert_eq!(connection.reason_code(), "internal");
        assert!(connection.retryable());
        assert!(!connection.message().contains("TEST_CODE_upstream_retry"));
    }

    #[test]
    fn br238_documented_provider_failure_reasons_survive_gateway_mapping() {
        for reason_code in [
            "provider_authentication_rejected",
            "provider_rate_limited",
            "provider_unavailable",
            "external_query_rejected",
            "provider_response_invalid",
        ] {
            let error = map_external_query_error(
                Operation::GlobalNews,
                &GrpcError::Internal {
                    details: Box::new(ErrorDetail {
                        provider: Some("Cailianpress".to_owned()),
                        reason_code: Some(reason_code.to_owned()),
                        retryable: Some(false),
                        ..Default::default()
                    }),
                },
            );
            assert_eq!(error.provider(), Some(ProviderId::Cailianpress));
            assert_eq!(error.reason_code(), reason_code);
            assert!(!error.retryable());
        }
    }

    #[test]
    fn p01_limit_pools_request_is_exact_upper_date_and_whole_pool_bound() {
        let date = NaiveDate::from_ymd_opt(2026, 8, 18).expect("TEST_CODE date");
        assert_eq!(
            limit_pools_request(date),
            serde_json::json!({
                "kind": "Upper",
                "trading_date": "2026-08-18",
                "limit": 200,
            })
        );
    }

    fn br238_external_capability_row(
        provider: &str,
        admission: ExternalAdmissionState,
        runtime_available: bool,
    ) -> ExternalCapability {
        ExternalCapability {
            operation: ExternalOperation::GlobalNews as i32,
            repository_admission: admission as i32,
            runtime_available,
            provider: provider.to_owned(),
            exact_scope: format!("TEST_CODE_{provider}_scope"),
            blocker: String::new(),
            diagnostic_available: admission == ExternalAdmissionState::Unadmitted,
        }
    }

    #[test]
    fn br238_external_capability_duplicate_rows_accept_ready_provider_in_either_order() {
        let method = known_external_method(ExternalOperation::GlobalNews);
        let unadmitted =
            br238_external_capability_row("diagnostic", ExternalAdmissionState::Unadmitted, false);
        let ready = br238_external_capability_row("ready", ExternalAdmissionState::Admitted, true);

        for rows in [
            vec![ready.clone(), unadmitted.clone()],
            vec![unadmitted.clone(), ready.clone()],
        ] {
            require_external_capability(&rows, method)
                .expect("any admitted runtime provider authorizes the External method");
        }
    }

    #[test]
    fn br238_external_capability_duplicate_rows_accept_later_runtime_provider() {
        let method = known_external_method(ExternalOperation::GlobalNews);
        let runtime_unavailable =
            br238_external_capability_row("cold", ExternalAdmissionState::Admitted, false);
        let ready = br238_external_capability_row("ready", ExternalAdmissionState::Admitted, true);

        for rows in [
            vec![ready.clone(), runtime_unavailable.clone()],
            vec![runtime_unavailable.clone(), ready.clone()],
        ] {
            require_external_capability(&rows, method)
                .expect("a later runtime provider must not be hidden by an unavailable row");
        }
    }

    #[test]
    fn br238_external_capability_duplicate_failures_classify_across_all_rows() {
        let method = known_external_method(ExternalOperation::GlobalNews);
        let unadmitted =
            br238_external_capability_row("diagnostic", ExternalAdmissionState::Unadmitted, false);
        let runtime_unavailable =
            br238_external_capability_row("cold", ExternalAdmissionState::Admitted, false);

        for rows in [
            vec![runtime_unavailable.clone(), unadmitted.clone()],
            vec![unadmitted.clone(), runtime_unavailable.clone()],
        ] {
            let error = require_external_capability(&rows, method)
                .expect_err("mixed failed rows have no ready provider");
            assert_eq!(
                error.reason_code(),
                "external_capability_runtime_unavailable"
            );
            assert!(error.retryable());
            assert_eq!(
                error.message(),
                "ExternalV1 GlobalNews: 已准入语义族的 runtime provider 暂不可用"
            );
        }

        let error =
            require_external_capability(&[], method).expect_err("an absent method remains missing");
        assert_eq!(error.reason_code(), "external_capability_missing");
        assert!(!error.retryable());
        assert_eq!(
            error.message(),
            "ExternalV1 GlobalNews: 服务端没有发布该语义族合同"
        );

        let all_unadmitted = [
            unadmitted.clone(),
            br238_external_capability_row(
                "diagnostic_two",
                ExternalAdmissionState::Unadmitted,
                false,
            ),
        ];
        let error = require_external_capability(&all_unadmitted, method)
            .expect_err("diagnostic-only rows remain unadmitted");
        assert_eq!(error.reason_code(), "external_capability_unadmitted");
        assert!(!error.retryable());
        assert_eq!(
            error.message(),
            "ExternalV1 GlobalNews: 该语义族只有未准入或诊断能力"
        );

        let all_runtime_unavailable = [
            runtime_unavailable,
            br238_external_capability_row("cold_two", ExternalAdmissionState::Admitted, false),
        ];
        let error = require_external_capability(&all_runtime_unavailable, method)
            .expect_err("admitted rows without a runtime provider remain unavailable");
        assert_eq!(
            error.reason_code(),
            "external_capability_runtime_unavailable"
        );
        assert!(error.retryable());
        assert_eq!(
            error.message(),
            "ExternalV1 GlobalNews: 已准入语义族的 runtime provider 暂不可用"
        );
    }

    #[test]
    fn br238_static_readiness_accepts_one_admitted_runtime_alias_per_family() {
        let admitted = |operation: ExternalOperation| ExternalCapability {
            operation: operation as i32,
            repository_admission: ExternalAdmissionState::Admitted as i32,
            runtime_available: true,
            provider: "TEST_CODE_provider".to_string(),
            exact_scope: "TEST_CODE_scope".to_string(),
            blocker: String::new(),
            diagnostic_available: false,
        };
        let mut capabilities = [
            ExternalOperation::SecurityMetadata,
            ExternalOperation::InstrumentNews,
            ExternalOperation::GlobalNews,
            ExternalOperation::Announcements,
            ExternalOperation::BoardMemberships,
            ExternalOperation::LimitPools,
        ]
        .into_iter()
        .map(admitted)
        .collect::<Vec<_>>();
        require_external_static_capabilities(&capabilities)
            .expect("one admitted runtime alias per static family is ready");

        capabilities.retain(|row| row.operation != ExternalOperation::InstrumentNews as i32);
        let error = require_external_static_capabilities(&capabilities)
            .expect_err("a missing semantic family must fail closed");
        assert_eq!(error.reason_code(), "external_capability_missing");
        assert!(!error.retryable());

        let mut diagnostic_only = admitted(ExternalOperation::InstrumentNews);
        diagnostic_only.repository_admission = ExternalAdmissionState::Unadmitted as i32;
        diagnostic_only.diagnostic_available = true;
        capabilities.push(diagnostic_only);
        let error = require_external_static_capabilities(&capabilities)
            .expect_err("an unadmitted diagnostic row cannot authorize production");
        assert_eq!(error.reason_code(), "external_capability_unadmitted");
        assert!(!error.retryable());
    }

    #[test]
    fn br238_live_readiness_requires_all_three_live_semantic_families() {
        let admitted = |operation: ExternalOperation| ExternalCapability {
            operation: operation as i32,
            repository_admission: ExternalAdmissionState::Admitted as i32,
            runtime_available: true,
            provider: "TEST_CODE_provider".to_string(),
            exact_scope: "TEST_CODE_scope".to_string(),
            blocker: String::new(),
            diagnostic_available: false,
        };
        let mut capabilities = [
            ExternalOperation::RealtimeQuotes,
            ExternalOperation::OrderBooks,
            ExternalOperation::T0Evidence,
        ]
        .into_iter()
        .map(admitted)
        .collect::<Vec<_>>();
        require_external_live_capabilities(&capabilities)
            .expect("all three admitted runtime live families are ready");

        capabilities.retain(|row| row.operation != ExternalOperation::T0Evidence as i32);
        let error = require_external_live_capabilities(&capabilities)
            .expect_err("missing T0 evidence authority must remain fail-closed");
        assert_eq!(error.reason_code(), "external_capability_missing");
        assert!(!error.retryable());
    }

    #[test]
    fn br238_live_wrappers_require_the_exact_requested_instrument_set() {
        let requested = vec!["TEST_CODE_600396".to_string()];
        require_exact_response_codes(
            "RealtimeMarketQuotes",
            &requested,
            &["TEST_CODE_600396".to_string()],
            ProviderId::Tencent,
        )
        .expect("one exact response identity is admitted");

        for returned in [
            vec![],
            vec!["TEST_CODE_000001".to_string()],
            vec![
                "TEST_CODE_600396".to_string(),
                "TEST_CODE_600396".to_string(),
            ],
        ] {
            let error = require_exact_response_codes(
                "RealtimeMarketQuotes",
                &requested,
                &returned,
                ProviderId::Tencent,
            )
            .expect_err("missing, extra or duplicate live identities fail closed");
            assert_eq!(error.reason_code(), "invalid_evidence");
            assert!(!error.retryable());
        }
    }

    #[test]
    fn br238_live_wrappers_reject_blank_requested_instrument_codes() {
        let capability = "RealtimeMarketQuotes";
        require_valid_requested_codes(capability, &["600519".to_owned()])
            .expect("one non-empty requested instrument is valid");
        for requested in [
            vec![String::new()],
            vec![" ".to_owned()],
            vec!["600519".to_owned(), "\t".to_owned()],
            vec![" 600519".to_owned()],
            vec!["600519 ".to_owned()],
        ] {
            let error = require_valid_requested_codes(capability, &requested)
                .expect_err("blank identity cannot authorize a live quote request");
            assert_eq!(error.reason_code(), "invalid_request");
            assert!(!error.retryable());
        }
    }

    #[test]
    fn br238_opening_route_keeps_verified_empty_distinct_from_required_records() {
        let batch = GatewayBatch::<u8>::VerifiedEmpty(crate::data_gateway::BatchEvidence {
            provider: ProviderId::Sina,
            source: "TEST_CODE_source".to_string(),
            source_at: None,
            observed_at: "2026-08-17T09:20:01+08:00".to_string(),
            batch_id: "TEST_CODE_opening_batch".to_string(),
        });

        let optional = opening_route("InstrumentNews", "ExternalV1", &batch, false)
            .expect("verified-empty is valid for bounded news");
        assert_eq!(optional.records, 0);
        assert_eq!(optional.source_at, None);

        let error = opening_route("RealtimeQuotes", "LocalBridgeV1", &batch, true)
            .expect_err("live quote canary requires an exact real record");
        assert_eq!(error.reason_code(), "opening_canary_empty");
        assert!(error.retryable());
    }

    fn br238_query(schema: &str, version: u32, data: serde_json::Value) -> QueryResult {
        use crate::grpc_client::envelope::{
            AcquisitionProvenance, CanonicalRecord, QueryAdmission,
        };
        QueryResult {
            admission: QueryAdmission::Admitted,
            selected_provider: "Tdx".to_owned(),
            batch_id: "TEST_CODE_OPENING_BATCH".to_owned(),
            complete: true,
            observed_at: "2026-08-17T01:30:00.250Z".to_owned(),
            source_at: "2026-08-17T01:30:00Z".to_owned(),
            records: vec![CanonicalRecord {
                schema: schema.to_owned(),
                schema_version: version,
                content_type: "application/json; charset=utf-8".to_owned(),
                data: serde_json::to_vec(&data).expect("TEST_CODE canonical payload"),
            }],
            provenance: AcquisitionProvenance::LocalWireSource("TEST_CODE_tdx".to_owned()),
            diagnostic_blocker: String::new(),
        }
    }

    #[test]
    fn fallback_book_checks_each_instrument_and_does_not_require_quote_fields() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-08-17T01:30:03Z")
            .unwrap()
            .to_utc();
        let row = serde_json::json!({
            "instrument":{"exchange":"Shanghai","code":"600519","asset_class":"Equity"},
            "provider":"Tencent","batch_id":"TEST_CODE_OPENING_BATCH","status":"Available",
            "source_at":"2026-08-17T01:30:00Z","observed_at":"2026-08-17T01:30:00.250Z"
        });
        let normalize = |data| {
            let mut q = br238_query("magic.market.order_book", 1, data);
            q.selected_provider = "Tencent".into();
            q.provenance =
                crate::grpc_client::envelope::AcquisitionProvenance::ExternalMtlsAuthority(
                    "grpc-mtls:test".into(),
                );
            GrpcSource::normalize_external_quote_book_records(
                &mut q,
                ExternalOperation::OrderBooks,
                Some(now),
            )
        };
        normalize(row.clone()).unwrap();
        for (key, bad) in [
            ("batch_id", "other"),
            ("provider", "Sina"),
            ("status", "Unavailable"),
            ("source_at", "2026-08-17T01:29:57Z"),
            ("observed_at", "2026-08-17T01:30:02Z"),
        ] {
            let mut invalid = row.clone();
            invalid[key] = bad.into();
            assert!(normalize(invalid).is_err(), "{key}");
        }
        let mut wrong_exchange = row;
        wrong_exchange["instrument"]["exchange"] = "Shenzhen".into();
        assert!(normalize(wrong_exchange).is_err());
    }

    #[test]
    fn external_quote_book_records_do_not_hide_a_future_row_behind_batch_time() {
        let row = |code: &str, source_at: &str| {
            br238_query(
                "magic.market.quote",
                1,
                serde_json::json!({
                    "instrument":{"code":code},
                    "source_at":source_at,
                    "observed_at":"1797909002.616118200"
                }),
            )
        };
        for operation in [
            ExternalOperation::RealtimeQuotes,
            ExternalOperation::OrderBooks,
        ] {
            let mut q = row("600519", "2026-12-22T11:10:00+08:00");
            q.selected_provider = "Tencent".into();
            q.source_at = "2026-12-22T11:10:00+08:00".into();
            q.observed_at = "1797909002.616118200".into();
            q.records
                .extend(row("000001", "2026-12-22T11:10:03+08:00").records);
            assert!(
                GrpcSource::normalize_external_quote_book_records(&mut q, operation, None).is_err()
            );
        }
    }

    #[test]
    fn external_quote_book_records_are_normalized_to_local_canonical_array() {
        use crate::grpc_client::envelope::{
            AcquisitionProvenance, CanonicalRecord, QueryAdmission,
        };

        let raw_record = |schema: &str, data: serde_json::Value| CanonicalRecord {
            schema: schema.to_owned(),
            schema_version: 1,
            content_type: "application/json; charset=utf-8".to_owned(),
            data: serde_json::to_vec(&data).expect("TEST_CODE external record"),
        };
        let mut quote = QueryResult {
            admission: QueryAdmission::Admitted,
            selected_provider: "Tencent".to_owned(),
            batch_id: "TEST_CODE_external_quote".to_owned(),
            complete: true,
            observed_at: "2026-08-17T01:30:02.250Z".to_owned(),
            source_at: "2026-08-17T01:30:02Z".to_owned(),
            records: vec![
                raw_record(
                    "magic.market.quote",
                    serde_json::json!({
                        "instrument": {"exchange": "Shanghai", "code": "600396", "asset_class": "Equity"},
                        "name": "TEST_CODE_600396",
                        "price": 8.98,
                        "previous_close": 9.15,
                        "change_percent": {"value": -1.86, "unit": "Percent"},
                        "source_at": "2026-08-17T01:30:02+08:00"
                    }),
                ),
                raw_record(
                    "magic.market.quote",
                    serde_json::json!({
                        "instrument": {"exchange": "Shenzhen", "code": "001216", "asset_class": "Equity"},
                        "name": "TEST_CODE_001216",
                        "price": 17.6,
                        "previous_close": 18.68,
                        "change_percent": {"value": -5.78, "unit": "Percent"},
                        "source_at": "2026-08-17T01:30:03+08:00"
                    }),
                ),
            ],
            provenance: AcquisitionProvenance::LocalWireSource("TEST_CODE_tencent".to_owned()),
            diagnostic_blocker: String::new(),
        };
        GrpcSource::normalize_external_quote_book_records(
            &mut quote,
            ExternalOperation::RealtimeQuotes,
            None,
        )
        .expect("TEST_CODE external quote normalization");
        assert_eq!(quote.records.len(), 1);
        assert_eq!(quote.records[0].schema, "market.realtime_quotes");
        let quote_batch = convert::realtime_quotes_at(
            &quote,
            chrono::DateTime::parse_from_rfc3339("2026-08-17T01:30:03Z")
                .expect("TEST_CODE now")
                .with_timezone(&chrono::Utc),
        )
        .expect("TEST_CODE normalized quote batch");
        let quotes = quote_batch.records();
        assert_eq!(quotes.len(), 2);
        assert_eq!(quotes[0].code, "600396");
        assert_eq!(quotes[0].change_percent, -1.86);
        assert_eq!(quotes[1].code, "001216");
        assert_eq!(quotes[1].previous_close, 18.68);

        let mut book = QueryResult {
            admission: QueryAdmission::Admitted,
            selected_provider: "Tencent".to_owned(),
            batch_id: "TEST_CODE_external_book".to_owned(),
            complete: true,
            observed_at: "2026-08-17T01:30:02.250Z".to_owned(),
            source_at: "2026-08-17T01:30:02Z".to_owned(),
            records: vec![raw_record(
                "magic.market.order_book",
                serde_json::json!({
                    "instrument": {"exchange": "Shanghai", "code": "600396", "asset_class": "Equity"},
                    "bids": [
                        {"price": 8.97, "quantity": 860.0},
                        {"price": 8.96, "quantity": 1043.0},
                        {"price": 8.95, "quantity": 1470.0},
                        {"price": 8.94, "quantity": 191.0},
                        {"price": 8.93, "quantity": 337.0}
                    ],
                    "asks": [
                        {"price": 8.98, "quantity": 482.0},
                        {"price": 8.99, "quantity": 259.0},
                        {"price": 9.0, "quantity": 344.0},
                        {"price": 9.01, "quantity": 173.0},
                        {"price": 9.02, "quantity": 12.0}
                    ],
                    "total_bid_quantity": 3901.0,
                    "total_ask_quantity": 1270.0,
                    "source_at": "2026-08-17T01:30:03+08:00"
                }),
            )],
            provenance: AcquisitionProvenance::LocalWireSource("TEST_CODE_tencent".to_owned()),
            diagnostic_blocker: String::new(),
        };
        GrpcSource::normalize_external_quote_book_records(
            &mut book,
            ExternalOperation::OrderBooks,
            None,
        )
        .expect("TEST_CODE external book normalization");
        assert_eq!(book.records.len(), 1);
        assert_eq!(book.records[0].schema, "market.order_books");
        let book_batch = convert::order_books_at(
            &book,
            chrono::DateTime::parse_from_rfc3339("2026-08-17T01:30:03Z")
                .expect("TEST_CODE now")
                .with_timezone(&chrono::Utc),
        )
        .expect("TEST_CODE normalized order book batch");
        let books = book_batch.records();
        assert_eq!(books.len(), 1);
        assert_eq!(books[0].code, "600396");
        assert_eq!(books[0].bids[0].price, 8.97);
        assert_eq!(books[0].total_ask_quantity, 1270.0);
    }

    #[test]
    fn br238_opening_canaries_cover_exact_and_fail_closed_identity_evidence_matrix() {
        const CODE: &str = "TEST_CODE_600519";

        let quote_query = br238_query(
            "market.realtime_quotes",
            1,
            serde_json::json!([{
                "code": CODE,
                "name": "TEST_CODE_SECURITY",
                "price": 10.0,
                "change_pct": 1.0,
                "previous_close": 9.9
            }]),
        );
        let quotes = convert::realtime_quotes(&quote_query).expect("TEST_CODE quote batch");
        exact_quote_canary(CODE, &quotes).expect("exact quote identity");
        assert_eq!(
            opening_route("RealtimeQuotes", "LocalBridgeV1", &quotes, true)
                .expect("exact quote opening route")
                .records,
            1
        );

        let book_query = br238_query(
            "market.order_books",
            1,
            serde_json::json!([{
                "code": CODE,
                "bids": [{"price": 9.99, "quantity": 100.0}],
                "asks": [{"price": 10.01, "quantity": 100.0}],
                "total_bid_quantity": 100.0,
                "total_ask_quantity": 100.0,
                "source_at": "2026-08-17T01:30:00Z"
            }]),
        );
        let books = convert::order_books(&book_query).expect("TEST_CODE order-book batch");
        exact_book_canary(CODE, &books).expect("exact order-book identity");
        assert_eq!(
            opening_route("OrderBooks", "LocalBridgeV1", &books, true)
                .expect("exact order-book opening route")
                .records,
            1
        );

        let membership_query = br238_query(
            "market.board_constituents",
            1,
            serde_json::json!([{
                "instrument_code": CODE,
                "board_code": "TEST_CODE_BK0475",
                "board_name": "TEST_CODE_BOARD",
                "kind": "Concept"
            }]),
        );
        let memberships =
            convert::board_constituents(&membership_query).expect("TEST_CODE membership batch");
        exact_membership_canary(CODE, &memberships).expect("exact membership identity");
        assert_eq!(
            opening_route("BoardConstituents", "LocalBridgeV1", &memberships, true,)
                .expect("exact membership opening route")
                .records,
            1
        );

        let t0_data = serde_json::json!({
            "requested_at": "2026-08-17T01:29:59Z",
            "source_at": "2026-08-17T01:30:00Z",
            "observed_at": "2026-08-17T01:30:00.250Z",
            "batch_id": "TEST_CODE_OPENING_BATCH",
            "time_untrustworthy": false,
            "records": [{
                "instrument": {
                    "exchange": "Shanghai",
                    "code": CODE,
                    "asset_class": "Equity"
                },
                "code": CODE,
                "requested_at": "2026-08-17T01:29:59Z",
                "source_at": "2026-08-17T01:30:00Z",
                "observed_at": "2026-08-17T01:30:00.250Z",
                "batch_id": "TEST_CODE_OPENING_BATCH",
                "quote": {
                    "price": 10.0,
                    "last_close": 9.9,
                    "open": 9.95,
                    "high": 10.1,
                    "low": 9.8,
                    "volume": 1000.0,
                    "amount": 10000.0,
                    "bids": [
                        {"price": 9.99, "volume": 100.0},
                        {"price": 9.98, "volume": 100.0},
                        {"price": 9.97, "volume": 100.0},
                        {"price": 9.96, "volume": 100.0},
                        {"price": 9.95, "volume": 100.0}
                    ],
                    "asks": [
                        {"price": 10.01, "volume": 100.0},
                        {"price": 10.02, "volume": 100.0},
                        {"price": 10.03, "volume": 100.0},
                        {"price": 10.04, "volume": 100.0},
                        {"price": 10.05, "volume": 100.0}
                    ]
                },
                "settled_daily": [],
                "completed_five_minute": [{
                    "at": "2026-08-17T09:35:00+08:00",
                    "open": 10.0,
                    "high": 10.1,
                    "low": 9.9,
                    "close": 10.0,
                    "volume": 1000.0,
                    "amount": 10000.0
                }],
                "intraday_average_price": 9.98
            }],
            "rejections": []
        });
        let t0_query = br238_query("market.t0_evidence", 2, t0_data);
        let t0 = convert::t0_evidence_batch(&t0_query).expect("TEST_CODE T0 batch");
        exact_t0_canary(CODE, &t0).expect("exact T0 identity");
        assert_eq!(
            opening_t0_route(&t0)
                .expect("exact T0 opening route")
                .records,
            1
        );

        let empty = convert::realtime_quotes(&br238_query(
            "market.realtime_quotes",
            1,
            serde_json::json!([]),
        ))
        .expect("TEST_CODE verified-empty quote batch");
        let error = opening_route("RealtimeQuotes", "LocalBridgeV1", &empty, true)
            .expect_err("empty canary must fail closed");
        assert_eq!(error.reason_code(), "opening_canary_empty");

        for (case, data) in [
            (
                "wrong",
                serde_json::json!([{
                    "code": "TEST_CODE_600520",
                    "name": "TEST_CODE_SECURITY",
                    "price": 10.0,
                    "change_pct": 1.0,
                    "previous_close": 9.9
                }]),
            ),
            (
                "duplicate",
                serde_json::json!([
                    {
                        "code": CODE,
                        "name": "TEST_CODE_SECURITY",
                        "price": 10.0,
                        "change_pct": 1.0,
                        "previous_close": 9.9
                    },
                    {
                        "code": CODE,
                        "name": "TEST_CODE_SECURITY",
                        "price": 10.0,
                        "change_pct": 1.0,
                        "previous_close": 9.9
                    }
                ]),
            ),
        ] {
            let batch = convert::realtime_quotes(&br238_query("market.realtime_quotes", 1, data))
                .expect("TEST_CODE identity batch");
            let error = exact_quote_canary(CODE, &batch)
                .expect_err("wrong or duplicate quote identity must fail closed");
            assert_eq!(
                error.reason_code(),
                "opening_canary_identity_mismatch",
                "case={case}"
            );
        }

        let mut rejected_t0 = t0.clone();
        rejected_t0
            .rejections
            .push(crate::data_gateway::T0Rejection {
                code: CODE.to_owned(),
                reason_code: "TEST_CODE_rejected".to_owned(),
                detail: "TEST_CODE rejected evidence".to_owned(),
                retryable: false,
            });
        let error = exact_t0_canary(CODE, &rejected_t0)
            .expect_err("a T0 rejection must fail the exact canary");
        assert_eq!(error.reason_code(), "opening_canary_identity_mismatch");

        let mut empty_source = quotes.clone();
        match &mut empty_source {
            GatewayBatch::Available { evidence, .. } => evidence.source.clear(),
            GatewayBatch::VerifiedEmpty(_) => panic!("TEST_CODE quote batch must be available"),
        }
        let error = opening_route("RealtimeQuotes", "LocalBridgeV1", &empty_source, true)
            .expect_err("blank source must fail closed");
        assert_eq!(error.reason_code(), "invalid_evidence");

        let mut empty_batch = quotes.clone();
        match &mut empty_batch {
            GatewayBatch::Available { evidence, .. } => evidence.batch_id.clear(),
            GatewayBatch::VerifiedEmpty(_) => panic!("TEST_CODE quote batch must be available"),
        }
        let error = opening_route("RealtimeQuotes", "LocalBridgeV1", &empty_batch, true)
            .expect_err("blank batch identity must fail closed");
        assert_eq!(error.reason_code(), "invalid_evidence");

        let mut future_source = quotes;
        match &mut future_source {
            GatewayBatch::Available { evidence, .. } => {
                evidence.source_at = Some("2026-08-17T01:30:01Z".to_owned());
            }
            GatewayBatch::VerifiedEmpty(_) => panic!("TEST_CODE quote batch must be available"),
        }
        let error = opening_route("RealtimeQuotes", "LocalBridgeV1", &future_source, true)
            .expect_err("source_at later than observed_at must fail closed");
        assert_eq!(error.reason_code(), "invalid_evidence");
    }

    #[test]
    fn fallback_quote_requires_available_canonical_instrument_and_schema() {
        let now = "2026-08-17T01:30:01Z".parse().unwrap();
        let row = serde_json::json!({
            "instrument":{"code":"600519","exchange":"Shanghai","asset_class":"Equity"},
            "provider":"Tencent","batch_id":"TEST_CODE_OPENING_BATCH","status":"Available",
            "observed_at":"2026-08-17T01:30:00.250Z","source_at":"2026-08-17T01:30:00Z",
            "name":"TEST_CODE","price":10.0,"previous_close":10.0,
            "change_percent":{"value":0.0,"unit":"Percent"}
        });
        let normalize = |schema, value| {
            let mut q = br238_query(schema, 1, value);
            q.selected_provider = "Tencent".into();
            GrpcSource::normalize_external_quote_book_records(
                &mut q,
                ExternalOperation::RealtimeQuotes,
                Some(now),
            )
        };
        assert!(normalize("magic.market.quote", row.clone()).is_ok());
        assert!(normalize("magic.market.order_book", row.clone()).is_err());
        for (path, wrong) in [
            ("/status", "Suspended"),
            ("/instrument/exchange", "Shenzhen"),
            ("/change_percent/unit", "Ratio"),
            ("/source_at", "2026-08-17T01:29:53Z"),
            ("/batch_id", "TEST_CODE_other"),
        ] {
            let mut bad = row.clone();
            *bad.pointer_mut(path).unwrap() = wrong.into();
            assert!(normalize("magic.market.quote", bad).is_err(), "{path}");
        }
    }

    #[tokio::test]
    async fn isolated_quotes_recover_a_complete_failed_page_only_once() {
        let _guard = test_grpc_env_guard();
        std::env::set_var("GRPC_MARKET_CLIENT_BUNDLE", "TEST_CODE_bundle");
        let bridge = bridge_for("RealtimeQuotes").unwrap();
        let codes = ["600519".to_owned(), "000001".to_owned()];
        let failure = || {
            Err(GrpcError::Unavailable {
                details: Box::default(),
            })
        };
        let fresh = |codes: &[String]| {
            let rows: Vec<_> = codes
                .iter()
                .map(|code| {
                    serde_json::json!({
                        "code":code, "name":"TEST_CODE", "price":10.0,
                        "change_pct":0.0,"previous_close":10.0
                    })
                })
                .collect();
            let mut q = br238_query("market.realtime_quotes", 1, rows.into());
            q.source_at = chrono::Utc::now().to_rfc3339();
            q.observed_at = q.source_at.clone();
            q.selected_provider = "Tencent".into();
            q.batch_id = "TEST_CODE_recovered".into();
            q.provenance =
                crate::grpc_client::envelope::AcquisitionProvenance::ExternalMtlsAuthority(
                    "grpc-mtls:test".into(),
                );
            Ok(q)
        };
        set_test_query_responses(vec![failure(), fresh(&codes)]);
        let recovered = bridge.isolate_quotes(&codes, true).await;
        assert_eq!((recovered.requests, recovered.failed_requests), (2, 1));
        assert_eq!(recovered.quotes.len(), 2);
        assert!(recovered
            .quotes
            .iter()
            .all(|q| q.batch_id == "TEST_CODE_recovered"));
        assert!(recovered.isolated.is_empty());

        set_test_query_responses(vec![failure(), fresh(&codes[..1]), failure(), failure()]);
        let partial = bridge.isolate_quotes(&codes, true).await;
        assert_eq!((partial.requests, partial.failed_requests), (4, 4));
        assert!(partial.quotes.is_empty());
        assert_eq!(partial.isolated, codes);
        set_test_query_responses(vec![failure()]);
        assert_eq!(bridge.isolate_quotes(&codes[..1], false).await.requests, 1);
        set_test_query_responses(vec![Err(GrpcError::PermissionDenied {
            details: Box::default(),
        })]);
        assert_eq!(bridge.isolate_quotes(&codes[..1], true).await.requests, 1);

        let codes: Vec<_> = (600000..600050).map(|i| i.to_string()).collect();
        set_test_query_responses((0..64).map(|_| failure()).collect());
        let exhausted = bridge.isolate_quotes(&codes, true).await;
        assert_eq!((exhausted.requests, exhausted.failed_requests), (64, 64));
        assert_eq!(exhausted.isolated.len(), codes.len());
        assert!(exhausted.quotes.is_empty());
    }

    #[tokio::test]
    async fn board_membership_never_combines_independent_instruments() {
        let _guard = test_grpc_env_guard();
        let bridge = bridge_for("BoardConstituents").unwrap();
        let codes = ["600519".to_owned(), "000001".to_owned()];
        set_test_query_responses(vec![]);
        assert!(bridge.board_constituents_many_async(&codes).await.is_err());
        let reply = || {
            br238_query(
                "market.board_constituents",
                1,
                serde_json::json!([{
                    "instrument_code":"000001","board_code":"TEST_CODE_1",
                    "board_name":"TEST_CODE","kind":"Concept"
                }]),
            )
        };
        set_test_query_responses(vec![Ok(reply()), Ok(reply())]);
        assert!(bridge.board_constituents_async(&codes[0]).await.is_err());
        assert_eq!(
            bridge
                .board_constituents_async(&codes[1])
                .await
                .unwrap()
                .records()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn isolated_quotes_start_with_legal_pages_and_reject_wrong_instrument() {
        let _guard = test_grpc_env_guard();
        let codes: Vec<String> = (600000..600051).map(|n| n.to_string()).collect();
        let page = |codes: &[String]| {
            let rows: Vec<_> = codes
                .iter()
                .map(|code| {
                    serde_json::json!({
                        "code": code, "name": "TEST_CODE", "price": 10.0,
                        "previous_close": 10.0, "change_pct": 0.0
                    })
                })
                .collect();
            let mut q = br238_query("market.realtime_quotes", 1, rows.into());
            q.source_at = chrono::Utc::now().to_rfc3339();
            q.observed_at = q.source_at.clone();
            Ok(q)
        };
        set_test_query_responses(vec![page(&codes[..50]), page(&["000001".into()])]);
        let result = bridge_for("RealtimeQuotes")
            .unwrap()
            .realtime_quotes_with_isolation(&codes)
            .await;
        assert_eq!(result.requests, 2);
        assert_eq!(result.quotes.len(), 50);
        assert_eq!(result.isolated, vec!["600050"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn book_fallback_only_uses_an_entire_fresh_batch_after_local_failure() {
        let _guard = test_grpc_env_guard();
        std::env::set_var("GRPC_MARKET_CLIENT_BUNDLE", "TEST_CODE_bundle");
        let bridge = bridge_for("OrderBooks").unwrap();
        let codes = ["600519".to_owned(), "000001".to_owned()];
        let failed = || {
            Err(GrpcError::Internal {
                details: Box::new(ErrorDetail {
                    provider: Some("Tencent".into()),
                    reason_code: Some("invalid_evidence".into()),
                    retryable: Some(false),
                    ..Default::default()
                }),
            })
        };
        let book = |age| {
            let source = (chrono::Utc::now() - chrono::Duration::seconds(age)).to_rfc3339();
            let bids = vec![serde_json::json!({"price":9.9,"quantity":3}); 5];
            let asks = vec![serde_json::json!({"price":10.1,"quantity":2}); 5];
            let mut q = br238_query(
                "market.order_books",
                1,
                serde_json::json!([{
                    "code":"600519","source_at":source,"bids":bids,"asks":asks,
                    "total_bid_quantity":15,"total_ask_quantity":10
                }]),
            );
            q.provenance =
                crate::grpc_client::envelope::AcquisitionProvenance::ExternalMtlsAuthority(
                    "grpc-mtls:test".into(),
                );
            q.selected_provider = "Tencent".into();
            q.source_at = source;
            q.observed_at = chrono::Utc::now().to_rfc3339();
            Ok(q)
        };
        set_test_query_responses(vec![failed()]);
        assert!(bridge
            .order_books_with_fallback(&codes, false)
            .await
            .is_err());
        set_test_query_responses(vec![Err(GrpcError::PermissionDenied {
            details: Box::default(),
        })]);
        assert!(bridge
            .order_books_with_fallback(&codes, true)
            .await
            .is_err());
        set_test_query_responses(vec![failed(), book(1)]);
        assert!(bridge
            .order_books_with_fallback(&codes, true)
            .await
            .is_err());
        set_test_query_responses(vec![failed(), book(6)]);
        assert!(bridge
            .order_books_with_fallback(&codes[..1], true)
            .await
            .is_err());
        set_test_query_responses(vec![failed(), book(1)]);
        let accepted = bridge
            .order_books_with_fallback(&codes[..1], true)
            .await
            .unwrap();
        assert_eq!(accepted.records()[0].code, "600519");
        assert_eq!(accepted.evidence().source, "grpc-mtls:test");
    }

    #[test]
    fn quote_fallback_never_accepts_partial_or_stale_prices() {
        let q = br238_query(
            "market.realtime_quotes",
            1,
            serde_json::json!([{
                "code":"600519","name":"TEST_CODE","price":10.0,"change_pct":0.0,"previous_close":10.0
            }]),
        );
        let now = chrono::DateTime::parse_from_rfc3339("2026-08-17T01:30:05Z")
            .unwrap()
            .to_utc();
        let codes = ["600519".to_owned(), "000001".to_owned()];
        assert!(GrpcSource::fresh_external_quote_batch(&codes[..1], &q, now).is_ok());
        assert!(GrpcSource::fresh_external_quote_batch(&codes, &q, now).is_err());
        assert!(GrpcSource::fresh_external_quote_batch(
            &codes[..1],
            &q,
            now + chrono::Duration::milliseconds(1)
        )
        .is_err());
    }

    #[test]
    fn task9_wire_quote_candidates_preserve_local_failure_for_coverage_classifier() {
        let query = br238_query(
            "market.realtime_quotes",
            1,
            serde_json::json!([
                {
                    "code": "TEST_CODE_A",
                    "name": "A",
                    "price": 10.0,
                    "change_pct": 1.0,
                    "previous_close": 9.9
                },
                {
                    "code": "TEST_CODE_B",
                    "name": "B",
                    "price": "bad-local-value",
                    "change_pct": 1.0,
                    "previous_close": 9.9
                }
            ]),
        );
        let now = chrono::DateTime::parse_from_rfc3339("2026-08-17T01:30:01Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let candidates = convert::realtime_quote_candidates_at(&query, now)
            .expect("shared envelope remains admissible");
        let requested = vec!["TEST_CODE_A".to_owned(), "TEST_CODE_B".to_owned()];
        let coverage =
            crate::data_gateway::RealtimeQuoteCoverage::classify(&requested, Ok(candidates));
        assert_eq!(
            coverage.disposition(),
            crate::data_gateway::QuoteCoverageDisposition::Partial
        );
        assert_eq!(coverage.accepted()[0].code, "TEST_CODE_A");
        assert_eq!(coverage.rejected()[0].code.as_deref(), Some("TEST_CODE_B"));
        assert_eq!(coverage.rejected()[0].reason_code, "invalid_quote_price");
        assert!(convert::realtime_quotes_at(&query, now).is_err());
    }

    #[test]
    fn task9_raw_futures_delivery_source_is_disabled_before_transport() {
        let _env = test_grpc_env_guard();
        std::env::set_var("GRPC_MARKET_ADDR", "http://127.0.0.1:1");
        reset_bridge();
        let bridge = bridge_for("FuturesDelivery").expect("bridge construction is lazy");
        let error = block_on(bridge.futures_delivery_async()).unwrap_err();
        assert_eq!(
            error.reason_code(),
            crate::data_gateway::futures_delivery::FUTURES_DELIVERY_CONTRACT_UNAVAILABLE_V1
        );
        assert!(!error.retryable());
        std::env::remove_var("GRPC_MARKET_ADDR");
        reset_bridge();
    }

    #[test]
    fn br238_diagnostic_report_retains_a_failure_and_later_success() {
        let mut report = OpeningDiagnosticReport::default();
        report.record_failure(
            "InstrumentNews",
            GatewayError::invalid_evidence(
                "InstrumentNews",
                Some(ProviderId::Sina),
                "TEST_CODE cutoff-empty failure",
            ),
        );
        report.record_ready(OpeningRouteReadiness {
            route: "Announcements",
            profile: "LocalBridgeV1",
            provider: ProviderId::Cninfo,
            source: "TEST_CODE_source".to_owned(),
            source_at: None,
            observed_at: "2026-08-20T09:00:00+08:00".to_owned(),
            batch_id: "TEST_CODE_batch".to_owned(),
            records: 0,
        });

        assert_eq!(
            report.attempted_route_names(),
            "InstrumentNews,Announcements"
        );
        assert_eq!(report.failed_route_names(), "InstrumentNews");
        assert_eq!(report.ready_routes().len(), 1);
        assert_eq!(report.failures().len(), 1);
        assert_eq!(report.failures()[0].capability, "InstrumentNews");
        assert!(!report.production_ready());
    }

    #[test]
    fn br246_diagnostic_audit_persists_every_attempt_without_fabricating_failure_evidence() {
        let _env = test_grpc_env_guard();
        use diesel::prelude::*;
        use diesel::sql_types::{BigInt, Integer, Nullable, Text};

        #[derive(QueryableByName)]
        struct PersistedAttempt {
            #[diesel(sql_type = Text)]
            capability: String,
            #[diesel(sql_type = Text)]
            provider: String,
            #[diesel(sql_type = Nullable<Text>)]
            source_at: Option<String>,
            #[diesel(sql_type = Nullable<Text>)]
            batch_id: Option<String>,
            #[diesel(sql_type = BigInt)]
            accepted_count: i64,
            #[diesel(sql_type = BigInt)]
            rejected_count: i64,
            #[diesel(sql_type = Text)]
            reason_code: String,
            #[diesel(sql_type = Integer)]
            retryable: i32,
        }

        crate::database::DatabaseManager::init(None).expect("TEST_CODE audit database");
        let mut report = OpeningDiagnosticReport::default();
        for (route, provider) in [
            ("SecurityMetadata", ProviderId::Sina),
            ("GlobalNews-Eastmoney", ProviderId::Eastmoney),
            ("GlobalNews-CLS", ProviderId::Cailianpress),
            ("GlobalNews-Jin10", ProviderId::Jin10),
            ("GlobalNews-ThePaper", ProviderId::ThePaper),
            ("Announcements", ProviderId::Cninfo),
            ("BoardConstituents", ProviderId::Eastmoney),
            ("LimitPools", ProviderId::Eastmoney),
        ] {
            report.record_ready(br238_ready_route(route, provider));
        }
        report.record_failure(
            "InstrumentNews",
            GatewayError::classified(
                "InstrumentNews",
                Some(ProviderId::Sina),
                "unavailable",
                "instrument_cutoff_empty",
                true,
                "TEST_CODE upstream detail must not become audit evidence",
            ),
        );

        audit_opening_diagnostic_report("TEST_CODE_OpeningStaticResident", &report)
            .expect("every diagnostic attempt must be immutably audited");

        let mut connection = crate::database::DatabaseManager::get()
            .get_conn()
            .expect("TEST_CODE audit connection");
        let rows = diesel::sql_query(
            "SELECT capability, provider, source_at, batch_id, accepted_count, \
                    rejected_count, reason_code, retryable \
             FROM data_acquisition_audit \
             WHERE capability LIKE 'TEST_CODE_OpeningStaticResident-%' \
             ORDER BY id ASC",
        )
        .load::<PersistedAttempt>(&mut connection)
        .expect("TEST_CODE diagnostic audit rows");

        assert_eq!(rows.len(), 9);
        assert_eq!(
            rows.iter()
                .map(|row| row.capability.as_str())
                .collect::<Vec<_>>(),
            vec![
                "TEST_CODE_OpeningStaticResident-SecurityMetadata",
                "TEST_CODE_OpeningStaticResident-GlobalNews-Eastmoney",
                "TEST_CODE_OpeningStaticResident-GlobalNews-CLS",
                "TEST_CODE_OpeningStaticResident-GlobalNews-Jin10",
                "TEST_CODE_OpeningStaticResident-GlobalNews-ThePaper",
                "TEST_CODE_OpeningStaticResident-Announcements",
                "TEST_CODE_OpeningStaticResident-BoardConstituents",
                "TEST_CODE_OpeningStaticResident-LimitPools",
                "TEST_CODE_OpeningStaticResident-InstrumentNews",
            ]
        );
        assert_eq!(rows.iter().filter(|row| row.accepted_count == 1).count(), 8);
        let failed = rows.last().expect("InstrumentNews failure row");
        assert_eq!(failed.provider, "Sina");
        assert_eq!(failed.source_at, None);
        assert_eq!(failed.batch_id, None);
        assert_eq!(failed.accepted_count, 0);
        assert_eq!(failed.rejected_count, 1);
        assert_eq!(failed.reason_code, "instrument_cutoff_empty");
        assert_eq!(failed.retryable, 1);
    }

    #[test]
    fn br159_opening_audits_cover_available_empty_failure_and_overflow() {
        let _env = test_grpc_env_guard();
        use diesel::prelude::*;
        use diesel::sql_types::{BigInt, Integer, Text};

        #[derive(Debug, QueryableByName, PartialEq, Eq)]
        struct PersistedOpeningAudit {
            #[diesel(sql_type = Text)]
            capability: String,
            #[diesel(sql_type = Text)]
            outcome: String,
            #[diesel(sql_type = BigInt)]
            accepted_count: i64,
            #[diesel(sql_type = BigInt)]
            rejected_count: i64,
            #[diesel(sql_type = Text)]
            reason_code: String,
            #[diesel(sql_type = Integer)]
            retryable: i32,
        }

        const PHASE: &str = "TEST_CODE_GATE_C_TASK7D";
        crate::database::DatabaseManager::init(None).expect("TEST_CODE audit database");

        let report = OpeningReadinessReport {
            routes: vec![
                br238_ready_route("Announcements", ProviderId::Cninfo),
                OpeningRouteReadiness {
                    records: 0,
                    ..br238_ready_route("BoardConstituents", ProviderId::Tdx)
                },
            ],
            degraded_routes: vec![],
        };
        audit_opening_readiness_report(PHASE, &report)
            .expect("TEST_CODE available and empty audit rows");

        let failure = GatewayError::classified(
            "TEST_CODE_Opening",
            Some(ProviderId::Tdx),
            "unavailable",
            "TEST_CODE_provider_unavailable",
            true,
            "TEST_CODE failure",
        );
        audit_opening_readiness_failure(PHASE, &failure).expect("TEST_CODE failure audit row");

        let load_rows = || {
            let mut connection = crate::database::DatabaseManager::get()
                .get_conn()
                .expect("TEST_CODE audit connection");
            diesel::sql_query(
                "SELECT capability, outcome, accepted_count, rejected_count, reason_code, retryable \
                 FROM data_acquisition_audit \
                 WHERE capability LIKE 'TEST_CODE_GATE_C_TASK7D-%' \
                 ORDER BY id ASC",
            )
            .load::<PersistedOpeningAudit>(&mut connection)
            .expect("TEST_CODE opening audit rows")
        };

        let rows = load_rows();
        assert_eq!(
            rows,
            vec![
                PersistedOpeningAudit {
                    capability: "TEST_CODE_GATE_C_TASK7D-Announcements".to_owned(),
                    outcome: "available".to_owned(),
                    accepted_count: 1,
                    rejected_count: 0,
                    reason_code: "accepted".to_owned(),
                    retryable: 0,
                },
                PersistedOpeningAudit {
                    capability: "TEST_CODE_GATE_C_TASK7D-BoardConstituents".to_owned(),
                    outcome: "verified_empty".to_owned(),
                    accepted_count: 0,
                    rejected_count: 0,
                    reason_code: "verified_empty".to_owned(),
                    retryable: 0,
                },
                PersistedOpeningAudit {
                    capability: "TEST_CODE_GATE_C_TASK7D-TEST_CODE_Opening".to_owned(),
                    outcome: "unavailable".to_owned(),
                    accepted_count: 0,
                    rejected_count: 1,
                    reason_code: "TEST_CODE_provider_unavailable".to_owned(),
                    retryable: 1,
                },
            ]
        );

        let overflow = OpeningReadinessReport {
            routes: vec![OpeningRouteReadiness {
                records: usize::MAX,
                ..br238_ready_route("TEST_CODE_Overflow", ProviderId::Tdx)
            }],
            degraded_routes: vec![],
        };
        let error = audit_opening_readiness_report(PHASE, &overflow)
            .expect_err("SQLite INTEGER overflow must fail before persistence");
        assert_eq!(error.audit_outcome(), "unavailable");
        assert_eq!(error.reason_code(), "acquisition_audit_unavailable");
        assert!(error.retryable());
        assert!(error.message().contains("accepted_count_overflow"));
        assert_eq!(
            load_rows(),
            rows,
            "overflow must not append a partial audit row"
        );
    }

    #[test]
    fn br246_diagnostic_audit_rejects_record_count_overflow() {
        let mut report = OpeningDiagnosticReport::default();
        let mut route = br238_ready_route("SecurityMetadata", ProviderId::Sina);
        route.records = usize::MAX;
        report.record_ready(route);

        let error = opening_diagnostic_audit_rows("TEST_CODE_OpeningStaticResident", &report)
            .expect_err("SQLite INTEGER overflow must fail instead of truncating");

        assert_eq!(error.audit_outcome(), "unavailable");
        assert_eq!(error.reason_code(), "acquisition_audit_unavailable");
        assert!(error.retryable());
        assert!(error.message().contains("accepted_count_overflow"));
    }

    #[test]
    fn br238_diagnostic_report_applies_the_existing_global_news_quorum() {
        let mut report = OpeningDiagnosticReport::default();
        for (route, provider) in [
            ("SecurityMetadata", ProviderId::Sina),
            ("InstrumentNews", ProviderId::Sina),
            ("GlobalNews-Eastmoney", ProviderId::Eastmoney),
            ("GlobalNews-CLS", ProviderId::Cailianpress),
            ("Announcements", ProviderId::Cninfo),
            ("BoardConstituents", ProviderId::Eastmoney),
            ("LimitPools", ProviderId::Eastmoney),
        ] {
            report.record_ready(br238_ready_route(route, provider));
        }
        for (route, provider) in [
            ("GlobalNews-Jin10", None),
            ("GlobalNews-ThePaper", Some(ProviderId::ThePaper)),
        ] {
            report.record_failure(
                route,
                GatewayError::classified(
                    "GlobalNews",
                    provider,
                    "unavailable",
                    "provider_unavailable",
                    true,
                    "TEST_CODE provider unavailable",
                ),
            );
        }

        assert_eq!(report.ready_routes().len(), 7);
        assert_eq!(report.failures().len(), 2);
        assert!(report.production_ready());
    }

    #[test]
    fn br238_instrument_news_request_reuses_one_captured_upper_bound() {
        let instrument = InstrumentId::new(
            crate::market_domain::Exchange::Shanghai,
            "TEST_CODE_600396",
            crate::market_domain::AssetClass::Equity,
        )
        .expect("TEST_CODE canonical instrument");
        let start = NaiveDate::from_ymd_opt(2026, 8, 18).expect("TEST_CODE start");
        let end = NaiveDate::from_ymd_opt(2026, 8, 19).expect("TEST_CODE end");
        let captured = DateTime::parse_from_rfc3339("2026-08-19T16:15:37.125+08:00")
            .expect("TEST_CODE captured clock");

        let params = instrument_news_request_params(&instrument, start, end, 20, captured);

        assert_eq!(params["captured_through"], "2026-08-19T16:15:37.125+08:00");
        assert_eq!(params["start"], "2026-08-18");
        assert_eq!(params["end"], "2026-08-19");
        assert_eq!(params["limit"], 20);
    }

    #[test]
    fn br238_opening_route_accepts_valid_fractional_unix_evidence_time() {
        let batch = GatewayBatch::<u8>::VerifiedEmpty(crate::data_gateway::BatchEvidence {
            provider: ProviderId::Sina,
            source: "TEST_CODE_source".to_string(),
            source_at: Some("1786931999.125000000".to_string()),
            observed_at: "1786932000.250000000".to_string(),
            batch_id: "TEST_CODE_fractional_unix".to_string(),
        });
        opening_route("InstrumentNews", "ExternalV1", &batch, false)
            .expect("fractional Unix evidence accepted by the production converter stays valid");
    }

    #[test]
    fn br238_opening_route_accepts_validated_jin10_provider_source_time() {
        let batch = GatewayBatch::<u8>::VerifiedEmpty(crate::data_gateway::BatchEvidence {
            provider: ProviderId::Jin10,
            source: GlobalNewsProvider::Jin10.source().to_owned(),
            source_at: Some("2026-08-19 22:41:08".to_owned()),
            observed_at: "1787150469.000000000".to_owned(),
            batch_id: "TEST_CODE_jin10_opening_batch".to_owned(),
        });

        opening_route("GlobalNews-Jin10", "ExternalV1", &batch, false)
            .expect("provider-specific source time was already admitted by the converter");
    }

    #[test]
    fn br238_limit_pools_readiness_keeps_the_exact_route_identity() {
        let batch =
            GatewayBatch::<LimitPoolEntry>::VerifiedEmpty(crate::data_gateway::BatchEvidence {
                provider: ProviderId::Tonghuashun,
                source: "TEST_CODE_ths_limit_pool".to_string(),
                source_at: Some("2026-08-14".to_string()),
                observed_at: "1786970635.386291000".to_string(),
                batch_id: "TEST_CODE_limit_pool_batch".to_string(),
            });

        let expected = NaiveDate::from_ymd_opt(2026, 8, 14).expect("TEST_CODE date");
        let route = opening_limit_pools_route(&batch, expected)
            .expect("strict converter evidence remains the exact BR-238 route");
        assert_eq!(route.route, "LimitPools");
        assert_eq!(route.profile, "LocalBridgeV1");
        assert_eq!(route.source_at.as_deref(), Some("2026-08-14"));

        let error = opening_limit_pools_route(
            &batch,
            NaiveDate::from_ymd_opt(2026, 8, 13).expect("TEST_CODE mismatched date"),
        )
        .expect_err("date-only evidence for a different request must fail closed");
        assert_eq!(error.reason_code(), "invalid_evidence");
        assert!(!error.retryable());
    }

    #[test]
    fn br238_opening_report_has_stable_route_order() {
        let report = OpeningReadinessReport {
            routes: vec![
                OpeningRouteReadiness {
                    route: "SecurityMetadata",
                    profile: "ExternalV1",
                    provider: ProviderId::Sina,
                    source: "TEST_CODE_source".to_string(),
                    source_at: None,
                    observed_at: "2026-08-17T09:20:01+08:00".to_string(),
                    batch_id: "TEST_CODE_batch_1".to_string(),
                    records: 1,
                },
                OpeningRouteReadiness {
                    route: "RealtimeQuotes",
                    profile: "LocalBridgeV1",
                    provider: ProviderId::Tencent,
                    source: "TEST_CODE_source".to_string(),
                    source_at: Some("2026-08-17T09:20:00+08:00".to_string()),
                    observed_at: "2026-08-17T09:20:01+08:00".to_string(),
                    batch_id: "TEST_CODE_batch_2".to_string(),
                    records: 1,
                },
            ],
            degraded_routes: vec![OpeningRouteFailure {
                route: "GlobalNews-Jin10",
                provider: ProviderId::Jin10,
                reason_code: "invalid_evidence",
                retryable: false,
                message: "TEST_CODE invalid evidence".to_string(),
            }],
        };
        assert_eq!(report.route_names(), "SecurityMetadata,RealtimeQuotes");
        assert_eq!(report.degraded_route_names(), "GlobalNews-Jin10");
    }

    /// D2 wire round-trip: proto ErrorDetail → GrpcError::details() → map_query_error
    /// 全链路保真 (与 grpc_server::handlers.rs Fetch 分支编码端对应)。
    #[test]
    fn map_query_error_roundtrip_from_status_detail() {
        let pb_detail = pb::ErrorDetail {
            request_id: "req-7".to_string(),
            operation: Operation::OutcomeDailyBars as i32,
            provider: "Tdx".to_string(),
            reason_code: "no_verified_batch".to_string(),
            retryable: true,
            ..Default::default()
        };
        let status = tonic::Status::with_details(
            tonic::Code::Internal,
            "取数失败",
            pb_detail.encode_to_vec().into(),
        );
        let g =
            map_legacy_durable_query_error(Operation::OutcomeDailyBars, &GrpcError::from(status));
        assert_eq!(g.provider(), Some(ProviderId::Tdx));
        assert_eq!(g.reason_code(), "no_verified_batch");
        assert!(g.retryable());
    }

    #[test]
    fn bridge_exists_without_legacy_mode_environment() {
        let _env = test_grpc_env_guard();
        std::env::remove_var("GRPC_MARKET_ADDR");
        reset_bridge();
        assert!(bridge_for("RealtimeQuotes").is_ok());
    }

    #[test]
    fn grpc_env_guard_reset_bridge_recovers_from_poisoned_cache() {
        let guard = test_grpc_env_guard();
        let cell = SOURCE.get_or_init(|| Mutex::new(None));
        let poisoned = std::panic::catch_unwind(|| {
            let _cache = cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            panic!("TEST_CODE poison bridge cache");
        });
        assert!(poisoned.is_err());

        reset_bridge();
        assert!(cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none());
        drop(guard);

        let reacquired = test_grpc_env_guard();
        assert!(SOURCE
            .get()
            .expect("TEST_CODE bridge cache initialized")
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none());
        drop(reacquired);
    }

    #[test]
    fn grpc_env_guard_restores_env_and_cache_after_panic_and_reacquires() {
        const KEYS: &[&str] = &["GRPC_MARKET_ADDR", "GRPC_MARKET_CLIENT_BUNDLE"];
        let baseline_guard = test_grpc_env_guard();
        let before: Vec<_> = KEYS
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect();
        drop(baseline_guard);
        let unwound = std::panic::catch_unwind(|| {
            let _env = test_grpc_env_guard();
            std::env::set_var("GRPC_MARKET_ADDR", "http://TEST_CODE_changed:1");
            std::env::set_var("GRPC_MARKET_CLIENT_BUNDLE", "/TEST_CODE_changed_bundle");
            let _ = bridge_for("RealtimeQuotes").expect("TEST_CODE configured bridge");
            let cell = SOURCE.get().expect("TEST_CODE bridge cache initialized");
            let _cache = cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            panic!("TEST_CODE unwind through env/cache guard");
        });
        assert!(unwound.is_err());

        let reacquired = test_grpc_env_guard();
        for (key, expected) in &before {
            assert_eq!(std::env::var_os(key), expected.clone(), "env key {key}");
        }
        assert!(SOURCE
            .get()
            .expect("TEST_CODE bridge cache initialized")
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none());
        drop(reacquired);
    }

    #[test]
    fn bridge_unreachable_is_fail_closed() {
        // 连接是惰性的: bridge_for 只注册实例, fail-closed 在方法层
        // (首个查询 ensure_connected 失败 → unavailable retryable)。
        let _env = test_grpc_env_guard();
        std::env::set_var("GRPC_MARKET_ADDR", "http://127.0.0.1:1");
        reset_bridge();
        let bridge = bridge_for("RealtimeQuotes").expect("bridge 实例存在");
        let err = bridge.realtime_quotes(&["600519".to_string()]).unwrap_err();
        assert!(err.retryable(), "服务端不可达必须 retryable");
        std::env::remove_var("GRPC_MARKET_ADDR");
        reset_bridge();
    }

    #[tokio::test]
    async fn sync_method_from_async_worker_does_not_panic() {
        // 生产事故回归 (2026-08-15 21:07 主线程 panic 杀进程): monitor 同步
        // 网关调用直接在 async worker 上发生, 旧判别器 Handle::block_on 触发
        // tokio "Cannot start a runtime from within a runtime"。修复后 async
        // worker 走独立 std 线程路径 → 服务端不可达返回 Err 而非 panic。
        let _env = test_grpc_env_guard();
        std::env::set_var("GRPC_MARKET_ADDR", "http://127.0.0.1:1");
        reset_bridge();
        let bridge = bridge_for("RealtimeQuotes").expect("bridge 实例存在");
        let err = bridge.realtime_quotes(&["600519".to_string()]).unwrap_err();
        assert!(
            err.retryable(),
            "async worker 路径也必须 fail-closed retryable"
        );
        std::env::remove_var("GRPC_MARKET_ADDR");
        reset_bridge();
    }

    #[test]
    fn startup_banner_is_grpc_only() {
        let _env = test_grpc_env_guard();
        let banner = startup_banner();
        assert!(banner.contains("数据源模式 = grpc"), "{banner}");
        assert!(!banner.contains("library"), "{banner}");
        assert!(!banner.contains("保持本地"), "{banner}");
    }

    #[test]
    fn br231_external_bundle_is_captured_but_never_printed() {
        let _env = test_grpc_env_guard();
        let secret_marker = "/TEST_CODE_private_bundle_marker";
        std::env::set_var("GRPC_MARKET_CLIENT_BUNDLE", secret_marker);
        reset_bridge();

        let bridge = bridge_for("SecurityMetadata").expect("bridge config");
        assert_eq!(
            bridge.external_bundle.as_deref(),
            Some(std::path::Path::new(secret_marker))
        );
        let banner = startup_banner();
        assert!(banner.contains("external-v1 = configured"), "{banner}");
        assert!(
            !banner.contains(secret_marker),
            "bundle path must stay secret-safe: {banner}"
        );

        std::env::remove_var("GRPC_MARKET_CLIENT_BUNDLE");
        reset_bridge();
    }

    #[test]
    fn br231_security_identity_requires_external_bundle() {
        let _env = test_grpc_env_guard();
        std::env::remove_var("GRPC_MARKET_CLIENT_BUNDLE");
        reset_bridge();

        let bridge = bridge_for("SecurityMetadata").expect("bridge config");
        let error =
            block_on(bridge.ensure_external_connected(known_external_method(
                ExternalOperation::SecurityMetadata,
            )))
            .map(|_| ())
            .expect_err("identity must not fall back to the local bridge contract");
        assert_eq!(error.capability(), "GrpcExternalV1");
        assert_eq!(error.reason_code(), "external_bundle_unconfigured");
        assert!(!error.retryable());

        reset_bridge();
    }

    #[test]
    fn br238_configured_global_news_never_falls_back_to_local_bridge() {
        let _env = test_grpc_env_guard();
        std::env::set_var("GRPC_MARKET_ADDR", "http://127.0.0.1:1");
        std::env::set_var(
            "GRPC_MARKET_CLIENT_BUNDLE",
            "/TEST_CODE_missing_global_news_bundle",
        );
        reset_bridge();

        let bridge = bridge_for("GlobalNews").expect("bridge config");
        let error = block_on(bridge.global_news_async(GlobalNewsProvider::Jin10, 1))
            .expect_err("configured ExternalV1 failure must not fall back to LocalBridgeV1");
        assert_eq!(error.capability(), "GrpcExternalV1");
        assert_eq!(error.reason_code(), "external_bundle_invalid");
        assert!(!error.retryable());

        std::env::remove_var("GRPC_MARKET_ADDR");
        std::env::remove_var("GRPC_MARKET_CLIENT_BUNDLE");
        reset_bridge();
    }

    #[test]
    fn br161_configured_market_announcements_never_falls_back_to_local_bridge() {
        let _env = test_grpc_env_guard();
        std::env::set_var("GRPC_MARKET_ADDR", "http://127.0.0.1:1");
        std::env::set_var(
            "GRPC_MARKET_CLIENT_BUNDLE",
            "/TEST_CODE_missing_market_announcements_bundle",
        );
        reset_bridge();

        let bridge = bridge_for("MarketAnnouncements").expect("bridge config");
        let date = chrono::NaiveDate::from_ymd_opt(2026, 9, 23).unwrap();
        let error = block_on(bridge.market_announcements_async(date, 300))
            .expect_err("configured ExternalV1 failure must not fall back to LocalBridgeV1");
        assert_eq!(error.capability(), "GrpcExternalV1");
        assert_eq!(error.reason_code(), "external_bundle_invalid");
        assert!(!error.retryable());

        std::env::remove_var("GRPC_MARKET_ADDR");
        std::env::remove_var("GRPC_MARKET_CLIENT_BUNDLE");
        reset_bridge();
    }

    #[test]
    fn br161_market_announcements_route_requires_typed_provenance() {
        let _env = test_grpc_env_guard();
        let date = chrono::NaiveDate::from_ymd_opt(2026, 9, 23).unwrap();
        let response = |provenance| QueryResult {
            admission: crate::grpc_client::envelope::QueryAdmission::Admitted,
            selected_provider: "Cninfo".to_string(),
            batch_id: "TEST_CODE_market_announcements".to_string(),
            complete: true,
            observed_at: "2026-09-23T18:01:00+08:00".to_string(),
            source_at: "2026-09-23T18:00:00+08:00".to_string(),
            records: vec![crate::grpc_client::envelope::CanonicalRecord {
                schema: "magic.market.announcement".to_string(),
                schema_version: 1,
                content_type: "application/json; charset=utf-8".to_string(),
                data: serde_json::json!({
                    "announcement_id": "TEST_CODE_announcement",
                    "code": "600000",
                    "category": "重大合同",
                    "title": "TEST_CODE 公告",
                    "published_at": "2026-09-23T18:00:00+08:00",
                    "url": "https://example.invalid/TEST_CODE_announcement"
                })
                .to_string()
                .into_bytes(),
            }],
            provenance,
            diagnostic_blocker: String::new(),
        };

        std::env::set_var(
            "GRPC_MARKET_CLIENT_BUNDLE",
            "/TEST_CODE_market_announcements_bundle",
        );
        reset_bridge();
        let bridge = bridge_for("MarketAnnouncements").unwrap();
        set_test_query_responses(vec![Ok(response(
            AcquisitionProvenance::ExternalMtlsAuthority(
                "grpc-mtls:magic-market.local".to_string(),
            ),
        ))]);
        let batch = block_on(bridge.market_announcements_async(date, 300)).unwrap();
        assert_eq!(batch.records().len(), 1);
        assert_eq!(batch.evidence().source, "grpc-mtls:magic-market.local");

        set_test_query_responses(vec![Ok(response(AcquisitionProvenance::LocalWireSource(
            "grpc-mtls:magic-market.local".to_string(),
        )))]);
        let error = block_on(bridge.market_announcements_async(date, 300)).unwrap_err();
        assert_eq!(error.reason_code(), "invalid_evidence");

        std::env::remove_var("GRPC_MARKET_CLIENT_BUNDLE");
        reset_bridge();
        let bridge = bridge_for("MarketAnnouncements").unwrap();
        set_test_query_responses(vec![Ok(response(AcquisitionProvenance::LocalWireSource(
            "grpc-mtls:evil.local".to_string(),
        )))]);
        let error = block_on(bridge.market_announcements_async(date, 300)).unwrap_err();
        assert_eq!(error.reason_code(), "invalid_evidence");
        // 通过公开入口再验证一遍，避免误接不校验市场来源的按票公告接口。
        crate::database::DatabaseManager::init(None).unwrap();
        set_test_query_responses(vec![Ok(response(AcquisitionProvenance::LocalWireSource(
            "TEST_CODE_wrong_source".to_string(),
        )))]);
        let error = block_on(
            crate::data_gateway::EventCalendarGateway::new().market_announcements(date, 300),
        )
        .unwrap_err();
        assert_eq!(error.reason_code(), "invalid_evidence");
        assert_eq!(error.capability(), "MarketAnnouncements");
    }

    #[test]
    fn br161_saturated_external_market_announcements_accept_bounded_prefix() {
        let _env = test_grpc_env_guard();
        let date = chrono::NaiveDate::from_ymd_opt(2026, 9, 23).unwrap();
        let response = |provenance| QueryResult {
            admission: crate::grpc_client::envelope::QueryAdmission::Admitted,
            selected_provider: "Cninfo".to_string(),
            batch_id: "TEST_CODE_market_announcements".to_string(),
            complete: true,
            observed_at: "2026-09-23T18:01:00+08:00".to_string(),
            source_at: "2026-09-23T18:00:00+08:00".to_string(),
            records: vec![crate::grpc_client::envelope::CanonicalRecord {
                schema: "magic.market.announcement".to_string(),
                schema_version: 1,
                content_type: "application/json; charset=utf-8".to_string(),
                data: serde_json::json!({
                    "announcement_id": "TEST_CODE_announcement",
                    "code": "600000",
                    "category": "重大合同",
                    "title": "TEST_CODE 公告",
                    "published_at": "2026-09-23T18:00:00+08:00",
                    "url": "https://example.invalid/TEST_CODE_announcement"
                })
                .to_string()
                .into_bytes(),
            }],
            provenance,
            diagnostic_blocker: String::new(),
        };

        std::env::set_var(
            "GRPC_MARKET_CLIENT_BUNDLE",
            "/TEST_CODE_market_announcements_bundle",
        );
        reset_bridge();
        let external = bridge_for("MarketAnnouncements").unwrap();
        set_test_query_responses(vec![Ok(response(
            AcquisitionProvenance::ExternalMtlsAuthority(
                "grpc-mtls:magic-market.local".to_string(),
            ),
        ))]);
        let saturated = block_on(external.market_announcements_async(date, 1)).unwrap();
        assert_eq!(saturated.records().len(), 1);

        std::env::remove_var("GRPC_MARKET_CLIENT_BUNDLE");
        reset_bridge();
        let local = bridge_for("MarketAnnouncements").unwrap();
        set_test_query_responses(vec![Ok(response(AcquisitionProvenance::LocalWireSource(
            "cninfo-market".to_string(),
        )))]);
        assert_eq!(
            block_on(local.market_announcements_async(date, 1))
                .unwrap()
                .records()
                .len(),
            1
        );
    }

    #[test]
    fn br238_opening_readiness_requires_external_bundle() {
        let _env = test_grpc_env_guard();
        std::env::remove_var("GRPC_MARKET_CLIENT_BUNDLE");
        reset_bridge();

        let error = block_on(external_static_opening_readiness())
            .expect_err("opening readiness must fail before producer startup");
        assert_eq!(error.capability(), "GrpcExternalV1");
        assert_eq!(error.reason_code(), "external_bundle_unconfigured");

        reset_bridge();
    }

    #[test]
    fn br238_global_news_quorum_requires_two_independent_verified_providers() {
        assert!(require_global_news_quorum(2, &[]).is_ok());
        assert!(require_global_news_quorum(4, &[]).is_ok());

        let retryable_failure = OpeningRouteFailure {
            route: "GlobalNews-CLS",
            provider: ProviderId::Cailianpress,
            reason_code: "upstream_unavailable",
            retryable: true,
            message: "TEST_CODE provider unavailable".to_string(),
        };

        let retryable = require_global_news_quorum(1, std::slice::from_ref(&retryable_failure))
            .expect_err("one verified provider cannot authorize the news chain");
        assert_eq!(retryable.reason_code(), "global_news_quorum_unavailable");
        assert!(retryable.retryable());
        assert!(retryable.message().contains("GlobalNews-CLS"));

        let deterministic_failure = OpeningRouteFailure {
            route: "GlobalNews-Jin10",
            provider: ProviderId::Jin10,
            reason_code: "invalid_evidence",
            retryable: false,
            message: "TEST_CODE invalid evidence".to_string(),
        };
        let deterministic =
            require_global_news_quorum(1, std::slice::from_ref(&deterministic_failure))
                .expect_err("deterministic provider failures still fail closed below quorum");
        assert_eq!(
            deterministic.reason_code(),
            "global_news_quorum_unavailable"
        );
        assert!(!deterministic.retryable());
    }

    fn br238_ready_route(route: &'static str, provider: ProviderId) -> OpeningRouteReadiness {
        OpeningRouteReadiness {
            route,
            profile: if matches!(
                route,
                "SecurityMetadata" | "InstrumentNews" | "BoardConstituents"
            ) || route.starts_with("GlobalNews-")
            {
                "ExternalV1"
            } else {
                "LocalBridgeV1"
            },
            provider,
            source: "TEST_CODE_source".to_owned(),
            source_at: Some("2026-08-18".to_owned()),
            observed_at: "2026-08-19T09:00:00+08:00".to_owned(),
            batch_id: format!("TEST_CODE_{route}"),
            records: 1,
        }
    }

    fn br238_failure(route: &'static str, provider: ProviderId) -> OpeningRouteFailure {
        OpeningRouteFailure {
            route,
            provider,
            reason_code: "invalid_evidence",
            retryable: false,
            message: format!("TEST_CODE {route} rejected"),
        }
    }

    #[test]
    fn br238_static_gate_requires_exact_limit_pools_route_and_all_nine_attempts() {
        let routes = vec![
            br238_ready_route("SecurityMetadata", ProviderId::Tencent),
            br238_ready_route("InstrumentNews", ProviderId::Sina),
            br238_ready_route("GlobalNews-CLS", ProviderId::Cailianpress),
            br238_ready_route("GlobalNews-ThePaper", ProviderId::ThePaper),
            br238_ready_route("Announcements", ProviderId::Cninfo),
            br238_ready_route("BoardConstituents", ProviderId::Tdx),
            br238_ready_route("LimitPools", ProviderId::Tonghuashun),
        ];
        let degraded_routes = vec![
            br238_failure("GlobalNews-Eastmoney", ProviderId::Eastmoney),
            br238_failure("GlobalNews-Jin10", ProviderId::Jin10),
        ];
        let report = OpeningReadinessReport {
            routes,
            degraded_routes,
        };
        require_external_static_readiness(&report)
            .expect("five exact non-news routes plus two news providers must be ready");

        let mut local = report.clone();
        local
            .routes
            .iter_mut()
            .find(|r| r.route == "BoardConstituents")
            .unwrap()
            .profile = "LocalBridgeV1";
        assert!(require_external_static_readiness(&local).is_err());

        let mut legacy = report.clone();
        legacy
            .routes
            .iter_mut()
            .find(|route| route.route == "LimitPools")
            .expect("LimitPools route")
            .route = "UpperLimitPoolReview";
        let error = require_external_static_readiness(&legacy)
            .expect_err("legacy UpperLimitPoolReview must never authorize BR-238");
        assert_eq!(error.reason_code(), "opening_static_attempt_set_invalid");
        assert!(!error.retryable());
    }

    #[test]
    fn br231_undelivered_external_contract_is_rejected_before_connection() {
        let _env = test_grpc_env_guard();
        std::env::remove_var("GRPC_MARKET_CLIENT_BUNDLE");
        reset_bridge();

        let bridge = bridge_for("ChainBatch").expect("bridge config");
        let error =
            block_on(bridge.query_external_op(Operation::ChainBatch, serde_json::json!({})))
                .expect_err("undelivered contract must be rejected before I/O");
        assert_eq!(error.reason_code(), "external_contract_rejected");
        assert!(!error.retryable());

        reset_bridge();
    }

    #[test]
    fn every_declared_operation_is_remote() {
        assert!(HOOKED_OPS.contains(&"StrongStockReasons"));
        assert!(HOOKED_OPS.contains(&"ChainBatch"));
    }

    #[test]
    fn hooked_ops_match_bridge_for_call_sites() {
        // 同时核对普通客户端和支持服务端本地取数的入口。
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/data_gateway");
        // These operations are owned by this module rather than a sibling
        // gateway file: ChainBatch has a typed helper below, while
        // StrongStockReasons is a declared remote-only contract view.
        let mut found: Vec<String> = vec!["ChainBatch".to_owned(), "StrongStockReasons".to_owned()];
        let mut entries: Vec<_> = std::fs::read_dir(&dir)
            .expect("src/data_gateway 可读")
            .filter_map(|e| e.ok())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            if path.file_name().and_then(|n| n.to_str()) == Some("grpc_source.rs") {
                continue; // 定义模块: 钩子调用在其他网关文件
            }
            let text = std::fs::read_to_string(&path).expect("读网关源文件");
            for prefix in ["bridge_for(\"", "bridge_for_server(\""] {
                for rest in text.split(prefix).skip(1) {
                    let (op, _) = rest
                        .split_once('"')
                        .unwrap_or_else(|| panic!("网关操作名称未闭合: {path:?}"));
                    found.push(op.to_owned());
                }
            }
        }
        // 一个 op 可有多个钩子调用点 (day1_flows/day5_flows 等) → 去重。
        found.sort();
        found.dedup();
        let mut expected: Vec<&str> = HOOKED_OPS.to_vec();
        expected.sort();
        assert_eq!(
            found, expected,
            "HOOKED_OPS 与真实 bridge_for 调用不一致 (banner 会撒谎)。\
             改钩子时同步 const, 改 const 时同步钩子。"
        );
    }

    /// M4c wire 契约: canned JSON (与 delegate.rs fetch_chain_batch / fixture.rs
    /// fixture-cb 视图保持一致) → VisibleChainBatch 反序列化 roundtrip。
    /// 服务端 build_for_date 输出经 serde_json::to_vec 直出, 客户端 from_slice 重建 —
    /// 这个测试 pin 住双向 serde 一致 (字段改名会在这里炸)。
    #[test]
    fn chain_batch_wire_roundtrip() {
        use crate::database::chain_intelligence::VisibleChainBatch;
        let canned = r#"{"batch_id":"fixture-cb","content_hash":"h1","trading_date":"2026-08-15","calculation_version":"v1","taxonomy_version":"t1","inputs":[{"input_id":"i1","ordinal":1,"capability":"limit-up","provider":"tdx","source":"tdx","source_at":"2026-08-15T10:00:00+08:00","observed_at":"2026-08-15T10:00:00+08:00","source_batch_id":"b1","source_batch_hash":"h1","content_hash":"h1"}],"chains":[{"chain_id":"c1","canonical_board_id":"BK0475","board_name":"白酒","upper_limit_count":3,"continuous_count":2,"members":[{"instrument_id":"600519","security_name":"贵州茅台","source_event_id":"e1","streak":2}]}],"rejections":[]}"#;
        let batch: VisibleChainBatch = serde_json::from_slice(canned.as_bytes())
            .expect("canned fixture-cb JSON → VisibleChainBatch");
        assert_eq!(batch.batch_id, "fixture-cb");
        assert_eq!(
            batch.trading_date.format("%Y-%m-%d").to_string(),
            "2026-08-15"
        );
        assert_eq!(batch.chains.len(), 1);
        assert_eq!(batch.chains[0].canonical_board_id, "BK0475");
        assert_eq!(batch.chains[0].members.len(), 1);
        assert_eq!(batch.chains[0].members[0].instrument_id, "600519");
        assert_eq!(batch.chains[0].members[0].streak, 2);
        assert!(batch.rejections.is_empty());
        // 双向: 序列化回去仍可重建 (服务端 to_vec → 客户端 from_slice 往返)。
        let reencoded = serde_json::to_vec(&batch).expect("VisibleChainBatch → bytes");
        let round: VisibleChainBatch = serde_json::from_slice(&reencoded).expect("重新反序列化");
        assert_eq!(round.batch_id, batch.batch_id);
        assert_eq!(round.trading_date, batch.trading_date);
    }
}
