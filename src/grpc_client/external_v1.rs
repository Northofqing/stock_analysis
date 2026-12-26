//! Closed ExternalV1 request-contract adapter (BR-238).
//!
//! The client bundle delivered on 2026-08-17 is not a complete wire contract.
//! This module therefore admits only operations whose request schema and JSON
//! shape are explicitly delivered and fixture-proven. Local Rust domain types
//! are never used to guess an upstream payload.

use crate::grpc_client::external_pb::magic::market::v1::{
    CanonicalPayload, Operation as ExternalOperation, QueryRequest, RequestContext,
};
use crate::grpc_client::pb::magic::market::v1::Operation;
use crate::market_domain::{AssetClass, InstrumentId};
use chrono::{DateTime, FixedOffset, NaiveDate};
use serde_json::{Map, Value};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ExternalContractError {
    #[error("external-v1 operation contract was not delivered")]
    UndeliveredOperation,
    #[error("external-v1 request parameters are invalid")]
    InvalidParameters,
    #[error("external-v1 request serialization failed")]
    Serialize,
}

/// Closed request type used only by the exact-date External HistoricalBars
/// reader. The Gateway fixes its limit from the verified trading-date vector.
pub(crate) struct ExternalHistoricalBarsQuery(QueryRequest);

/// The delivered Tdx contract is a bounded tail, with no date selectors.
pub(crate) struct ExternalMinute15TailQuery(QueryRequest);

impl ExternalMinute15TailQuery {
    pub(crate) fn wire_bytes(&self) -> Vec<u8> {
        prost::Message::encode_to_vec(&self.0)
    }
    pub(crate) fn into_request(self) -> QueryRequest {
        self.0
    }
}

pub(crate) fn build_external_minute15_tail_request(
    instrument: &InstrumentId,
    limit: u32,
) -> Result<ExternalMinute15TailQuery, ExternalContractError> {
    if instrument.asset_class() != AssetClass::Equity
        || !matches!(
            instrument.exchange(),
            crate::market_domain::Exchange::Shanghai | crate::market_domain::Exchange::Shenzhen
        )
        || instrument.code().len() != 6
        || !instrument.code().bytes().all(|byte| byte.is_ascii_digit())
        || !(1..=800).contains(&limit)
    {
        return Err(ExternalContractError::InvalidParameters);
    }
    assemble_request("magic.market.historical_bars.request", 1, "Tdx".to_owned(),
        serde_json::json!({"instrument":instrument,"interval":"Minute15","start":null,"end":null,"limit":limit}))
        .map(ExternalMinute15TailQuery)
}

impl ExternalHistoricalBarsQuery {
    pub(crate) fn wire_bytes(&self) -> Vec<u8> {
        prost::Message::encode_to_vec(&self.0)
    }

    pub(crate) fn into_request(self) -> QueryRequest {
        self.0
    }
}

pub(crate) fn build_external_historical_bars_query_request(
    instrument: &InstrumentId,
    start: NaiveDate,
    end: NaiveDate,
    limit: u32,
) -> Result<ExternalHistoricalBarsQuery, ExternalContractError> {
    if instrument.asset_class() != AssetClass::Equity
        || (instrument.exchange() == crate::market_domain::Exchange::Beijing)
            != instrument.code().starts_with("92")
        || instrument.code().len() != 6
        || !instrument.code().bytes().all(|byte| byte.is_ascii_digit())
        || start > end
        || limit == 0
    {
        return Err(ExternalContractError::InvalidParameters);
    }
    assemble_request(
        "magic.market.historical_bars.request",
        1,
        "HithinkFinance".to_owned(),
        serde_json::json!({
            "instrument":instrument,
            "interval":"Day",
            "start":start.to_string(),
            "end":end.to_string(),
            "limit":limit
        }),
    )
    .map(ExternalHistoricalBarsQuery)
}

/// Windows 端的日线文件只能显式请求。单日补缺与五日复盘分别绑定不同 RPC。
#[derive(Clone, Copy)]
pub(crate) enum FileDailyRead {
    Day,
    Outcome,
}

impl FileDailyRead {
    pub(crate) fn request(
        self,
        id: &InstrumentId,
        day: NaiveDate,
    ) -> Result<(ExternalOperation, QueryRequest), ExternalContractError> {
        let (operation, schema, data) = match self {
            Self::Day => (
                ExternalOperation::HistoricalBars,
                "magic.market.historical_bars.request",
                serde_json::json!({"instrument":id,"interval":"Day","start":day,"end":day,"limit":1}),
            ),
            Self::Outcome => (
                ExternalOperation::OutcomeDailyBars,
                "magic.market.outcome_daily_bars.request",
                serde_json::json!({"instrument":id,"through":day,"limit":5,"outcome_due_at":format!("{day}T15:35:00+08:00")}),
            ),
        };
        Ok((operation, assemble_request(schema, 2, "Tdx".into(), data)?))
    }
}

/// Flow-only ExternalV1 entry point. The two profile catalogs are kept
/// distinct even though their request JSON happens to have the same shape.
pub fn build_external_flow_query_request(
    operation: ExternalOperation,
    params: Value,
) -> Result<QueryRequest, ExternalContractError> {
    let local_shape = match operation {
        ExternalOperation::MoneyFlows => Operation::MoneyFlows,
        ExternalOperation::BoardFlows => Operation::BoardFlows,
        _ => return Err(ExternalContractError::UndeliveredOperation),
    };
    build_external_query_request(local_shape, params)
}

pub fn build_external_query_request(
    operation: Operation,
    params: Value,
) -> Result<QueryRequest, ExternalContractError> {
    let (schema, schema_version, preferred_provider, data) = match operation {
        Operation::MoneyFlows => {
            ensure_only_keys(&params, &["instruments"])?;
            let instruments = required_instruments(&params)?;
            if instruments.len() != 1
                || !matches!(
                    instruments[0].get("exchange").and_then(Value::as_str),
                    Some("Shanghai" | "Shenzhen")
                )
            {
                return Err(ExternalContractError::InvalidParameters);
            }
            (
                "magic.market.money_flows.request",
                1,
                "Eastmoney".to_owned(),
                serde_json::json!({"instruments": instruments}),
            )
        }
        Operation::BoardFlows => {
            ensure_only_keys(&params, &["category", "interval", "limit", "trading_date"])?;
            let version = if let Some(raw) = params.get("trading_date") {
                let date = parse_iso_date(raw)?;
                if *raw != date.to_string() || params["interval"] != "Day1" {
                    return Err(ExternalContractError::InvalidParameters);
                }
                2
            } else {
                1
            };
            // 指定交易日的 v2 与实时 v1 使用相同的响应记录，但请求范围不同。
            let max = match (
                version,
                params["category"].as_str(),
                params["interval"].as_str(),
            ) {
                (2, Some("Concept"), _) => 500,
                (2, Some("Industry"), _) => 200,
                (1, Some("Industry" | "Concept" | "Region"), Some("Day1" | "Day5" | "Day10")) => {
                    200
                }
                _ => return Err(ExternalContractError::InvalidParameters),
            };
            if !params["limit"]
                .as_u64()
                .is_some_and(|n| (1..=max).contains(&n))
            {
                return Err(ExternalContractError::InvalidParameters);
            }
            (
                "magic.market.board_flows.request",
                version,
                "Eastmoney".to_owned(),
                params,
            )
        }
        Operation::SecurityMetadata => {
            ensure_only_keys(&params, &["instruments"])?;
            let instruments = required_instruments(&params)?;
            (
                "magic.market.security_metadata.request",
                1,
                String::new(),
                serde_json::json!({"instruments": instruments}),
            )
        }
        Operation::MarketAnnouncements => {
            ensure_only_keys(&params, &["start", "end", "limit"])?;
            let start = parse_iso_date(
                params
                    .get("start")
                    .ok_or(ExternalContractError::InvalidParameters)?,
            )?;
            let end = parse_iso_date(
                params
                    .get("end")
                    .ok_or(ExternalContractError::InvalidParameters)?,
            )?;
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .filter(|limit| (1..=300).contains(limit))
                .ok_or(ExternalContractError::InvalidParameters)?;
            if start > end {
                return Err(ExternalContractError::InvalidParameters);
            }
            (
                "magic.market.market_announcements.request",
                1,
                String::new(),
                serde_json::json!({"start": start.to_string(), "end": end.to_string(), "limit": limit}),
            )
        }
        Operation::GlobalNews => {
            ensure_only_keys(&params, &["provider", "limit"])?;
            let provider = params
                .get("provider")
                .and_then(Value::as_str)
                .filter(|provider| {
                    matches!(
                        *provider,
                        "Eastmoney" | "Cailianpress" | "Jin10" | "ThePaper"
                    )
                })
                .ok_or(ExternalContractError::InvalidParameters)?;
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .filter(|limit| (1..=20).contains(limit))
                .ok_or(ExternalContractError::InvalidParameters)?;
            (
                "magic.market.global_news.request",
                2,
                provider.to_owned(),
                serde_json::json!({"limit": limit}),
            )
        }
        Operation::Announcements => {
            ensure_only_keys(&params, &["instrument", "start", "end", "limit"])?;
            let instrument = required_instrument(&params)?;
            let start = parse_iso_date(
                params
                    .get("start")
                    .ok_or(ExternalContractError::InvalidParameters)?,
            )?;
            let end = parse_iso_date(
                params
                    .get("end")
                    .ok_or(ExternalContractError::InvalidParameters)?,
            )?;
            if start > end {
                return Err(ExternalContractError::InvalidParameters);
            }
            let limit = params.get("limit").map_or(Ok(300_u64), |value| {
                value
                    .as_u64()
                    .filter(|limit| (1..=300).contains(limit))
                    .ok_or(ExternalContractError::InvalidParameters)
            })?;
            (
                "magic.market.announcements.request",
                1,
                String::new(),
                serde_json::json!({
                    "instrument": instrument,
                    "start": start.to_string(),
                    "end": end.to_string(),
                    "limit": limit,
                }),
            )
        }
        Operation::FinancialStatements => {
            ensure_only_keys(&params, &["instruments", "kind"])?;
            let instruments = required_instruments(&params)?;
            if instruments.len() > 10 {
                return Err(ExternalContractError::InvalidParameters);
            }
            let kind = params
                .get("kind")
                .and_then(Value::as_str)
                .filter(|kind| matches!(*kind, "Balance" | "Income" | "CashFlow"))
                .ok_or(ExternalContractError::InvalidParameters)?;
            (
                "magic.market.financial_statements.request",
                2,
                String::new(),
                serde_json::json!({
                    "instruments": instruments,
                    "kind": kind,
                }),
            )
        }
        Operation::InstrumentNews => {
            ensure_only_keys(
                &params,
                &["instrument", "start", "end", "limit", "captured_through"],
            )?;
            let instrument = required_instrument(&params)?;
            let captured_through = params
                .get("captured_through")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .ok_or(ExternalContractError::InvalidParameters)?;
            let captured_at = DateTime::parse_from_rfc3339(captured_through)
                .map_err(|_| ExternalContractError::InvalidParameters)?;
            let shanghai = FixedOffset::east_opt(8 * 60 * 60)
                .ok_or(ExternalContractError::InvalidParameters)?;
            let captured_date = captured_at.with_timezone(&shanghai).date_naive();
            let limit = params.get("limit").map_or(Ok(100_u64), |value| {
                value
                    .as_u64()
                    .filter(|limit| (1..=10_000).contains(limit))
                    .ok_or(ExternalContractError::InvalidParameters)
            })?;
            let mut request = Map::new();
            request.insert("instrument".to_string(), instrument);
            request.insert("limit".to_string(), Value::from(limit));
            match (params.get("start"), params.get("end")) {
                (None, None) => {}
                (Some(start), Some(end)) => {
                    let start = parse_iso_date(start)?;
                    let end = parse_iso_date(end)?;
                    if start > end {
                        return Err(ExternalContractError::InvalidParameters);
                    }
                    if end != captured_date {
                        return Err(ExternalContractError::InvalidParameters);
                    }
                    request.insert("start".to_string(), Value::from(start.to_string()));
                    request.insert("end".to_string(), Value::from(end.to_string()));
                }
                _ => return Err(ExternalContractError::InvalidParameters),
            }
            request.insert(
                "captured_through".to_string(),
                Value::from(captured_through),
            );
            (
                "magic.market.instrument_news.request",
                2,
                String::new(),
                Value::Object(request),
            )
        }
        Operation::BoardConstituents => {
            // The default TDX arm rejects BK#### codes, so the provider is part
            // of the delivered request contract here and is passed through to
            // the envelope field, never nested inside the payload.
            ensure_only_keys(&params, &["board_code", "limit", "preferred_provider"])?;
            let board_code = params
                .get("board_code")
                .and_then(Value::as_str)
                .and_then(canonical_board_code)
                .ok_or(ExternalContractError::InvalidParameters)?;
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .filter(|limit| (1..=4000).contains(limit))
                .ok_or(ExternalContractError::InvalidParameters)?;
            // Explicit when the caller supplies it; otherwise the envelope stays
            // empty and `GrpcMarketClient::query_with_provider` can pin the route.
            let preferred_provider = match params.get("preferred_provider") {
                Some(value) => value
                    .as_str()
                    .filter(|provider| matches!(*provider, "Eastmoney" | "Tdx"))
                    .ok_or(ExternalContractError::InvalidParameters)?
                    .to_owned(),
                None => String::new(),
            };
            (
                "magic.market.board_constituents.request",
                1,
                preferred_provider,
                serde_json::json!({"board_code": board_code, "limit": limit}),
            )
        }
        _ => return Err(ExternalContractError::UndeliveredOperation),
    };

    assemble_request(schema, schema_version, preferred_provider, data)
}

/// New External-only operations cannot be represented by LocalBridgeV1's
/// Operation enum: ordinal 61 names a different Local method.
pub fn build_external_native_query_request(
    operation: ExternalOperation,
    params: Value,
) -> Result<QueryRequest, ExternalContractError> {
    let (schema, schema_version, preferred_provider, data) = match operation {
        // ExternalV1 的三种 TDX 查询与本地桥的 codes 数组合同分开。
        ExternalOperation::BoardDirectory | ExternalOperation::BoardConstituents => {
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .filter(|n| (1..=10_000).contains(n))
                .ok_or(ExternalContractError::InvalidParameters)?;
            let (schema, data) = if operation == ExternalOperation::BoardDirectory {
                ensure_only_keys(&params, &["category", "limit"])?;
                let category = params
                    .get("category")
                    .and_then(Value::as_str)
                    .filter(|s| matches!(*s, "Industry" | "Concept"))
                    .ok_or(ExternalContractError::InvalidParameters)?;
                (
                    "magic.market.board_directory.request",
                    serde_json::json!({"category":category,"limit":limit}),
                )
            } else {
                ensure_only_keys(&params, &["board_code", "limit"])?;
                let code = params
                    .get("board_code")
                    .and_then(Value::as_str)
                    .filter(|s| {
                        s.strip_prefix("tdx:concept:")
                            .or_else(|| s.strip_prefix("tdx:industry:"))
                            .is_some_and(|name| !name.is_empty() && name.trim() == name)
                    })
                    .ok_or(ExternalContractError::InvalidParameters)?;
                (
                    "magic.market.board_constituents.request",
                    serde_json::json!({"board_code":code,"limit":limit}),
                )
            };
            (schema, 1, "Tdx".to_owned(), data)
        }
        ExternalOperation::BoardMemberships => {
            ensure_only_keys(&params, &["instruments"])?;
            let instruments = required_instruments(&params)?;
            if instruments.len() != 1 {
                return Err(ExternalContractError::InvalidParameters);
            }
            (
                "magic.market.board_memberships.request",
                1,
                "Tdx".to_owned(),
                serde_json::json!({"instruments":instruments}),
            )
        }
        ExternalOperation::FuturesDelivery => {
            ensure_only_keys(&params, &["year", "month"])?;
            let year = params
                .get("year")
                .and_then(Value::as_u64)
                .filter(|year| *year == 2026)
                .ok_or(ExternalContractError::InvalidParameters)?;
            let month = params
                .get("month")
                .and_then(Value::as_u64)
                .filter(|month| (1..=12).contains(month))
                .ok_or(ExternalContractError::InvalidParameters)?;
            (
                "magic.market.futures_delivery.request",
                2,
                "Cffex".to_owned(),
                serde_json::json!({"year": year, "month": month}),
            )
        }
        ExternalOperation::CurrentAuctionObservations => {
            ensure_only_keys(&params, &["instruments", "stage"])?;
            let instruments = required_instruments(&params)?;
            let stage = params
                .get("stage")
                .and_then(Value::as_str)
                .filter(|stage| matches!(*stage, "live" | "final"))
                .ok_or(ExternalContractError::InvalidParameters)?;
            (
                "magic.market.current_auction_observations.request",
                1,
                "HithinkFinance".to_owned(),
                serde_json::json!({"instruments": instruments, "stage": stage}),
            )
        }
        ExternalOperation::EconomicReleaseObservations => {
            ensure_only_keys(&params, &["limit", "country"])?;
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .filter(|limit| *limit > 0 && *limit <= u32::MAX as u64)
                .ok_or(ExternalContractError::InvalidParameters)?;
            let mut data = serde_json::json!({"limit": limit});
            if let Some(country) = params.get("country") {
                let country = country
                    .as_str()
                    .filter(|country| !country.is_empty())
                    .ok_or(ExternalContractError::InvalidParameters)?;
                data["country"] = Value::String(country.to_owned());
            }
            (
                "magic.market.economic_release_observations.request",
                1,
                "Jin10".to_owned(),
                data,
            )
        }
        ExternalOperation::EconomicReleaseSchedule => {
            ensure_only_keys(&params, &["start", "end", "limit"])?;
            let start = parse_iso_date(
                params
                    .get("start")
                    .ok_or(ExternalContractError::InvalidParameters)?,
            )?;
            let end = parse_iso_date(
                params
                    .get("end")
                    .ok_or(ExternalContractError::InvalidParameters)?,
            )?;
            if end < start || end.signed_duration_since(start).num_days() > 365 {
                return Err(ExternalContractError::InvalidParameters);
            }
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .filter(|limit| (1..=100).contains(limit))
                .ok_or(ExternalContractError::InvalidParameters)?;
            (
                "magic.market.economic_release_schedule.request",
                1,
                "Fred".to_owned(),
                serde_json::json!({"start":start,"end":end,"limit":limit}),
            )
        }
        ExternalOperation::QualifiedTradingFacts => {
            // op 67: 请求 schema magic.market.qualified_trading_facts.request v1。
            // 边界按对端清单 §1.2：instruments 1..=50 / dates 1..=250 / 乘积 ≤500。
            // `suspension` 允许透传 —— 服务端会以 UNIMPLEMENTED +
            // capability_unadmitted 拒绝，本地不替它决定合同语义。
            ensure_only_keys(&params, &["instruments", "dates", "include"])?;
            let instruments = required_instruments(&params)?;
            if !(1..=50).contains(&instruments.len()) {
                return Err(ExternalContractError::InvalidParameters);
            }
            let dates = params
                .get("dates")
                .and_then(Value::as_array)
                .ok_or(ExternalContractError::InvalidParameters)?;
            if !(1..=250).contains(&dates.len()) {
                return Err(ExternalContractError::InvalidParameters);
            }
            let mut normalized_dates = Vec::with_capacity(dates.len());
            for value in dates {
                normalized_dates.push(Value::from(parse_iso_date(value)?.to_string()));
            }
            if instruments.len().saturating_mul(normalized_dates.len()) > 500 {
                return Err(ExternalContractError::InvalidParameters);
            }
            let mut request = serde_json::Map::new();
            request.insert("instruments".to_owned(), Value::Array(instruments));
            request.insert("dates".to_owned(), Value::Array(normalized_dates));
            if let Some(include) = params.get("include") {
                let include = include
                    .as_array()
                    .ok_or(ExternalContractError::InvalidParameters)?;
                for item in include {
                    match item.as_str() {
                        Some("lifecycle" | "price_band" | "suspension") => {}
                        _ => return Err(ExternalContractError::InvalidParameters),
                    }
                }
                request.insert("include".to_owned(), Value::Array(include.clone()));
            }
            (
                "magic.market.qualified_trading_facts.request",
                1,
                String::new(),
                Value::Object(request),
            )
        }
        ExternalOperation::RealtimeQuotes => {
            ensure_only_keys(&params, &["instruments"])?;
            let instruments = required_instruments(&params)?;
            (
                "magic.market.realtime_quotes.request",
                1,
                String::new(),
                serde_json::json!({ "instruments": instruments }),
            )
        }
        ExternalOperation::OrderBooks => {
            ensure_only_keys(&params, &["instruments"])?;
            let instruments = required_instruments(&params)?;
            (
                "magic.market.order_books.request",
                1,
                String::new(),
                serde_json::json!({ "instruments": instruments }),
            )
        }
        ExternalOperation::FundFlowSeries => {
            // 最后一条可能标记尚未结束的下一分钟，保留上一条以便按证据时间选择。
            ensure_only_keys(&params, &["instrument"])?;
            let instrument = required_instrument(&params)?;
            if !matches!(
                instrument["exchange"].as_str(),
                Some("Shanghai" | "Shenzhen")
            ) {
                return Err(ExternalContractError::InvalidParameters);
            }
            (
                "magic.market.fund_flow_series.request",
                1,
                "Eastmoney".to_owned(),
                serde_json::json!({"scope":{"Instrument":instrument},"interval":"Minute1","limit":2}),
            )
        }
        ExternalOperation::MinuteData => {
            // 7.4：分钟线走 ExternalV1。选源按有没有历史日期分叉（2026-11-17
            // Windows 实测回复）：
            // - 不带 date：Sina 当日分钟（盘中滚动，complete=true）；
            // - 带 date：Sina 明确不支持历史（UNIMPLEMENTED），Tdx 回溯 ≥5 个月、
            //   Tencent 只保留最近 5 个交易日 —— 历史一律钉 Tdx。
            ensure_only_keys(&params, &["instrument", "date"])?;
            let instrument = required_instrument(&params)?;
            let mut data = serde_json::json!({ "instrument": instrument });
            let mut provider = "Sina";
            if let Some(date) = params.get("date") {
                data["date"] = Value::String(parse_iso_date(date)?.to_string());
                provider = "Tdx";
            }
            (
                "magic.market.minute_data.request",
                1,
                provider.to_owned(),
                data,
            )
        }
        _ => return Err(ExternalContractError::UndeliveredOperation),
    };
    assemble_request(schema, schema_version, preferred_provider, data)
}

fn assemble_request(
    schema: &str,
    schema_version: u32,
    preferred_provider: String,
    data: Value,
) -> Result<QueryRequest, ExternalContractError> {
    let data = serde_json::to_vec(&data).map_err(|_| ExternalContractError::Serialize)?;
    Ok(QueryRequest {
        context: Some(RequestContext {
            protocol_version: 1,
            request_id: crate::grpc_client::envelope::new_request_id(),
        }),
        preferred_provider,
        allow_unadmitted: false,
        payload: Some(CanonicalPayload {
            schema: schema.to_string(),
            schema_version,
            content_type: "application/json; charset=utf-8".to_string(),
            data,
        }),
    })
}

/// True for an Eastmoney board code: `BK####`, any case, optional `eastmoney:` prefix.
///
/// Shared with the gateway so the code shape that decides the provider route and
/// the code shape the contract accepts can never drift apart.
pub fn is_eastmoney_board_code(code: &str) -> bool {
    canonical_board_code(code).is_some()
}

pub(crate) fn canonical_board_code(code: &str) -> Option<String> {
    let upper = code.trim().to_ascii_uppercase();
    let code = upper.strip_prefix("EASTMONEY:").unwrap_or(&upper);
    (code.is_ascii()
        && code.len() == 6
        && code.starts_with("BK")
        && code[2..].bytes().all(|byte| byte.is_ascii_digit()))
    .then(|| code.to_owned())
}

/// One ExternalV1 `BoardConstituents` answer: the board fields once, plus the
/// instrument list. Wire records are `magic.market.board_membership` payloads,
/// so every record must agree on board and category before anything is grouped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalBoardConstituents {
    pub board_code: String,
    pub board_name: String,
    pub category: String,
    pub instruments: Vec<InstrumentId>,
}

pub fn group_external_board_constituents(
    records: &[Value],
) -> Result<ExternalBoardConstituents, ExternalContractError> {
    let first = records
        .first()
        .ok_or(ExternalContractError::InvalidParameters)?;
    let board_code = first
        .get("board_code")
        .and_then(Value::as_str)
        .ok_or(ExternalContractError::InvalidParameters)?
        .to_owned();
    let board_name = first
        .get("board_name")
        .and_then(Value::as_str)
        .ok_or(ExternalContractError::InvalidParameters)?
        .to_owned();
    let category = first
        .get("category")
        .and_then(Value::as_str)
        .ok_or(ExternalContractError::InvalidParameters)?
        .to_owned();
    let mut instruments = Vec::with_capacity(records.len());
    let mut seen = std::collections::HashSet::with_capacity(records.len());
    for record in records {
        let same_board = record.get("board_code").and_then(Value::as_str)
            == Some(board_code.as_str())
            && record.get("board_name").and_then(Value::as_str) == Some(board_name.as_str())
            && record.get("category").and_then(Value::as_str) == Some(category.as_str());
        if !same_board {
            return Err(ExternalContractError::InvalidParameters);
        }
        let instrument: InstrumentId = serde_json::from_value(
            record
                .get("instrument")
                .cloned()
                .ok_or(ExternalContractError::InvalidParameters)?,
        )
        .map_err(|_| ExternalContractError::InvalidParameters)?;
        let identity = format!("{:?}:{}", instrument.exchange(), instrument.code());
        if !seen.insert(identity) {
            return Err(ExternalContractError::InvalidParameters);
        }
        instruments.push(instrument);
    }
    Ok(ExternalBoardConstituents {
        board_code,
        board_name,
        category,
        instruments,
    })
}

fn ensure_only_keys(params: &Value, allowed: &[&str]) -> Result<(), ExternalContractError> {
    let object = params
        .as_object()
        .ok_or(ExternalContractError::InvalidParameters)?;
    if object.keys().all(|key| allowed.contains(&key.as_str())) {
        Ok(())
    } else {
        Err(ExternalContractError::InvalidParameters)
    }
}

fn required_instruments(params: &Value) -> Result<Vec<Value>, ExternalContractError> {
    let instruments = params
        .get("instruments")
        .and_then(Value::as_array)
        .ok_or(ExternalContractError::InvalidParameters)?;
    if instruments.is_empty() {
        return Err(ExternalContractError::InvalidParameters);
    }
    let mut seen = std::collections::HashSet::with_capacity(instruments.len());
    instruments
        .iter()
        .map(|value| {
            let instrument = canonical_instrument(value)?;
            let identity =
                serde_json::to_string(&instrument).map_err(|_| ExternalContractError::Serialize)?;
            if !seen.insert(identity) {
                return Err(ExternalContractError::InvalidParameters);
            }
            Ok(instrument)
        })
        .collect()
}

fn required_instrument(params: &Value) -> Result<Value, ExternalContractError> {
    params
        .get("instrument")
        .ok_or(ExternalContractError::InvalidParameters)
        .and_then(canonical_instrument)
}

fn canonical_instrument(value: &Value) -> Result<Value, ExternalContractError> {
    ensure_only_keys(value, &["exchange", "code", "asset_class"])?;
    let instrument: InstrumentId = serde_json::from_value(value.clone())
        .map_err(|_| ExternalContractError::InvalidParameters)?;
    if instrument.asset_class() != AssetClass::Equity {
        return Err(ExternalContractError::InvalidParameters);
    }
    serde_json::to_value(instrument).map_err(|_| ExternalContractError::Serialize)
}

fn parse_iso_date(value: &Value) -> Result<NaiveDate, ExternalContractError> {
    let value = value
        .as_str()
        .ok_or(ExternalContractError::InvalidParameters)?;
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .map_err(|_| ExternalContractError::InvalidParameters)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grpc_client::external_pb::magic::market::v1::Operation as ExternalOperation;
    use serde_json::{json, Value};

    fn payload_json(request: QueryRequest) -> (String, Value, bool) {
        let payload = request.payload.expect("external request payload");
        let data = serde_json::from_slice(&payload.data).expect("external request JSON");
        (payload.schema, data, request.allow_unadmitted)
    }

    #[test]
    fn file_day_and_outcome_are_explicit_external_v2_requests() {
        let day = "2026-12-25".parse().unwrap();
        let id = InstrumentId::new(
            crate::market_domain::Exchange::Beijing,
            "920522",
            AssetClass::Equity,
        )
        .unwrap();
        for (read, op, schema, expected) in [
            (
                FileDailyRead::Day,
                ExternalOperation::HistoricalBars,
                "magic.market.historical_bars.request",
                json!({"instrument":id,"interval":"Day","start":"2026-12-25","end":"2026-12-25","limit":1}),
            ),
            (
                FileDailyRead::Outcome,
                ExternalOperation::OutcomeDailyBars,
                "magic.market.outcome_daily_bars.request",
                json!({"instrument":id,"through":"2026-12-25","limit":5,"outcome_due_at":"2026-12-25T15:35:00+08:00"}),
            ),
        ] {
            let (operation, q) = read.request(&id, day).unwrap();
            assert_eq!(operation, op);
            assert_eq!(q.preferred_provider, "Tdx");
            assert_eq!(q.payload.as_ref().unwrap().schema_version, 2);
            assert_eq!(payload_json(q), (schema.to_string(), expected, false));
        }
    }

    #[test]
    fn beijing_day_bars_use_hithink_without_enabling_tdx_minute_bars() {
        use crate::market_domain::Exchange;

        let day = NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
        let id = InstrumentId::new(Exchange::Beijing, "920522", AssetClass::Equity).unwrap();
        let query = build_external_historical_bars_query_request(&id, day, day, 1)
            .unwrap()
            .into_request();
        assert_eq!(query.preferred_provider, "HithinkFinance");
        let (schema, body, unadmitted) = payload_json(query);
        assert_eq!(schema, "magic.market.historical_bars.request");
        assert!(!unadmitted);
        assert_eq!(
            body,
            json!({
                "instrument": {"exchange":"Beijing","code":"920522","asset_class":"Equity"},
                "interval":"Day","start":"2026-12-25","end":"2026-12-25","limit":1
            })
        );
        assert!(build_external_minute15_tail_request(&id, 1).is_err());
        for (exchange, code) in [
            (Exchange::Beijing, "830799"),
            (Exchange::Shenzhen, "920522"),
        ] {
            let invalid = InstrumentId::new(exchange, code, AssetClass::Equity).unwrap();
            assert!(build_external_historical_bars_query_request(&invalid, day, day, 1).is_err());
        }
    }

    #[test]
    fn native_tdx_board_queries_pin_provider_and_preserve_direction() {
        let eq = json!({"exchange":"Shanghai","code":"600519","asset_class":"Equity"});
        for (op, schema, params) in [
            (
                ExternalOperation::BoardDirectory,
                "board_directory",
                json!({"category":"Concept","limit":4000}),
            ),
            (
                ExternalOperation::BoardConstituents,
                "board_constituents",
                json!({"board_code":"tdx:industry:融资融券","limit":4000}),
            ),
            (
                ExternalOperation::BoardMemberships,
                "board_memberships",
                json!({"instruments":[eq]}),
            ),
        ] {
            let r = build_external_native_query_request(op, params.clone()).unwrap();
            assert_eq!(r.preferred_provider, "Tdx");
            assert_eq!(
                payload_json(r),
                (format!("magic.market.{schema}.request"), params, false)
            );
        }
        for (op, params) in [
            (
                ExternalOperation::BoardDirectory,
                json!({"category":"Region","limit":5}),
            ),
            (
                ExternalOperation::BoardConstituents,
                json!({"board_code":"BK1512","limit":5}),
            ),
            (
                ExternalOperation::BoardConstituents,
                json!({"board_code":"tdx:industry:","limit":3}),
            ),
            (
                ExternalOperation::BoardDirectory,
                json!({"category":"Concept","limit":0}),
            ),
            (
                ExternalOperation::BoardMemberships,
                json!({"instruments":[eq,eq]}),
            ),
            (
                ExternalOperation::BoardMemberships,
                json!({"instruments":[eq],"preferred_provider":"Eastmoney"}),
            ),
        ] {
            assert_eq!(
                build_external_native_query_request(op, params).unwrap_err(),
                ExternalContractError::InvalidParameters
            );
        }
    }

    #[test]
    fn live_fund_flow_requests_one_equity_and_last_two_minutes() {
        let instrument = json!({"exchange":"Shanghai","code":"600519","asset_class":"Equity"});
        let request = build_external_native_query_request(
            ExternalOperation::FundFlowSeries,
            json!({"instrument": instrument}),
        )
        .unwrap();
        assert_eq!(request.preferred_provider, "Eastmoney");
        let (schema, payload, diagnostic) = payload_json(request);
        assert!(!diagnostic);
        assert_eq!(schema, "magic.market.fund_flow_series.request");
        assert_eq!(
            payload,
            json!({"scope":{"Instrument":instrument},"interval":"Minute1","limit":2})
        );
        assert!(build_external_native_query_request(
            ExternalOperation::FundFlowSeries,
            json!({"instrument":instrument,"interval":"Day1"}),
        )
        .is_err());
    }

    #[test]
    fn minute_data_uses_sina_schema_and_optional_date() {
        let instrument = json!({
            "exchange": "Shanghai", "code": "600703", "asset_class": "Equity"
        });
        let request = build_external_native_query_request(
            ExternalOperation::MinuteData,
            json!({"instrument": instrument.clone()}),
        )
        .expect("published MinuteData contract");
        assert_eq!(request.preferred_provider, "Sina");
        let (schema, data, allow_unadmitted) = payload_json(request);
        assert_eq!(schema, "magic.market.minute_data.request");
        assert_eq!(data, json!({"instrument": instrument.clone()}));
        assert!(!allow_unadmitted);

        let dated = build_external_native_query_request(
            ExternalOperation::MinuteData,
            json!({"instrument": instrument, "date": "2026-11-13"}),
        )
        .expect("dated MinuteData contract");
        // 2026-11-17：历史日期必须钉 Tdx（Sina 对任何 date 返回 UNIMPLEMENTED；
        // Tencent 只保留最近 5 个交易日）。
        assert_eq!(dated.preferred_provider, "Tdx");
        let (_, data, _) = payload_json(dated);
        assert_eq!(data["date"], "2026-11-13");
        assert!(build_external_native_query_request(
            ExternalOperation::MinuteData,
            json!({"instrument": {"exchange": "Shanghai", "code": "600703", "asset_class": "Equity"}, "provider": "Tencent"}),
        )
        .is_err());
    }

    #[test]
    fn realtime_quotes_and_order_books_use_delivered_external_schemas() {
        let instrument = json!({
            "exchange": "Shanghai", "code": "600396", "asset_class": "Equity"
        });
        let quotes = build_external_native_query_request(
            ExternalOperation::RealtimeQuotes,
            json!({"instruments": [instrument.clone()]}),
        )
        .expect("published RealtimeQuotes contract");
        assert_eq!(quotes.preferred_provider, "");
        let (schema, data, allow_unadmitted) = payload_json(quotes);
        assert_eq!(schema, "magic.market.realtime_quotes.request");
        assert_eq!(data, json!({"instruments": [instrument.clone()]}));
        assert!(!allow_unadmitted);

        let books = build_external_native_query_request(
            ExternalOperation::OrderBooks,
            json!({"instruments": [instrument.clone()]}),
        )
        .expect("published OrderBooks contract");
        assert_eq!(books.preferred_provider, "");
        let (schema, data, allow_unadmitted) = payload_json(books);
        assert_eq!(schema, "magic.market.order_books.request");
        assert_eq!(data, json!({"instruments": [instrument]}));
        assert!(!allow_unadmitted);
    }

    #[test]
    fn futures_delivery_binds_2026_month_to_external_cffex_wire() {
        let request = build_external_native_query_request(
            ExternalOperation::FuturesDelivery,
            json!({"year": 2026, "month": 9}),
        )
        .expect("2026 CFFEX monthly contract");
        assert_eq!(request.preferred_provider, "Cffex");
        let payload = request.payload.expect("versioned delivery payload");
        assert_eq!(payload.schema, "magic.market.futures_delivery.request");
        assert_eq!(payload.schema_version, 2);
        assert_eq!(
            serde_json::from_slice::<Value>(&payload.data).unwrap(),
            json!({"year": 2026, "month": 9})
        );
        assert!(!request.allow_unadmitted);
        for params in [
            json!({}),
            json!({"year": 2027, "month": 9}),
            json!({"year": 2026, "month": 0}),
            json!({"year": 2026, "month": 13}),
            json!({"year": 2026, "month": 9, "limit": 4}),
        ] {
            assert_eq!(
                build_external_native_query_request(ExternalOperation::FuturesDelivery, params)
                    .unwrap_err(),
                ExternalContractError::InvalidParameters
            );
        }
    }

    #[test]
    fn current_auction_live_request_uses_external_61_and_hithink_contract() {
        let request = build_external_native_query_request(
            ExternalOperation::CurrentAuctionObservations,
            json!({
                "instruments": [{
                    "exchange": "Shanghai", "code": "600519", "asset_class": "Equity"
                }],
                "stage": "live"
            }),
        )
        .expect("published CurrentAuctionObservations contract");
        assert_eq!(request.preferred_provider, "HithinkFinance");
        let payload = request.payload.expect("versioned auction payload");
        assert_eq!(
            payload.schema,
            "magic.market.current_auction_observations.request"
        );
        assert_eq!(payload.schema_version, 1);
        assert_eq!(
            serde_json::from_slice::<Value>(&payload.data).unwrap(),
            json!({
                "instruments": [{
                    "exchange": "Shanghai", "code": "600519", "asset_class": "Equity"
                }],
                "stage": "live"
            })
        );
        assert!(!request.allow_unadmitted);
    }

    #[test]
    fn economic_release_observations_preserve_limit_and_country_in_external_62_payload() {
        let request = build_external_native_query_request(
            ExternalOperation::EconomicReleaseObservations,
            json!({"limit": 20, "country": "中国"}),
        )
        .expect("published Jin10 rolling release contract");
        assert_eq!(request.preferred_provider, "Jin10");
        let payload = request.payload.expect("versioned release payload");
        assert_eq!(
            payload.schema,
            "magic.market.economic_release_observations.request"
        );
        assert_eq!(payload.schema_version, 1);
        assert_eq!(
            serde_json::from_slice::<Value>(&payload.data).unwrap(),
            json!({"limit": 20, "country": "中国"})
        );
        assert!(!request.allow_unadmitted);
    }

    #[test]
    fn economic_release_schedule_uses_fred_date_only_external_63_contract() {
        let request = build_external_native_query_request(
            ExternalOperation::EconomicReleaseSchedule,
            json!({"start":"2026-09-13","end":"2026-10-13","limit":20}),
        )
        .expect("published FRED release schedule contract");
        assert_eq!(request.preferred_provider, "Fred");
        let payload = request.payload.expect("versioned schedule payload");
        assert_eq!(
            payload.schema,
            "magic.market.economic_release_schedule.request"
        );
        assert_eq!(payload.schema_version, 1);
        assert_eq!(
            serde_json::from_slice::<Value>(&payload.data).unwrap(),
            json!({"start":"2026-09-13","end":"2026-10-13","limit":20})
        );
        assert!(!request.allow_unadmitted);
    }

    #[test]
    fn security_metadata_uses_delivered_schema_and_canonical_instruments() {
        let request = build_external_query_request(
            Operation::SecurityMetadata,
            json!({
                "instruments": [{
                    "exchange": "Shanghai",
                    "code": "600396",
                    "asset_class": "Equity"
                }]
            }),
        )
        .expect("delivered SecurityMetadata contract");

        let (schema, data, allow_unadmitted) = payload_json(request);
        assert_eq!(schema, "magic.market.security_metadata.request");
        assert_eq!(
            data,
            json!({
                "instruments": [{
                    "exchange": "Shanghai",
                    "code": "600396",
                    "asset_class": "Equity"
                }]
            })
        );
        assert!(!allow_unadmitted);
    }

    #[test]
    fn money_flows_request_is_exactly_one_shanghai_or_shenzhen_equity() {
        let instrument = json!({
            "exchange": "Shenzhen", "code": "300005", "asset_class": "Equity"
        });
        let request = build_external_query_request(
            Operation::MoneyFlows,
            json!({"instruments": [instrument.clone()]}),
        )
        .unwrap();
        assert_eq!(request.preferred_provider, "Eastmoney");
        let payload = request.payload.unwrap();
        assert_eq!(payload.schema, "magic.market.money_flows.request");
        assert_eq!(payload.schema_version, 1);
        assert_eq!(payload.content_type, "application/json; charset=utf-8");
        assert_eq!(
            serde_json::from_slice::<Value>(&payload.data).unwrap(),
            json!({"instruments": [instrument.clone()]})
        );
        assert!(!request.allow_unadmitted);
        for params in [
            json!({"instruments": []}),
            json!({"instruments": [instrument.clone(), instrument.clone()]}),
            json!({"instruments": [{"exchange":"Beijing","code":"830799","asset_class":"Equity"}]}),
            json!({"instruments": [{"exchange":"Shanghai","code":"000001","asset_class":"Index"}]}),
            json!({"codes": ["300005"]}),
            json!({"instruments": [instrument], "limit": 1}),
        ] {
            assert_eq!(
                build_external_query_request(Operation::MoneyFlows, params).unwrap_err(),
                ExternalContractError::InvalidParameters
            );
        }
    }

    #[test]
    fn dated_day1_board_requests_pin_date_version_and_provider_limits() {
        for (category, limit) in [("Industry", 200), ("Concept", 500)] {
            let params = json!({"category":category,"interval":"Day1","limit":limit,"trading_date":"2026-12-25"});
            let request =
                build_external_flow_query_request(ExternalOperation::BoardFlows, params.clone())
                    .unwrap();
            assert_eq!(request.preferred_provider, "Eastmoney");
            assert!(!request.allow_unadmitted);
            let payload = request.payload.unwrap();
            assert_eq!(payload.schema_version, 2);
            assert_eq!(
                serde_json::from_slice::<Value>(&payload.data).unwrap(),
                params
            );
        }
        for (cat, interval, limit, date) in [
            ("Region", "Day1", 20, "2026-12-25"),
            ("Industry", "Day5", 20, "2026-12-25"),
            ("Industry", "Day1", 201, "2026-12-25"),
            ("Concept", "Day1", 501, "2026-12-25"),
            ("Concept", "Day1", 50, "2026-12-32"),
            ("Industry", "Day1", 20, "2026-1-2"),
        ] {
            let params =
                json!({"category":cat,"interval":interval,"limit":limit,"trading_date":date});
            assert_eq!(
                build_external_flow_query_request(ExternalOperation::BoardFlows, params)
                    .unwrap_err(),
                ExternalContractError::InvalidParameters
            );
        }
    }

    #[test]
    fn board_flows_request_requires_explicit_bounded_page_contract() {
        let request = build_external_query_request(
            Operation::BoardFlows,
            json!({"category":"Industry","interval":"Day1","limit":10}),
        )
        .unwrap();
        assert_eq!(request.preferred_provider, "Eastmoney");
        let payload = request.payload.unwrap();
        assert_eq!(payload.schema, "magic.market.board_flows.request");
        assert_eq!(payload.schema_version, 1);
        assert_eq!(payload.content_type, "application/json; charset=utf-8");
        assert_eq!(
            serde_json::from_slice::<Value>(&payload.data).unwrap(),
            json!({"category":"Industry","interval":"Day1","limit":10})
        );
        assert!(!request.allow_unadmitted);
        for params in [
            json!({"category":"Industry","interval":"Day1","limit":0}),
            json!({"category":"Industry","interval":"Day1","limit":201}),
            json!({"category":"Theme","interval":"Day1","limit":10}),
            json!({"category":"Industry","interval":"Day30","limit":10}),
            json!({"category":"Industry","limit":10}),
            json!({"category":"Industry","interval":"Day1","limit":10,"date":"2026-09-30"}),
            json!({"kind":"Industry","limit":10}),
        ] {
            assert_eq!(
                build_external_query_request(Operation::BoardFlows, params).unwrap_err(),
                ExternalContractError::InvalidParameters
            );
        }
    }

    #[test]
    fn instrument_news_v2_requires_captured_through() {
        let error = build_external_query_request(
            Operation::InstrumentNews,
            json!({
                "instrument": {
                    "exchange": "Shenzhen",
                    "code": "000001",
                    "asset_class": "Equity"
                },
                "limit": 100
            }),
        )
        .expect_err("InstrumentNews v2 must bind an exact caller-captured upper bound");
        assert_eq!(error, ExternalContractError::InvalidParameters);
    }

    #[test]
    fn instrument_news_v2_binds_captured_through() {
        let request = build_external_query_request(
            Operation::InstrumentNews,
            json!({
                "instrument": {
                    "exchange": "Shenzhen",
                    "code": "TEST_CODE_000001",
                    "asset_class": "Equity"
                },
                "start": "2026-08-19",
                "end": "2026-08-19",
                "limit": 20,
                "captured_through": "2026-08-19T16:15:37+08:00"
            }),
        )
        .expect("delivered InstrumentNews v2 contract");

        let payload = request.payload.expect("external request payload");
        let data: Value = serde_json::from_slice(&payload.data).expect("external request JSON");
        assert_eq!(payload.schema, "magic.market.instrument_news.request");
        assert_eq!(payload.schema_version, 2);
        assert_eq!(
            data,
            json!({
                "instrument": {
                    "exchange": "Shenzhen",
                    "code": "TEST_CODE_000001",
                    "asset_class": "Equity"
                },
                "start": "2026-08-19",
                "end": "2026-08-19",
                "limit": 20,
                "captured_through": "2026-08-19T16:15:37+08:00"
            })
        );
        assert!(!request.allow_unadmitted);
    }

    #[test]
    fn instrument_news_v2_rejects_range_end_that_differs_from_shanghai_capture_date() {
        let error = build_external_query_request(
            Operation::InstrumentNews,
            json!({
                "instrument": {
                    "exchange": "Shenzhen",
                    "code": "TEST_CODE_000001",
                    "asset_class": "Equity"
                },
                "start": "2026-08-18",
                "end": "2026-08-18",
                "limit": 20,
                "captured_through": "2026-08-19T00:15:37+08:00"
            }),
        )
        .expect_err("request range must share the caller-captured Shanghai date");
        assert_eq!(error, ExternalContractError::InvalidParameters);
    }

    #[test]
    fn global_news_v2_routes_closed_provider_outside_business_payload() {
        let request = build_external_query_request(
            Operation::GlobalNews,
            json!({"provider": "Cailianpress", "limit": 20}),
        )
        .expect("delivered GlobalNews v2 contract");

        let payload = request.payload.expect("external request payload");
        let data: Value = serde_json::from_slice(&payload.data).expect("external request JSON");
        assert_eq!(request.preferred_provider, "Cailianpress");
        assert_eq!(payload.schema, "magic.market.global_news.request");
        assert_eq!(payload.schema_version, 2);
        assert_eq!(data, json!({"limit": 20}));
        assert!(!request.allow_unadmitted);
    }

    #[test]
    fn market_announcements_v1_binds_whole_market_date_and_limit() {
        let request = build_external_query_request(
            Operation::MarketAnnouncements,
            json!({"start":"2026-09-28","end":"2026-09-28","limit":300}),
        )
        .expect("published whole-market discovery contract");
        assert!(request.preferred_provider.is_empty());
        let payload = request
            .payload
            .expect("market announcement request payload");
        assert_eq!(payload.schema, "magic.market.market_announcements.request");
        assert_eq!(payload.schema_version, 1);
        assert_eq!(
            serde_json::from_slice::<Value>(&payload.data).unwrap(),
            json!({"start":"2026-09-28","end":"2026-09-28","limit":300})
        );
        assert!(!request.allow_unadmitted);
    }

    #[test]
    fn market_announcements_v1_rejects_ambiguous_or_unbounded_requests() {
        for params in [
            json!({}),
            json!({"start":"2026-09-28","end":"2026-09-27","limit":300}),
            json!({"start":"2026-09-28","end":"2026-09-28","limit":0}),
            json!({"start":"2026-09-28","end":"2026-09-28","limit":301}),
            json!({"start":"2026-09-28","end":"2026-09-28","limit":300,"instrument":{}}),
        ] {
            assert_eq!(
                build_external_query_request(Operation::MarketAnnouncements, params).unwrap_err(),
                ExternalContractError::InvalidParameters
            );
        }
    }

    #[test]
    fn global_news_v2_rejects_unknown_provider_extra_fields_and_invalid_limits() {
        for params in [
            json!({"provider": "cailianpress", "limit": 1}),
            json!({"provider": "Jin10", "limit": 0}),
            json!({"provider": "Jin10", "limit": 21}),
            json!({"provider": "Jin10", "limit": 1, "url": "https://example.com"}),
        ] {
            assert_eq!(
                build_external_query_request(Operation::GlobalNews, params).unwrap_err(),
                ExternalContractError::InvalidParameters
            );
        }
    }

    #[test]
    fn rejects_live_but_undelivered_external_contracts_before_io() {
        for operation in [Operation::RealtimeQuotes, Operation::UpperLimitPoolReview] {
            assert_eq!(
                build_external_query_request(operation, json!({})).unwrap_err(),
                ExternalContractError::UndeliveredOperation,
                "{operation:?} must not be inferred from local types"
            );
        }
    }

    #[test]
    fn board_constituents_requires_bk_code_limit_and_explicit_provider() {
        let request = build_external_query_request(
            Operation::BoardConstituents,
            json!({"board_code": "bk1512", "limit": 100, "preferred_provider": "Eastmoney"}),
        )
        .expect("board constituents request");
        let (schema, data, allow_unadmitted) = payload_json(request.clone());
        assert_eq!(schema, "magic.market.board_constituents.request");
        assert_eq!(data, json!({"board_code": "BK1512", "limit": 100}));
        assert!(!allow_unadmitted);
        assert_eq!(request.preferred_provider, "Eastmoney");

        let unpinned = build_external_query_request(
            Operation::BoardConstituents,
            json!({"board_code": "BK1512", "limit": 3}),
        )
        .expect("provider-less board constituents request");
        assert!(unpinned.preferred_provider.is_empty());

        for params in [
            json!({"board_code": "tdx:industry:融资融券", "limit": 3, "preferred_provider": "Tdx"}),
            json!({"board_code": "BK1512", "limit": 0, "preferred_provider": "Eastmoney"}),
            json!({"board_code": "BK1512", "limit": 4001, "preferred_provider": "Eastmoney"}),
            json!({"board_code": "BK1512", "limit": 3, "preferred_provider": "Ths"}),
            json!({"board_code": "BK1512", "limit": 3, "preferred_provider": "Eastmoney", "category": "Industry"}),
        ] {
            assert_eq!(
                build_external_query_request(Operation::BoardConstituents, params).unwrap_err(),
                ExternalContractError::InvalidParameters
            );
        }
    }

    #[test]
    fn board_constituent_records_group_into_one_board_and_instruments() {
        let records = vec![
            json!({"instrument": {"exchange": "Shenzhen", "code": "002714", "asset_class": "Equity"},
                   "board_code": "BK1512", "board_name": "生猪养殖", "category": "Unknown"}),
            json!({"instrument": {"exchange": "Shanghai", "code": "600975", "asset_class": "Equity"},
                   "board_code": "BK1512", "board_name": "生猪养殖", "category": "Unknown"}),
        ];
        let grouped = group_external_board_constituents(&records).expect("grouped");
        assert_eq!(grouped.board_code, "BK1512");
        assert_eq!(grouped.board_name, "生猪养殖");
        assert_eq!(grouped.category, "Unknown");
        assert_eq!(grouped.instruments.len(), 2);
        assert_eq!(grouped.instruments[0].code(), "002714");

        let mismatched = vec![
            json!({"instrument": {"exchange": "Shenzhen", "code": "002714", "asset_class": "Equity"},
                   "board_code": "BK1512", "board_name": "生猪养殖", "category": "Unknown"}),
            json!({"instrument": {"exchange": "Shenzhen", "code": "002714", "asset_class": "Equity"},
                   "board_code": "BK0425", "board_name": "工程建设", "category": "Unknown"}),
        ];
        assert_eq!(
            group_external_board_constituents(&mismatched).unwrap_err(),
            ExternalContractError::InvalidParameters
        );
    }

    #[test]
    fn rejects_duplicate_or_ambiguous_instrument_requests() {
        assert_eq!(
            build_external_query_request(
                Operation::SecurityMetadata,
                json!({
                    "instruments": [
                        {
                            "exchange": "Shanghai",
                            "code": "600396",
                            "asset_class": "Equity"
                        },
                        {
                            "exchange": "Shanghai",
                            "code": "600396",
                            "asset_class": "Equity"
                        }
                    ]
                }),
            )
            .unwrap_err(),
            ExternalContractError::InvalidParameters
        );
        assert_eq!(
            build_external_query_request(
                Operation::InstrumentNews,
                json!({
                    "instrument": {
                        "exchange": "Shenzhen",
                        "code": "000001",
                        "asset_class": "Equity"
                    },
                    "from_days": 30
                }),
            )
            .unwrap_err(),
            ExternalContractError::InvalidParameters
        );
    }

    #[test]
    fn rejects_bare_codes_instead_of_inferring_exchange() {
        for operation in [Operation::SecurityMetadata, Operation::InstrumentNews] {
            assert_eq!(
                build_external_query_request(operation, json!({"codes": ["600396"]})).unwrap_err(),
                ExternalContractError::InvalidParameters
            );
        }
    }
}

/// Only the frozen WG07 owner can create this request; production dispatch first
/// requires a genuinely delivered compiled profile.
pub(crate) struct ExternalOrdinaryDailyChangeWindowQuery(QueryRequest);
impl ExternalOrdinaryDailyChangeWindowQuery {
    pub(crate) fn into_request(self) -> QueryRequest {
        self.0
    }
    pub(crate) fn wire_bytes(
        &self,
    ) -> Result<Vec<u8>, crate::data_gateway::ordinary_daily_change_window::DiscoveryFailure> {
        use crate::data_gateway::ordinary_daily_change_window_contract::{failure, MIB};
        use prost::Message;
        if self.0.encoded_len() > MIB {
            return Err(failure(
                crate::data_gateway::ordinary_daily_change_window::FailureKind::InvalidRequest,
                "request byte limit",
            ));
        }
        Ok(self.0.encode_to_vec())
    }
}
pub(crate) fn build_ordinary_window_query(
    frozen: &crate::data_gateway::ordinary_daily_change_window_contract::FrozenRequest,
    profile: &crate::data_gateway::ordinary_daily_change_window_contract::CompiledWindowProfile,
) -> Result<
    ExternalOrdinaryDailyChangeWindowQuery,
    crate::data_gateway::ordinary_daily_change_window::DiscoveryFailure,
> {
    use crate::data_gateway::ordinary_daily_change_window_contract::{encode, MIB, REQUEST_SCHEMA};
    let data = encode(&frozen.request, MIB)?;
    let q = ExternalOrdinaryDailyChangeWindowQuery(QueryRequest {
        context: Some(RequestContext {
            protocol_version: 1,
            request_id: crate::grpc_client::envelope::new_request_id(),
        }),
        preferred_provider: profile.provider.into(),
        allow_unadmitted: false,
        payload: Some(CanonicalPayload {
            schema: REQUEST_SCHEMA.into(),
            schema_version: 1,
            content_type: "application/json; charset=utf-8".into(),
            data,
        }),
    });
    q.wire_bytes()?;
    Ok(q)
}
