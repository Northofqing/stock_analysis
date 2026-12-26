use crate::grpc_client::errors::{ErrorDetail, GrpcError};
use crate::grpc_client::external_pb::magic::market::v1::{
    market_data_service_client::MarketDataServiceClient, QueryRequest, QueryResponse,
};
use http_body::{Frame, SizeHint};
use prost::bytes::Buf as _;
use prost::encoding::{decode_key, decode_varint, skip_field, DecodeContext, WireType};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tonic::body::Body;
use tonic::codegen::{http, Bytes, Service};
use tonic::transport::Channel;

pub(crate) const EXTERNAL_QUERY_DECODE_LIMIT_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const EXTERNAL_QUERY_FRAMED_BODY_LIMIT_BYTES: usize =
    EXTERNAL_QUERY_DECODE_LIMIT_BYTES + 5;
#[derive(Clone, Copy)]
pub(crate) enum ExternalQueryLimit {
    Existing,
    OrdinaryWindow,
}
impl ExternalQueryLimit {
    fn bytes(self) -> usize {
        match self {
            Self::Existing => EXTERNAL_QUERY_DECODE_LIMIT_BYTES,
            Self::OrdinaryWindow => 8 * 1024 * 1024,
        }
    }
}
const EXTERNAL_WIRE_MATERIAL: &str = "external-unary-response-evidence-v1";
// The 2026-11-24.1 public bundle (67 market-data RPC; +ErrorDetail.instruments=12
// and +ProviderAttemptDetail.instruments=7, both additive; 74 rpc declarations
// total) compiles to this client descriptor. The VM build identity's server
// contract digest (`3ee2cd2d…`) is a distinct release identity — never use it here.
pub(crate) const EXTERNAL_V1_CLIENT_DESCRIPTOR_SHA256: &str =
    "ed5373a5a75b96c48281aea809e1fa58079b7241fce7abca30d8887253d892af";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) enum ExternalQueryMethod {
    #[serde(rename = "OPERATION_HISTORICAL_BARS")]
    HistoricalBars,
    #[serde(rename = "OPERATION_OUTCOME_DAILY_BARS")]
    OutcomeDailyBars,
    #[serde(rename = "OPERATION_MONEY_FLOWS")]
    MoneyFlows,
    #[serde(rename = "OPERATION_BOARD_FLOWS")]
    BoardFlows,
    #[serde(rename = "OPERATION_FUTURES_DELIVERY")]
    FuturesDelivery,
    #[serde(rename = "OPERATION_SECURITY_METADATA")]
    SecurityMetadata,
    #[serde(rename = "OPERATION_MARKET_ANNOUNCEMENTS")]
    MarketAnnouncements,
    #[serde(rename = "OPERATION_ANNOUNCEMENTS")]
    Announcements,
    #[serde(rename = "OPERATION_GLOBAL_NEWS")]
    GlobalNews,
    #[serde(rename = "OPERATION_INSTRUMENT_NEWS")]
    InstrumentNews,
    #[serde(rename = "OPERATION_CURRENT_AUCTION_OBSERVATIONS")]
    CurrentAuctionObservations,
    #[serde(rename = "OPERATION_ECONOMIC_RELEASE_OBSERVATIONS")]
    EconomicReleaseObservations,
    #[serde(rename = "OPERATION_ECONOMIC_RELEASE_SCHEDULE")]
    EconomicReleaseSchedule,
    #[serde(rename = "OPERATION_QUALIFIED_TRADING_FACTS")]
    QualifiedTradingFacts,
    #[serde(rename = "OPERATION_REALTIME_QUOTES")]
    RealtimeQuotes,
    #[serde(rename = "OPERATION_ORDER_BOOKS")]
    OrderBooks,
    #[serde(rename = "OPERATION_BOARD_DIRECTORY")]
    BoardDirectory,
    /// 2026-10-19: Windows e2319f5 给 BoardMemberships 加了 Eastmoney provider
    /// （preferred_provider=Eastmoney → eastmoney:industry:<名称>，与 BoardFlows
    /// 的 board_name 同源）。之前不在 ExternalV1 路由表里，客户端直接本地
    /// Unimplemented，请求根本没发出去。
    #[serde(rename = "OPERATION_BOARD_MEMBERSHIPS")]
    BoardMemberships,
    /// 2026-10-21: Windows d75f09d 给 BoardConstituents 加了 Eastmoney 臂
    /// （`BK####` → 成分股，`preferred_provider=Eastmoney`）。之前不在 ExternalV1
    /// 路由表里，客户端在本地就返回 `Unimplemented { details: 全空 }`，
    /// 请求根本没发出去（日志表现为 reason_code=external_query_rejected、provider=None）。
    #[serde(rename = "OPERATION_BOARD_CONSTITUENTS")]
    BoardConstituents,
    /// 6.6：ExternalV1 已有 FinancialStatements RPC，但此前未进 ExternalV1
    /// 查询路由表，客户端在本地就返回 Unimplemented（请求没发出去）。
    #[serde(rename = "OPERATION_FINANCIAL_STATEMENTS")]
    FinancialStatements,
    /// 7.4：MinuteData 合同适配器和 `build_external_native_query_request` 都已支持，
    /// 但漏了这张路由表 —— `from_external_operation` 返回 None，客户端本地
    /// Unimplemented，日志只剩 `external_query_rejected provider=None`，请求根本没发出。
    /// 2026-11-17 14:00 槽 10 只×5 日全部失败即此。
    #[serde(rename = "OPERATION_MINUTE_DATA")]
    MinuteData,
    #[serde(rename = "OPERATION_FUND_FLOW_SERIES")]
    FundFlowSeries,
}

impl ExternalQueryMethod {
    const SERVICE: &'static str = "magic.market.v1.MarketDataService";

    fn generated_method(self) -> &'static str {
        match self {
            Self::HistoricalBars => "HistoricalBars",
            Self::OutcomeDailyBars => "OutcomeDailyBars",
            Self::MoneyFlows => "MoneyFlows",
            Self::BoardFlows => "BoardFlows",
            Self::FuturesDelivery => "FuturesDelivery",
            Self::SecurityMetadata => "SecurityMetadata",
            Self::MarketAnnouncements => "MarketAnnouncements",
            Self::Announcements => "Announcements",
            Self::GlobalNews => "GlobalNews",
            Self::InstrumentNews => "InstrumentNews",
            Self::CurrentAuctionObservations => "CurrentAuctionObservations",
            Self::EconomicReleaseObservations => "EconomicReleaseObservations",
            Self::EconomicReleaseSchedule => "EconomicReleaseSchedule",
            Self::QualifiedTradingFacts => "QualifiedTradingFacts",
            Self::RealtimeQuotes => "RealtimeQuotes",
            Self::OrderBooks => "OrderBooks",
            Self::BoardDirectory => "BoardDirectory",
            Self::BoardMemberships => "BoardMemberships",
            Self::BoardConstituents => "BoardConstituents",
            Self::FinancialStatements => "FinancialStatements",
            Self::MinuteData => "MinuteData",
            Self::FundFlowSeries => "FundFlowSeries",
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::HistoricalBars => "/magic.market.v1.MarketDataService/HistoricalBars",
            Self::OutcomeDailyBars => "/magic.market.v1.MarketDataService/OutcomeDailyBars",
            Self::MoneyFlows => "/magic.market.v1.MarketDataService/MoneyFlows",
            Self::BoardFlows => "/magic.market.v1.MarketDataService/BoardFlows",
            Self::FuturesDelivery => "/magic.market.v1.MarketDataService/FuturesDelivery",
            Self::SecurityMetadata => "/magic.market.v1.MarketDataService/SecurityMetadata",
            Self::MarketAnnouncements => "/magic.market.v1.MarketDataService/MarketAnnouncements",
            Self::Announcements => "/magic.market.v1.MarketDataService/Announcements",
            Self::GlobalNews => "/magic.market.v1.MarketDataService/GlobalNews",
            Self::InstrumentNews => "/magic.market.v1.MarketDataService/InstrumentNews",
            Self::CurrentAuctionObservations => {
                "/magic.market.v1.MarketDataService/CurrentAuctionObservations"
            }
            Self::EconomicReleaseObservations => {
                "/magic.market.v1.MarketDataService/EconomicReleaseObservations"
            }
            Self::EconomicReleaseSchedule => {
                "/magic.market.v1.MarketDataService/EconomicReleaseSchedule"
            }
            Self::QualifiedTradingFacts => {
                "/magic.market.v1.MarketDataService/QualifiedTradingFacts"
            }
            Self::RealtimeQuotes => "/magic.market.v1.MarketDataService/RealtimeQuotes",
            Self::OrderBooks => "/magic.market.v1.MarketDataService/OrderBooks",
            Self::BoardDirectory => "/magic.market.v1.MarketDataService/BoardDirectory",
            Self::BoardMemberships => "/magic.market.v1.MarketDataService/BoardMemberships",
            Self::BoardConstituents => "/magic.market.v1.MarketDataService/BoardConstituents",
            Self::FinancialStatements => "/magic.market.v1.MarketDataService/FinancialStatements",
            Self::MinuteData => "/magic.market.v1.MarketDataService/MinuteData",
            Self::FundFlowSeries => "/magic.market.v1.MarketDataService/FundFlowSeries",
        }
    }

    fn matches_binding(self, path: &str, grpc_method: Option<&tonic::GrpcMethod<'static>>) -> bool {
        path == self.path()
            && grpc_method.is_some_and(|grpc_method| {
                grpc_method.service() == Self::SERVICE
                    && grpc_method.method() == self.generated_method()
            })
    }

    pub(crate) fn from_local_operation(
        operation: crate::grpc_client::pb::magic::market::v1::Operation,
    ) -> Option<Self> {
        use crate::grpc_client::pb::magic::market::v1::Operation;
        match operation {
            Operation::SecurityMetadata => Some(Self::SecurityMetadata),
            Operation::MarketAnnouncements => Some(Self::MarketAnnouncements),
            Operation::Announcements => Some(Self::Announcements),
            Operation::GlobalNews => Some(Self::GlobalNews),
            Operation::InstrumentNews => Some(Self::InstrumentNews),
            Operation::BoardConstituents => Some(Self::BoardConstituents),
            Operation::FinancialStatements => Some(Self::FinancialStatements),
            _ => None,
        }
    }

    pub(crate) fn from_external_operation(
        operation: crate::grpc_client::external_pb::magic::market::v1::Operation,
    ) -> Option<Self> {
        use crate::grpc_client::external_pb::magic::market::v1::Operation;
        match operation {
            Operation::HistoricalBars => Some(Self::HistoricalBars),
            Operation::OutcomeDailyBars => Some(Self::OutcomeDailyBars),
            Operation::MoneyFlows => Some(Self::MoneyFlows),
            Operation::BoardFlows => Some(Self::BoardFlows),
            Operation::FuturesDelivery => Some(Self::FuturesDelivery),
            Operation::CurrentAuctionObservations => Some(Self::CurrentAuctionObservations),
            Operation::EconomicReleaseObservations => Some(Self::EconomicReleaseObservations),
            Operation::EconomicReleaseSchedule => Some(Self::EconomicReleaseSchedule),
            Operation::QualifiedTradingFacts => Some(Self::QualifiedTradingFacts),
            Operation::RealtimeQuotes => Some(Self::RealtimeQuotes),
            Operation::OrderBooks => Some(Self::OrderBooks),
            Operation::BoardDirectory => Some(Self::BoardDirectory),
            Operation::BoardConstituents => Some(Self::BoardConstituents),
            Operation::BoardMemberships => Some(Self::BoardMemberships),
            Operation::FinancialStatements => Some(Self::FinancialStatements),
            Operation::Announcements => Some(Self::Announcements),
            Operation::MinuteData => Some(Self::MinuteData),
            Operation::FundFlowSeries => Some(Self::FundFlowSeries),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExternalWireEvidenceV1 {
    pub(crate) material: String,
    pub(crate) profile: String,
    pub(crate) method: ExternalQueryMethod,
    pub(crate) client_descriptor_sha256: String,
    pub(crate) evidence: ExternalWireMaterialV1,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) enum ExternalWireMaterialV1 {
    Payload {
        protobuf_payload: Vec<u8>,
        payload_sha256: String,
        decode_limit_bytes: usize,
    },
    Missing {
        framed_body_limit_bytes: usize,
    },
    Overflow {
        framed_body_limit_bytes: usize,
        observed_framed_body_bytes_at_least: usize,
    },
    InvalidFrame {
        failure: ExternalFrameFailureV1,
        grpc_body_bytes: Vec<u8>,
        body_sha256: String,
        framed_body_limit_bytes: usize,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) enum ExternalFrameFailureV1 {
    HeaderTruncated,
    CompressionUnsupported,
    PayloadLengthExceedsLimit,
    PayloadTruncated,
    TrailingData,
}

impl ExternalWireEvidenceV1 {
    fn new(method: ExternalQueryMethod, evidence: ExternalWireMaterialV1) -> Self {
        Self {
            material: EXTERNAL_WIRE_MATERIAL.to_owned(),
            profile: "ExternalV1".to_owned(),
            method,
            client_descriptor_sha256: EXTERNAL_V1_CLIENT_DESCRIPTOR_SHA256.to_owned(),
            evidence,
        }
    }

    pub(crate) fn payload(&self) -> Option<&[u8]> {
        match &self.evidence {
            ExternalWireMaterialV1::Payload {
                protobuf_payload, ..
            } => Some(protobuf_payload),
            _ => None,
        }
    }

    pub(crate) fn validate(&self, method: ExternalQueryMethod) -> Result<(), GrpcError> {
        self.validate_bound(
            method,
            self.client_descriptor_sha256 == EXTERNAL_V1_CLIENT_DESCRIPTOR_SHA256
                && compiled_descriptor_sha256() == EXTERNAL_V1_CLIENT_DESCRIPTOR_SHA256,
        )
    }

    pub(crate) fn validate_historical(&self, method: ExternalQueryMethod) -> Result<(), GrpcError> {
        self.validate_bound(
            method,
            crate::grpc_client::historical_external::accepts_descriptor(
                &self.client_descriptor_sha256,
            ),
        )
    }

    pub(crate) fn validate_descriptor(
        &self,
        method: ExternalQueryMethod,
        descriptor: &str,
    ) -> Result<(), GrpcError> {
        self.validate_bound(
            method,
            self.client_descriptor_sha256 == descriptor
                && super::external_decoder::ExternalDecoder::for_descriptor(descriptor).is_ok(),
        )
    }

    pub(crate) fn validate_window(&self, descriptor: &str) -> Result<(), GrpcError> {
        self.validate_bound_limit(
            ExternalQueryMethod::HistoricalBars,
            self.client_descriptor_sha256 == descriptor
                && super::external_decoder::ExternalDecoder::for_descriptor(descriptor).is_ok(),
            ExternalQueryLimit::OrdinaryWindow,
        )
    }
    fn validate_bound(
        &self,
        method: ExternalQueryMethod,
        descriptor_valid: bool,
    ) -> Result<(), GrpcError> {
        self.validate_bound_limit(method, descriptor_valid, ExternalQueryLimit::Existing)
    }
    fn validate_bound_limit(
        &self,
        method: ExternalQueryMethod,
        descriptor_valid: bool,
        limit: ExternalQueryLimit,
    ) -> Result<(), GrpcError> {
        if self.material != EXTERNAL_WIRE_MATERIAL
            || self.profile != "ExternalV1"
            || self.method != method
            || !descriptor_valid
        {
            return Err(wire_error("external_response_wire_invalid"));
        }
        match &self.evidence {
            ExternalWireMaterialV1::Payload {
                protobuf_payload,
                payload_sha256,
                decode_limit_bytes,
            } => {
                if *decode_limit_bytes != limit.bytes()
                    || protobuf_payload.len() > *decode_limit_bytes
                    || *payload_sha256 != hex::encode(Sha256::digest(protobuf_payload))
                {
                    return Err(wire_error("external_response_wire_invalid"));
                }
            }
            ExternalWireMaterialV1::Missing {
                framed_body_limit_bytes,
            } => {
                if *framed_body_limit_bytes != limit.bytes() + 5 {
                    return Err(wire_error("external_response_wire_invalid"));
                }
            }
            ExternalWireMaterialV1::Overflow {
                framed_body_limit_bytes,
                observed_framed_body_bytes_at_least,
            } => {
                if *framed_body_limit_bytes != limit.bytes() + 5
                    || *observed_framed_body_bytes_at_least <= *framed_body_limit_bytes
                {
                    return Err(wire_error("external_response_wire_invalid"));
                }
            }
            ExternalWireMaterialV1::InvalidFrame {
                failure,
                grpc_body_bytes,
                body_sha256,
                framed_body_limit_bytes,
            } => {
                if *framed_body_limit_bytes != limit.bytes() + 5
                    || grpc_body_bytes.is_empty()
                    || grpc_body_bytes.len() > *framed_body_limit_bytes
                    || *body_sha256 != hex::encode(Sha256::digest(grpc_body_bytes))
                    || parse_uncompressed_unary_frame_limit(grpc_body_bytes, limit.bytes()).err()
                        != Some(*failure)
                {
                    return Err(wire_error("external_response_wire_invalid"));
                }
            }
        }
        Ok(())
    }
}

pub(crate) enum ExternalQueryCall {
    Response {
        message: QueryResponse,
        evidence: ExternalWireEvidenceV1,
    },
    /// Remote status; `evidence` is whatever body material arrived with it
    /// (normally `Missing` for a trailers-only status).
    UnaryStatus {
        status: tonic::Status,
        evidence: ExternalWireEvidenceV1,
    },
    LocalWireFailure {
        error: GrpcError,
        evidence: ExternalWireEvidenceV1,
    },
}

#[derive(Clone)]
pub(crate) struct ExternalQueryTransport {
    client: MarketDataServiceClient<CapturedExternalChannel>,
    channel: Channel,
}

impl ExternalQueryTransport {
    pub(crate) fn new(channel: Channel) -> Self {
        let client = MarketDataServiceClient::new(CapturedExternalChannel(channel.clone()))
            .max_decoding_message_size(EXTERNAL_QUERY_DECODE_LIMIT_BYTES);
        Self { client, channel }
    }

    pub(crate) async fn call_with_descriptor(
        &mut self,
        method: ExternalQueryMethod,
        request: tonic::Request<QueryRequest>,
        descriptor: &str,
    ) -> ExternalQueryCall {
        self.call_with_limit(method, request, descriptor, ExternalQueryLimit::Existing)
            .await
    }
    pub(crate) async fn call_window(
        &mut self,
        request: tonic::Request<QueryRequest>,
        descriptor: &str,
    ) -> ExternalQueryCall {
        self.call_with_limit(
            ExternalQueryMethod::HistoricalBars,
            request,
            descriptor,
            ExternalQueryLimit::OrdinaryWindow,
        )
        .await
    }
    async fn call_with_limit(
        &mut self,
        method: ExternalQueryMethod,
        mut request: tonic::Request<QueryRequest>,
        descriptor: &str,
        limit: ExternalQueryLimit,
    ) -> ExternalQueryCall {
        if let Err(error) = super::external_decoder::ExternalDecoder::for_descriptor(descriptor)
            .and_then(|decoder| {
                decoder.query_request(&prost::Message::encode_to_vec(request.get_ref()))
            })
        {
            let mut evidence = ExternalWireEvidenceV1::new(
                method,
                ExternalWireMaterialV1::Missing {
                    framed_body_limit_bytes: limit.bytes() + 5,
                },
            );
            evidence.client_descriptor_sha256 = descriptor.to_owned();
            return ExternalQueryCall::LocalWireFailure { error, evidence };
        }
        let capture = CaptureHandle::with_limit(method, limit);
        request.extensions_mut().insert(capture.clone());
        let mut client = self.client.clone().max_decoding_message_size(limit.bytes());
        let response = if matches!(limit, ExternalQueryLimit::OrdinaryWindow) {
            let mut grpc = tonic::client::Grpc::new(CapturedExternalChannel(self.channel.clone()))
                .max_decoding_message_size(limit.bytes());
            match grpc.ready().await {
                Err(e) => Err(tonic::Status::unavailable(e.to_string())),
                Ok(()) => {
                    request.extensions_mut().insert(tonic::GrpcMethod::new(
                        ExternalQueryMethod::SERVICE,
                        method.generated_method(),
                    ));
                    grpc.unary(
                        request,
                        http::uri::PathAndQuery::from_static(method.path()),
                        WindowCodec,
                    )
                    .await
                }
            }
        } else {
            match method {
                ExternalQueryMethod::HistoricalBars => client.historical_bars(request).await,
                ExternalQueryMethod::OutcomeDailyBars => client.outcome_daily_bars(request).await,
                ExternalQueryMethod::MoneyFlows => client.money_flows(request).await,
                ExternalQueryMethod::BoardFlows => client.board_flows(request).await,
                ExternalQueryMethod::FuturesDelivery => client.futures_delivery(request).await,
                ExternalQueryMethod::SecurityMetadata => client.security_metadata(request).await,
                ExternalQueryMethod::MarketAnnouncements => {
                    client.market_announcements(request).await
                }
                ExternalQueryMethod::Announcements => client.announcements(request).await,
                ExternalQueryMethod::GlobalNews => client.global_news(request).await,
                ExternalQueryMethod::InstrumentNews => client.instrument_news(request).await,
                ExternalQueryMethod::CurrentAuctionObservations => {
                    client.current_auction_observations(request).await
                }
                ExternalQueryMethod::EconomicReleaseObservations => {
                    client.economic_release_observations(request).await
                }
                ExternalQueryMethod::EconomicReleaseSchedule => {
                    client.economic_release_schedule(request).await
                }
                ExternalQueryMethod::QualifiedTradingFacts => {
                    client.qualified_trading_facts(request).await
                }
                ExternalQueryMethod::RealtimeQuotes => client.realtime_quotes(request).await,
                ExternalQueryMethod::OrderBooks => client.order_books(request).await,
                ExternalQueryMethod::BoardDirectory => client.board_directory(request).await,
                ExternalQueryMethod::BoardMemberships => client.board_memberships(request).await,
                ExternalQueryMethod::BoardConstituents => client.board_constituents(request).await,
                ExternalQueryMethod::FinancialStatements => {
                    client.financial_statements(request).await
                }
                ExternalQueryMethod::MinuteData => client.minute_data(request).await,
                ExternalQueryMethod::FundFlowSeries => client.fund_flow_series(request).await,
            }
        };
        let bind = |mut evidence: ExternalWireEvidenceV1| {
            evidence.client_descriptor_sha256 = descriptor.to_owned();
            evidence
        };
        match response {
            Err(status) => ExternalQueryCall::UnaryStatus {
                status,
                evidence: bind(capture.observed()),
            },
            Ok(response) => match capture.evidence() {
                Ok(evidence) => {
                    let evidence = bind(evidence);
                    let _ = response;
                    match super::external_decoder::ExternalDecoder::for_descriptor(descriptor)
                        .and_then(|decoder| {
                            decoder.query(
                                evidence
                                    .payload()
                                    .ok_or_else(|| wire_error("external_response_wire_invalid"))?,
                            )
                        }) {
                        Ok(message) => ExternalQueryCall::Response { message, evidence },
                        Err(error) => ExternalQueryCall::LocalWireFailure { error, evidence },
                    }
                }
                Err((error, evidence)) => ExternalQueryCall::LocalWireFailure {
                    error,
                    evidence: bind(evidence),
                },
            },
        }
    }
}

#[derive(Clone)]
struct CapturedExternalChannel(Channel);

#[derive(Debug)]
enum CapturedExternalChannelError {
    Transport(tonic::transport::Error),
    Binding,
}

impl std::fmt::Display for CapturedExternalChannelError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => write!(formatter, "{error}"),
            Self::Binding => formatter.write_str("external query transport binding mismatch"),
        }
    }
}

impl std::error::Error for CapturedExternalChannelError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error),
            Self::Binding => None,
        }
    }
}

impl Service<http::Request<Body>> for CapturedExternalChannel {
    type Response = http::Response<Body>;
    type Error = CapturedExternalChannelError;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send + 'static>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.0
            .poll_ready(cx)
            .map(|result| result.map_err(CapturedExternalChannelError::Transport))
    }

    fn call(&mut self, mut request: http::Request<Body>) -> Self::Future {
        let capture = request.extensions_mut().remove::<CaptureHandle>();
        let Some(capture) = capture else {
            return Box::pin(async { Err(CapturedExternalChannelError::Binding) });
        };
        if !capture.method.matches_binding(
            request.uri().path(),
            request.extensions().get::<tonic::GrpcMethod<'static>>(),
        ) {
            return Box::pin(async { Err(CapturedExternalChannelError::Binding) });
        }
        let future = self.0.call(request);
        Box::pin(async move {
            let response = future
                .await
                .map_err(CapturedExternalChannelError::Transport)?;
            let (parts, body) = response.into_parts();
            Ok(http::Response::from_parts(
                parts,
                Body::new(CapturedBody { body, capture }),
            ))
        })
    }
}

#[derive(Clone)]
struct CaptureHandle {
    state: Arc<Mutex<CaptureState>>,
    method: ExternalQueryMethod,
    limit: ExternalQueryLimit,
}

#[derive(Default)]
struct CaptureState {
    bytes: Vec<u8>,
    observed: usize,
    overflow: bool,
    ended: bool,
}

impl CaptureHandle {
    fn new(method: ExternalQueryMethod) -> Self {
        Self::with_limit(method, ExternalQueryLimit::Existing)
    }
    fn with_limit(method: ExternalQueryMethod, limit: ExternalQueryLimit) -> Self {
        Self {
            state: Arc::new(Mutex::new(CaptureState::default())),
            method,
            limit,
        }
    }

    /// Body material exactly as captured, without judging whether it is a
    /// usable response.
    fn observed(&self) -> ExternalWireEvidenceV1 {
        let state = self.state.lock().expect("external capture mutex poisoned");
        let material = if state.overflow {
            ExternalWireMaterialV1::Overflow {
                framed_body_limit_bytes: self.limit.bytes() + 5,
                observed_framed_body_bytes_at_least: state.observed,
            }
        } else if !state.ended || state.bytes.is_empty() {
            ExternalWireMaterialV1::Missing {
                framed_body_limit_bytes: self.limit.bytes() + 5,
            }
        } else {
            match parse_uncompressed_unary_frame_limit(&state.bytes, self.limit.bytes()) {
                Ok(payload) => ExternalWireMaterialV1::Payload {
                    protobuf_payload: payload.to_vec(),
                    payload_sha256: hex::encode(Sha256::digest(payload)),
                    decode_limit_bytes: self.limit.bytes(),
                },
                Err(failure) => ExternalWireMaterialV1::InvalidFrame {
                    failure,
                    grpc_body_bytes: state.bytes.clone(),
                    body_sha256: hex::encode(Sha256::digest(&state.bytes)),
                    framed_body_limit_bytes: self.limit.bytes() + 5,
                },
            }
        };
        ExternalWireEvidenceV1::new(self.method, material)
    }

    fn evidence(&self) -> Result<ExternalWireEvidenceV1, (GrpcError, ExternalWireEvidenceV1)> {
        let evidence = self.observed();
        match &evidence.evidence {
            ExternalWireMaterialV1::Payload { .. } => match evidence.validate_bound_limit(
                self.method,
                compiled_descriptor_sha256() == EXTERNAL_V1_CLIENT_DESCRIPTOR_SHA256,
                self.limit,
            ) {
                Ok(()) => Ok(evidence),
                Err(error) => Err((error, evidence)),
            },
            _ => Err((wire_error("external_response_wire_invalid"), evidence)),
        }
    }
}

struct CapturedBody {
    body: Body,
    capture: CaptureHandle,
}

impl http_body::Body for CapturedBody {
    type Data = Bytes;
    type Error = tonic::Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let result = Pin::new(&mut self.body).poll_frame(cx);
        match &result {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    let mut state = self
                        .capture
                        .state
                        .lock()
                        .expect("external capture mutex poisoned");
                    state.observed = state.observed.saturating_add(data.len());
                    if state.observed <= self.capture.limit.bytes() + 5 {
                        state.bytes.extend_from_slice(data);
                    } else {
                        state.overflow = true;
                        state.bytes.clear();
                    }
                }
                if frame.is_trailers() || self.body.is_end_stream() {
                    self.capture
                        .state
                        .lock()
                        .expect("external capture mutex poisoned")
                        .ended = true;
                }
            }
            Poll::Ready(None) => {
                self.capture
                    .state
                    .lock()
                    .expect("external capture mutex poisoned")
                    .ended = true;
            }
            _ => {}
        }
        result
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
}

fn parse_uncompressed_unary_frame(bytes: &[u8]) -> Result<&[u8], ExternalFrameFailureV1> {
    parse_uncompressed_unary_frame_limit(bytes, EXTERNAL_QUERY_DECODE_LIMIT_BYTES)
}
fn parse_uncompressed_unary_frame_limit(
    bytes: &[u8],
    limit: usize,
) -> Result<&[u8], ExternalFrameFailureV1> {
    if bytes.len() < 5 {
        return Err(ExternalFrameFailureV1::HeaderTruncated);
    }
    if bytes[0] != 0 {
        return Err(ExternalFrameFailureV1::CompressionUnsupported);
    }
    let declared = u32::from_be_bytes(bytes[1..5].try_into().expect("five-byte header")) as usize;
    if declared > limit {
        return Err(ExternalFrameFailureV1::PayloadLengthExceedsLimit);
    }
    let expected = declared + 5;
    if bytes.len() < expected {
        return Err(ExternalFrameFailureV1::PayloadTruncated);
    }
    if bytes.len() > expected {
        return Err(ExternalFrameFailureV1::TrailingData);
    }
    Ok(&bytes[5..])
}

pub(crate) fn wire_error(code: &str) -> GrpcError {
    GrpcError::FailedPrecondition {
        details: Box::new(ErrorDetail {
            code: code.to_owned(),
            reason_code: Some(code.to_owned()),
            retryable: Some(false),
            ..ErrorDetail::default()
        }),
    }
}

pub(crate) fn compiled_descriptor_sha256() -> String {
    hex::encode(Sha256::digest(
        crate::grpc_client::external_pb::FILE_DESCRIPTOR_SET,
    ))
}

pub(crate) fn admit_external_payload(payload: &[u8]) -> Result<(), GrpcError> {
    let mut remaining = payload;
    while remaining.has_remaining() {
        let (field, wire) =
            decode_key(&mut remaining).map_err(|_| wire_error("external_response_wire_invalid"))?;
        if field == 11 {
            if wire != WireType::LengthDelimited {
                return Err(wire_error("external_response_wire_invalid"));
            }
            let length = decode_varint(&mut remaining)
                .ok()
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| wire_error("external_response_wire_invalid"))?;
            if length > remaining.remaining() {
                return Err(wire_error("external_response_wire_invalid"));
            }
            if length != 0 {
                return Err(wire_error("external_source_field_conflict"));
            }
            remaining.advance(length);
            continue;
        }
        skip_field(wire, field, &mut remaining, DecodeContext::default())
            .map_err(|_| wire_error("external_response_wire_invalid"))?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "external_query_transport_tests.rs"]
mod tests;

/// WG07 checks protobuf scalar and canonical JSON limits before Prost creates
/// owned strings/vectors. The old generated codec and its wire bytes are unchanged.
struct WindowCodec;
struct WindowDecoder;
impl tonic::codec::Codec for WindowCodec {
    type Encode = QueryRequest;
    type Decode = QueryResponse;
    type Encoder = tonic_prost::ProstEncoder<QueryRequest>;
    type Decoder = WindowDecoder;
    fn encoder(&mut self) -> Self::Encoder {
        tonic_prost::ProstEncoder::new(tonic::codec::BufferSettings::default())
    }
    fn decoder(&mut self) -> Self::Decoder {
        WindowDecoder
    }
}
impl tonic::codec::Decoder for WindowDecoder {
    type Item = QueryResponse;
    type Error = tonic::Status;
    fn decode(
        &mut self,
        buf: &mut tonic::codec::DecodeBuf<'_>,
    ) -> Result<Option<QueryResponse>, tonic::Status> {
        use prost::Message;
        let remaining = buf.remaining();
        if remaining > 8 * 1024 * 1024 || buf.chunk().len() != remaining {
            return Err(tonic::Status::resource_exhausted("WG07 decode buffer"));
        }
        preflight_window_response(buf.chunk())
            .map_err(|_| tonic::Status::resource_exhausted("WG07 response resource limit"))?;
        QueryResponse::decode(buf)
            .map(Some)
            .map_err(|_| tonic::Status::data_loss("WG07 protobuf"))
    }
}
/// Closed WG07 stored-proof messages; this does not select an RPC or decoder.
#[derive(Clone, Copy)]
pub(crate) enum WindowStoredMessage {
    QueryRequest,
    HealthResponse,
    CapabilitiesResponse,
}
#[derive(Clone, Copy)]
enum StoredShape {
    Request,
    Context,
    Payload,
    Health,
    BuildIdentity,
    Observability,
    Capabilities,
    Capability,
}
#[derive(Clone, Copy)]
enum StoredField {
    Number,
    Scalar,
    Message(StoredShape),
    Json,
    Unknown,
}
impl StoredShape {
    fn field(self, tag: u32) -> StoredField {
        use StoredField::*;
        use StoredShape::*;
        // Current and the two explicitly archived decoder layouts share these
        // field numbers. Descriptor/canonical acceptance remains decoder-owned.
        match (self, tag) {
            (Request, 1) => Message(Context),
            (Request, 2) => Scalar,
            (Request, 3) => Message(Payload),
            (Request, 4) | (Context, 1) | (Payload, 2) => Number,
            (Context, 2) | (Payload, 1 | 3) => Scalar,
            (Payload, 4) => Json,
            (Health, 1 | 4) => Scalar,
            (Health, 2 | 3) => Number,
            (Health, 5) => Message(Observability),
            (Health, 6) => Message(BuildIdentity),
            (BuildIdentity, 1..=5) => Scalar,
            (Observability, 1..=15) => Number,
            (Capabilities, 1) => Scalar,
            (Capabilities, 2) => Message(Capability),
            (Capability, 1..=3 | 7) => Number,
            (Capability, 4..=6) => Scalar,
            _ => Unknown,
        }
    }
}
/// Borrowed resource checks before the existing canonical owned decoders.
/// Known nesting is finite; capability count is constrained only by byte budget.
pub(crate) fn preflight_window_stored(
    message: WindowStoredMessage,
    bytes: &[u8],
) -> Result<(), GrpcError> {
    use crate::data_gateway::ordinary_daily_change_window_contract::{MIB, PROOF_LIMIT};
    let (shape, limit) = match message {
        WindowStoredMessage::QueryRequest => (StoredShape::Request, MIB),
        WindowStoredMessage::HealthResponse => (StoredShape::Health, PROOF_LIMIT),
        WindowStoredMessage::CapabilitiesResponse => (StoredShape::Capabilities, PROOF_LIMIT),
    };
    if bytes.len() > limit {
        return Err(wire_error("ordinary_window_stored_message_limit"));
    }
    preflight_stored_fields(shape, bytes)
}
fn preflight_stored_fields(shape: StoredShape, mut bytes: &[u8]) -> Result<(), GrpcError> {
    while !bytes.is_empty() {
        let (tag, wire) =
            decode_key(&mut bytes).map_err(|_| wire_error("ordinary_window_stored_wire"))?;
        let field = shape.field(tag);
        match field {
            StoredField::Number if wire != WireType::Varint => {
                return Err(wire_error("ordinary_window_stored_numeric_wire"));
            }
            StoredField::Scalar | StoredField::Message(_) | StoredField::Json
                if wire != WireType::LengthDelimited =>
            {
                return Err(wire_error("ordinary_window_stored_length_wire"));
            }
            _ => {}
        }
        if wire != WireType::LengthDelimited {
            skip_field(wire, tag, &mut bytes, DecodeContext::default())
                .map_err(|_| wire_error("ordinary_window_stored_wire"))?;
            continue;
        }
        let len = usize::try_from(
            decode_varint(&mut bytes).map_err(|_| wire_error("ordinary_window_stored_length"))?,
        )
        .map_err(|_| wire_error("ordinary_window_stored_length"))?;
        if len > bytes.len() {
            return Err(wire_error("ordinary_window_stored_truncated"));
        }
        let value = &bytes[..len];
        bytes = &bytes[len..];
        match field {
            StoredField::Message(child) => preflight_stored_fields(child, value)?,
            StoredField::Json => {
                use crate::data_gateway::ordinary_daily_change_window_contract as contract;
                contract::preflight_request(value)
                    .map_err(|_| wire_error("ordinary_window_stored_request_json"))?;
            }
            _ if value.len() > 16 * 1024 => {
                // Unknown length fields include the additive TEST_CODE B127
                // string. A future large bytes field needs explicit map review.
                return Err(wire_error("ordinary_window_stored_scalar_limit"));
            }
            _ => {}
        }
    }
    Ok(())
}

/// The closed WG07 response budget, shared by live transport and recorded proof replay.
pub(crate) fn preflight_window_response(bytes: &[u8]) -> Result<(), GrpcError> {
    if bytes.len() > 8 * 1024 * 1024 {
        return Err(wire_error("ordinary_window_response_limit"));
    }
    preflight_window_protobuf(bytes, false)
}
fn preflight_window_protobuf(mut bytes: &[u8], record: bool) -> Result<(), GrpcError> {
    let mut records = 0;
    while !bytes.is_empty() {
        let (tag, wire) =
            decode_key(&mut bytes).map_err(|_| wire_error("ordinary_window_protobuf"))?;
        if wire == WireType::LengthDelimited {
            let len = usize::try_from(
                decode_varint(&mut bytes).map_err(|_| wire_error("ordinary_window_protobuf"))?,
            )
            .map_err(|_| wire_error("ordinary_window_protobuf"))?;
            if len > bytes.len() {
                return Err(wire_error("ordinary_window_protobuf"));
            }
            let value = &bytes[..len];
            bytes = &bytes[len..];
            if !record && tag == 9 {
                records += 1;
                if records > 1 {
                    return Err(wire_error("ordinary_window_record_count"));
                }
                preflight_window_protobuf(value, true)?;
            } else if record && tag == 4 {
                crate::data_gateway::ordinary_daily_change_window_contract::preflight(
                    value,
                    8 * 1024 * 1024,
                )
                .map_err(|_| wire_error("ordinary_window_json_limit"))?;
            } else if len > 16 * 1024 {
                return Err(wire_error("ordinary_window_scalar_limit"));
            }
        } else {
            skip_field(wire, tag, &mut bytes, DecodeContext::default())
                .map_err(|_| wire_error("ordinary_window_protobuf"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod window_limit_tests {
    use super::*;
    #[test]
    fn wg07_closed_eight_mib_limit_preserves_old_wire_bytes_and_default() {
        let old = ExternalWireEvidenceV1::new(
            ExternalQueryMethod::HistoricalBars,
            ExternalWireMaterialV1::Missing {
                framed_body_limit_bytes: 4194309,
            },
        );
        assert_eq!(
            serde_json::to_string(&old).unwrap(),
            r#"{"material":"external-unary-response-evidence-v1","profile":"ExternalV1","method":"OPERATION_HISTORICAL_BARS","client_descriptor_sha256":"ed5373a5a75b96c48281aea809e1fa58079b7241fce7abca30d8887253d892af","evidence":{"Missing":{"framed_body_limit_bytes":4194309}}}"#
        );
        assert!(old.validate(ExternalQueryMethod::HistoricalBars).is_ok());
        assert!(old
            .validate_window(EXTERNAL_V1_CLIENT_DESCRIPTOR_SHA256)
            .is_err());
        let window = ExternalWireEvidenceV1::new(
            ExternalQueryMethod::HistoricalBars,
            ExternalWireMaterialV1::Missing {
                framed_body_limit_bytes: 8388613,
            },
        );
        assert!(window
            .validate_window(EXTERNAL_V1_CLIENT_DESCRIPTOR_SHA256)
            .is_ok());
        assert!(window
            .validate(ExternalQueryMethod::HistoricalBars)
            .is_err());
        let n = EXTERNAL_QUERY_DECODE_LIMIT_BYTES + 1;
        let mut frame = vec![0];
        frame.extend_from_slice(&(n as u32).to_be_bytes());
        frame.resize(n + 5, 0);
        assert!(parse_uncompressed_unary_frame(&frame).is_err());
        assert_eq!(
            parse_uncompressed_unary_frame_limit(&frame, 8 * 1024 * 1024)
                .unwrap()
                .len(),
            n
        );
    }
    #[test]
    fn wg07_protobuf_preflight_rejects_large_scalars_before_owned_decode() {
        use prost::Message;
        let response = QueryResponse {
            request_id: "x".repeat(16385),
            ..Default::default()
        };
        assert!(preflight_window_protobuf(&response.encode_to_vec(), false).is_err());
        let record = crate::grpc_client::external_pb::magic::market::v1::CanonicalPayload {
            schema: "x".into(),
            schema_version: 1,
            content_type: "application/json; charset=utf-8".into(),
            data: format!("{{\"sessions\":[{}]}}", vec!["{}"; 261].join(",")).into_bytes(),
        };
        let response = QueryResponse {
            records: vec![record],
            ..Default::default()
        };
        assert!(preflight_window_protobuf(&response.encode_to_vec(), false).is_err());
    }
}

#[cfg(test)]
mod stored_window_limit_tests {
    use super::*;
    use crate::grpc_client::external_pb::magic::market::v1::{
        BuildIdentity, CanonicalPayload, CapabilitiesResponse, Capability, HealthResponse,
        RequestContext,
    };
    use prost::Message;

    #[test]
    fn wg07_review_fix2_stored_scalar_limits_allow_large_nested_messages_and_capability_lists() {
        for length in [16384, 16385] {
            let text = "x".repeat(length);
            let health = HealthResponse {
                request_id: text.clone(),
                build_identity: Some(BuildIdentity {
                    service_version: text.clone(),
                    source_revision: text.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            assert!(health.encoded_len() > 16384);
            assert_eq!(
                preflight_window_stored(
                    WindowStoredMessage::HealthResponse,
                    &health.encode_to_vec()
                )
                .is_ok(),
                length == 16384
            );
            let request = QueryRequest {
                context: Some(RequestContext {
                    protocol_version: 1,
                    request_id: text.clone(),
                }),
                payload: Some(CanonicalPayload {
                    schema: text.clone(),
                    content_type: text.clone(),
                    data: b"{}".to_vec(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            assert!(request.encoded_len() > 16384);
            assert_eq!(
                preflight_window_stored(
                    WindowStoredMessage::QueryRequest,
                    &request.encode_to_vec()
                )
                .is_ok(),
                length == 16384
            );
            let caps = CapabilitiesResponse {
                request_id: text.clone(),
                capabilities: vec![Capability {
                    provider: text.clone(),
                    exact_scope: text,
                    ..Default::default()
                }],
            };
            assert_eq!(
                preflight_window_stored(
                    WindowStoredMessage::CapabilitiesResponse,
                    &caps.encode_to_vec()
                )
                .is_ok(),
                length == 16384
            );
        }
        let caps = CapabilitiesResponse {
            request_id: "TEST_CODE".into(),
            capabilities: vec![
                Capability {
                    provider: "TEST_CODE_provider".into(),
                    ..Default::default()
                };
                1025
            ],
        };
        assert!(caps.encoded_len() > 16384);
        assert!(preflight_window_stored(
            WindowStoredMessage::CapabilitiesResponse,
            &caps.encode_to_vec()
        )
        .is_ok());
    }

    #[test]
    fn wg07_review_fix2_stored_wire_and_request_json_limits_precede_owned_copy() {
        // Health.live is varint, not a length field; Health.request_id is a
        // string, not a varint. A declared string longer than remaining bytes
        // must also fail without allocating its claimed length.
        for raw in [
            &[0x12, 0x00][..],
            &[0x08, 0x01][..],
            &[0x0a, 0x03, b'x'][..],
        ] {
            assert!(preflight_window_stored(WindowStoredMessage::HealthResponse, raw).is_err());
        }
        let request = QueryRequest {
            payload: Some(CanonicalPayload {
                data: format!("{{\"short\":\"{}\"}}", "x".repeat(16385)).into_bytes(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(preflight_window_stored(
            WindowStoredMessage::QueryRequest,
            &request.encode_to_vec()
        )
        .is_err());
        assert!(preflight_window_stored(
            WindowStoredMessage::QueryRequest,
            &vec![0; 1024 * 1024 + 1]
        )
        .is_err());
        assert!(preflight_window_stored(
            WindowStoredMessage::HealthResponse,
            &vec![0; 8 * 1024 * 1024 + 1]
        )
        .is_err());
        // Additive test release B's127 string is covered by the conservative
        // unknown-length fallback without authorizing any descriptor here.
        for length in [16384usize, 16385] {
            let mut raw = vec![0xfa, 0x07];
            prost::encoding::encode_varint(length as u64, &mut raw);
            raw.extend(std::iter::repeat_n(b'x', length));
            assert_eq!(
                preflight_window_stored(WindowStoredMessage::HealthResponse, &raw).is_ok(),
                length == 16384
            );
        }
    }

    #[test]
    fn windows_tdx_board_methods_keep_their_native_rpc_paths() {
        use crate::grpc_client::external_pb::magic::market::v1::Operation;
        for (op, name) in [
            (Operation::BoardDirectory, "BoardDirectory"),
            (Operation::BoardMemberships, "BoardMemberships"),
            (Operation::BoardConstituents, "BoardConstituents"),
        ] {
            let method = ExternalQueryMethod::from_external_operation(op).unwrap();
            assert_eq!(method.generated_method(), name);
            assert_eq!(
                method.path(),
                format!("/magic.market.v1.MarketDataService/{name}")
            );
        }
    }

    #[test]
    fn board_constituents_routes_over_external_v1() {
        // Regression guard for the 2026-10-21 failure: an op missing from this
        // table is rejected locally as Unimplemented { details: 全空 }, which the
        // gateway surfaces as reason_code=external_query_rejected, provider=None
        // — indistinguishable from a server rejection unless the table is tested.
        use crate::grpc_client::pb::magic::market::v1::Operation as LocalOperation;
        let method = ExternalQueryMethod::from_local_operation(LocalOperation::BoardConstituents)
            .expect("BoardConstituents must route over ExternalV1");
        assert_eq!(
            method.path(),
            "/magic.market.v1.MarketDataService/BoardConstituents"
        );
        assert_eq!(method.generated_method(), "BoardConstituents");
    }
}
