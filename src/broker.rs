//! Realtime quote integration used by decision and paper-trading paths.
//!
//! The previous module registered logging-only broker implementations and a
//! `MockQuoteProvider` returning zero. That made an unavailable data source look
//! healthy and encouraged callers to substitute cost/push prices. This module
//! keeps one fail-closed, evidence-preserving remote market-data Gateway seam.

use std::sync::OnceLock;
pub(crate) mod ticket;

/// Broker-reported stock status stored by position modules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerStType {
    Normal,
    ST,
    StarST,
}

impl BrokerStType {
    pub fn as_db_value(self) -> Option<&'static str> {
        match self {
            Self::Normal => None,
            Self::ST => Some("ST"),
            Self::StarST => Some("*ST"),
        }
    }

    pub fn from_name(name: &str) -> Self {
        if name.starts_with("*ST") || name.starts_with("S*ST") {
            Self::StarST
        } else if name.starts_with("ST") || name.starts_with("SST") {
            Self::ST
        } else {
            Self::Normal
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerSource {
    PublicData,
}

#[derive(Debug, Clone)]
pub struct ExecutionQuote {
    pub price: f64,
    pub limit_down_price: f64,
    pub limit_up_price: f64,
    pub observed_at: chrono::DateTime<chrono::Utc>,
}

impl ExecutionQuote {
    fn check_age(&self, code: &str, now: chrono::DateTime<chrono::Utc>) -> Result<(), String> {
        let age = now.signed_duration_since(self.observed_at);
        if !(chrono::Duration::zero()..=chrono::Duration::seconds(5)).contains(&age) {
            return Err(format!(
                "realtime quote for {code} is stale: age_ms={}",
                age.num_milliseconds()
            ));
        }
        Ok(())
    }
}

impl BrokerSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::PublicData => "远端统一实时行情",
        }
    }
}

/// Synchronous quote boundary. Failures and missing data are explicit.
pub trait QuoteProvider: Send + Sync {
    fn get_execution_quote(&self, code: &str) -> Result<ExecutionQuote, String>;

    /// Missing entries need independent acquisition. A batch error blocks
    /// the group, so a transport outage never spawns N quote requests.
    fn get_execution_batch(
        &self,
        _codes: &[String],
    ) -> Result<std::collections::HashMap<String, ExecutionQuote>, String> {
        Ok(std::collections::HashMap::new())
    }
}

struct PublicQuoteProvider;

impl QuoteProvider for PublicQuoteProvider {
    fn get_execution_batch(
        &self,
        codes: &[String],
    ) -> Result<std::collections::HashMap<String, ExecutionQuote>, String> {
        match ticket_batch(|| acquire_execution_quotes(codes)) {
            Ok(quotes) => Ok(quotes),
            Err(BatchFailure::Unavailable(error) | BatchFailure::Retryable(error)) => Err(error),
            Err(BatchFailure::Isolate(error)) => {
                log::warn!(
                    "[ticket-paper] isolating {} instruments: {error}",
                    codes.len()
                );
                Ok(std::collections::HashMap::new())
            }
        }
    }

    fn get_execution_quote(&self, code: &str) -> Result<ExecutionQuote, String> {
        let requested = vec![code.to_string()];
        let batch = crate::data_gateway::MarketDataGateway::new()
            .realtime_quote_coverage(&requested)
            .require_complete()
            .map_err(|error| format!("remote realtime quote {code}: {error}"))?;
        let quote = batch.records().first().ok_or_else(|| {
            format!("remote realtime quote {code}: verified-empty is invalid for execution")
        })?;
        let price = validate_quote_price(code, quote.price)?;
        let shanghai =
            chrono::FixedOffset::east_opt(8 * 60 * 60).expect("Shanghai UTC offset is fixed");
        let effective_on = quote.source_at.with_timezone(&shanghai).date_naive();
        let (limit_down_price, limit_up_price) = execution_band(code, effective_on, price)?;
        Ok(ExecutionQuote {
            price,
            limit_down_price,
            limit_up_price,
            observed_at: quote.source_at,
        })
    }
}


/// paper 执行价的价带：authority 优先，未交付时退回本地桥 op67 观察值。
fn authority_limits(
    code: &str,
    effective_on: chrono::NaiveDate,
) -> Result<(f64, f64), String> {
    let band = crate::data_provider::limit_status::qualified_price_band_for_code(code, effective_on)
        .map_err(|error| format!("remote realtime quote {code}: {error}"))?;
    let down = band.lower_price_micros() as f64 / 1_000_000.0;
    let up = band.upper_price_micros() as f64 / 1_000_000.0;
    if down > up || !(down.is_finite() && up.is_finite()) || down <= 0.0 {
        return Err(format!(
            "remote realtime quote {code}: invalid daily range {down}..{up}"
        ));
    }
    Ok((down, up))
}

/// 批量价带：authority 可用的票走 authority，其余一次 op67 批量补齐。
fn execution_limits_batch(
    codes: &[String],
    effective_on: chrono::NaiveDate,
) -> Result<std::collections::HashMap<String, (f64, f64)>, BatchFailure> {
    let mut limits = std::collections::HashMap::with_capacity(codes.len());
    let mut missing = Vec::new();
    for code in codes {
        match crate::data_provider::limit_status::qualified_price_band_for_code(
            code,
            effective_on,
        ) {
            Ok(band) => {
                let down = band.lower_price_micros() as f64 / 1_000_000.0;
                let up = band.upper_price_micros() as f64 / 1_000_000.0;
                limits.insert(code.clone(), (down, up));
            }
            Err(
                crate::data_provider::limit_status::LimitPriceError::QualifiedFactsUnavailable {
                    reason_code,
                    ..
                },
            ) if reason_code == "trading_fact_contract_not_delivered" => {
                missing.push(code.clone());
            }
            Err(error) => {
                return Err(BatchFailure::Isolate(format!(
                    "remote realtime quote {code}: {error}"
                )));
            }
        }
    }
    if !missing.is_empty() {
        limits.extend(observed_execution_limits_batch(&missing, effective_on)?);
    }
    Ok(limits)
}

fn execution_band(
    code: &str,
    effective_on: chrono::NaiveDate,
    price: f64,
) -> Result<(f64, f64), String> {
    let limits = execution_limits_batch(&[code.to_owned()], effective_on)?;
    let (down, up) = limits
        .get(code)
        .cloned()
        .ok_or_else(|| format!("remote realtime quote {code}: missing band"))?;
    if !(price >= down && price <= up) {
        return Err(format!(
            "remote realtime quote {code}: price {price} outside observed band {down}..{up}"
        ));
    }
    Ok((down, up))
}

/// op67 观察价带的可校验版本（供 PaperLedger 执行前独立价权使用）。
/// authority 合同未交付时它只做当日价带校验，不冒充权威生命周期。
pub(crate) fn observed_qualified_band(
    code: &str,
    trade_date: chrono::NaiveDate,
) -> Result<crate::data_gateway::QualifiedPriceBand, String> {
    let mut limits = observed_execution_limits_batch(&[code.to_owned()], trade_date)?;
    let (down, up) = limits
        .remove(code)
        .ok_or_else(|| format!("op67 未返回 {code} 的观察价带"))?;
    let board = match code {
        _ if code.starts_with("688") => crate::data_gateway::SecurityBoard::Star,
        _ if code.starts_with("300") || code.starts_with("301") => {
            crate::data_gateway::SecurityBoard::ChiNext
        }
        _ if code.starts_with('8') || code.starts_with('4') || code.starts_with("92") => {
            crate::data_gateway::SecurityBoard::Beijing
        }
        _ => crate::data_gateway::SecurityBoard::Main,
    };
    crate::data_gateway::QualifiedPriceBand::new(
        board,
        false,
        10_000,
        (down * 1_000_000.0).round() as i64,
        (up * 1_000_000.0).round() as i64,
        trade_date,
        trade_date,
        "op67-observed",
    )
    .map_err(|error| format!("op67 观察价带无效: {error}"))
}

/// 收盘价执行口径（盘后卖出评估专用）：用当日收盘 Mark 作为成交价，
/// 不做 5s 实时新鲜度门（收盘后本就没有新报价），只校验价带。
pub fn closing_execution_quote(
    code: &str,
    trade_date: chrono::NaiveDate,
    close: f64,
) -> Result<ExecutionQuote, String> {
    let price = validate_quote_price(code, close)?;
    let limits = execution_limits_batch(&[code.to_owned()], trade_date)?;
    let (limit_down_price, limit_up_price) = limits
        .get(code)
        .cloned()
        .ok_or_else(|| format!("closing quote for {code} missing band"))?;
    if !(price >= limit_down_price && price <= limit_up_price) {
        return Err(format!(
            "closing quote {code}: price {price} outside observed band {limit_down_price}..{limit_up_price}"
        ));
    }
    use chrono::TimeZone as _;
    let shanghai = chrono::FixedOffset::east_opt(8 * 60 * 60).expect("Shanghai UTC offset is fixed");
    let close_time = shanghai
        .from_local_datetime(
            &trade_date
                .and_hms_opt(15, 0, 0)
                .ok_or_else(|| format!("invalid close time for {trade_date}"))?,
        )
        .single()
        .ok_or_else(|| format!("ambiguous close time for {trade_date}"))?;
    Ok(ExecutionQuote {
        price,
        limit_down_price,
        limit_up_price,
        observed_at: close_time.with_timezone(&chrono::Utc),
    })
}

/// 批量取执行价：先取价带（op67 有缓存），再一次性取全部报价，
/// 避免逐票拉取时后面的票超过 5s 新鲜度门。
pub fn execution_quotes(
    codes: &[String],
) -> Result<std::collections::HashMap<String, ExecutionQuote>, String> {
    let quotes = acquire_execution_quotes(codes)?;
    let now = chrono::Utc::now();
    for code in codes {
        quotes[code].check_age(code, now)?;
    }
    Ok(quotes)
}

#[derive(Debug)]
enum BatchFailure {
    Retryable(String),
    Unavailable(String),
    Isolate(String),
}

fn ticket_batch<T>(mut fetch: impl FnMut() -> Result<T, BatchFailure>) -> Result<T, BatchFailure> {
    match fetch() {
        Err(BatchFailure::Retryable(_)) => fetch(),
        result => result,
    }
}

#[test]
fn retry_only_a_transient_batch_once() {
    let mut calls = 0;
    let result = ticket_batch(|| {
        calls += 1;
        if calls == 1 {
            Err(BatchFailure::Retryable("temporary".into()))
        } else {
            Ok(7)
        }
    });
    assert_eq!(result.unwrap(), 7);
    assert_eq!(calls, 2);
    for transient in [true, false] {
        let mut calls = 0;
        let result = ticket_batch::<()>(|| {
            calls += 1;
            Err(if transient {
                BatchFailure::Retryable("offline".into())
            } else {
                BatchFailure::Unavailable("invalid evidence".into())
            })
        });
        assert!(result.is_err());
        assert_eq!(calls, if transient { 2 } else { 1 });
    }
}

impl From<BatchFailure> for String {
    fn from(failure: BatchFailure) -> Self {
        match failure {
            BatchFailure::Unavailable(error)
            | BatchFailure::Retryable(error)
            | BatchFailure::Isolate(error) => error,
        }
    }
}

// Both callers require complete coverage and a verified price band. Account
// marks are checked together; Ticket checks age when each order is prepared.
fn acquire_execution_quotes(
    codes: &[String],
) -> Result<std::collections::HashMap<String, ExecutionQuote>, BatchFailure> {
    if codes.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let shanghai = chrono::FixedOffset::east_opt(8 * 60 * 60).expect("Shanghai UTC offset is fixed");
    let today = chrono::Utc::now().with_timezone(&shanghai).date_naive();
    let limits = execution_limits_batch(codes, today)?;
    let coverage = crate::data_gateway::MarketDataGateway::new().realtime_quote_coverage(codes);
    let partial = coverage.disposition() == crate::data_gateway::QuoteCoverageDisposition::Partial;
    let batch = coverage.require_complete().map_err(|error| {
        let reason = format!("remote realtime quotes: {error}");
        if partial {
            BatchFailure::Isolate(reason)
        } else if error.retryable() {
            BatchFailure::Retryable(reason)
        } else {
            BatchFailure::Unavailable(reason)
        }
    })?;
    let mut quotes = std::collections::HashMap::with_capacity(codes.len());
    for quote in batch.records() {
        let price =
            validate_quote_price(&quote.code, quote.price).map_err(BatchFailure::Isolate)?;
        let (limit_down_price, limit_up_price) =
            limits.get(&quote.code).cloned().ok_or_else(|| {
                BatchFailure::Isolate(format!("realtime quote for {} missing band", quote.code))
            })?;
        if !(price >= limit_down_price && price <= limit_up_price) {
            return Err(BatchFailure::Isolate(format!(
                "remote realtime quote {}: price {price} outside observed band {limit_down_price}..{limit_up_price}",
                quote.code
            )));
        }
        quotes.insert(
            quote.code.clone(),
            ExecutionQuote {
                price,
                limit_down_price,
                limit_up_price,
                observed_at: quote.source_at,
            },
        );
    }
    for code in codes {
        if !quotes.contains_key(code) {
            return Err(BatchFailure::Isolate(format!(
                "realtime quote for {code} missing from complete batch"
            )));
        }
    }
    Ok(quotes)
}

/// provider-observed 观察价带的短缓存：同票同日 300s 内复用。
static OBSERVED_BANDS: once_cell::sync::Lazy<
    std::sync::Mutex<std::collections::HashMap<(String, chrono::NaiveDate), (f64, f64, std::time::Instant)>>,
> = once_cell::sync::Lazy::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
const OBSERVED_BAND_TTL: std::time::Duration = std::time::Duration::from_secs(300);

fn exchange_for_quote_band(code: &str) -> &'static str {
    match code.chars().next() {
        Some('6') => "Shanghai",
        Some('0') | Some('3') => "Shenzhen",
        Some('8') | Some('4') => "Beijing",
        Some('9') if code.starts_with("92") => "Beijing",
        _ => "Shanghai",
    }
}

fn observed_execution_limits(code: &str, date: chrono::NaiveDate) -> Result<(f64, f64), String> {
    let mut limits = observed_execution_limits_batch(&[code.to_owned()], date)?;
    limits
        .remove(code)
        .ok_or_else(|| format!("op67 未返回 {code} 的观察价带"))
}

/// 一次 op67 批量取观察价带（≤50 只/次），带 300s 进程内缓存。
fn observed_execution_limits_batch(
    codes: &[String],
    date: chrono::NaiveDate,
) -> Result<std::collections::HashMap<String, (f64, f64)>, BatchFailure> {
    let mut limits = std::collections::HashMap::with_capacity(codes.len());
    let mut need = Vec::new();
    {
        let cache = OBSERVED_BANDS
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for code in codes {
            match cache.get(&(code.clone(), date)) {
                Some((down, up, at)) if at.elapsed() <= OBSERVED_BAND_TTL => {
                    limits.insert(code.clone(), (*down, *up));
                }
                _ => need.push(code.clone()),
            }
        }
    }
    if need.is_empty() {
        return Ok(limits);
    }
    if need.len() > 50 {
        return Err(BatchFailure::Unavailable(format!(
            "op67 单次最多 50 只，实际 {}",
            need.len()
        )));
    }
    let instruments: Vec<serde_json::Value> = need
        .iter()
        .map(|code| {
            serde_json::json!({
                "exchange": exchange_for_quote_band(code),
                "code": code,
                "asset_class": "Equity",
            })
        })
        .collect();
    let params = serde_json::json!({
        "instruments": instruments,
        "dates": [date.to_string()],
        "include": ["lifecycle", "price_band"],
    });
    let bridge = crate::data_gateway::grpc_source::bridge_for("QualifiedTradingFacts")
        .map_err(|error| BatchFailure::Unavailable(format!("op67 桥不可用: {error}")))?;
    let result = bridge
        .qualified_trading_facts(params)
        .map_err(|error| BatchFailure::Unavailable(format!("op67 查询失败: {error}")))?;
    if !result.diagnostic_blocker.is_empty() {
        return Err(BatchFailure::Unavailable(format!(
            "op67 诊断读取被拒: {}",
            result.diagnostic_blocker
        )));
    }
    let mut cache = OBSERVED_BANDS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    for record in &result.records {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&record.data) else {
            continue;
        };
        let Some(code) = value
            .get("instrument")
            .and_then(|instrument| instrument.get("code"))
            .and_then(serde_json::Value::as_str)
        else {
            continue;
        };
        if !need.iter().any(|wanted| wanted == code) {
            continue;
        }
        let pair = limits_from_observed_fact(&value, code, date).map_err(BatchFailure::Isolate)?;
        limits.insert(code.to_owned(), pair);
        cache.insert((code.to_owned(), date), (pair.0, pair.1, std::time::Instant::now()));
    }
    for code in need {
        if !limits.contains_key(&code) {
            return Err(BatchFailure::Isolate(format!(
                "op67 未返回 {code} 的观察价带"
            )));
        }
    }
    Ok(limits)
}

fn limits_from_observed_fact(
    value: &serde_json::Value,
    code: &str,
    date: chrono::NaiveDate,
) -> Result<(f64, f64), String> {
    use crate::data_gateway::provider_observed_trading_facts::ListingState;
    let fact = crate::data_gateway::provider_observed_trading_facts::parse_fact(value)
        .map_err(|error| format!("op67 记录解析失败: {error}"))?;
    if fact.code != code || fact.date != date.to_string() {
        return Err(format!(
            "op67 记录身份不符: {} {}",
            fact.code, fact.date
        ));
    }
    if fact.listing_state != Some(ListingState::Listed) {
        return Err(format!(
            "op67 {code} 非 listed: {:?}",
            fact.listing_state
        ));
    }
    if !fact.price_band_available() {
        return Err(format!("op67 {code} 缺少 provider 价带"));
    }
    let down = fact
        .limit_down
        .ok_or_else(|| format!("op67 {code} 缺少 limit_down"))?;
    let up = fact
        .limit_up
        .ok_or_else(|| format!("op67 {code} 缺少 limit_up"))?;
    if !(down.is_finite() && up.is_finite() && down > 0.0 && up > down) {
        return Err(format!("op67 {code} 价带非法: {down}..{up}"));
    }
    Ok((down, up))
}

static QUOTE_PROVIDER: OnceLock<Box<dyn QuoteProvider>> = OnceLock::new();

#[cfg(test)]
struct FreshTestQuoteProvider;

#[cfg(test)]
impl QuoteProvider for FreshTestQuoteProvider {
    fn get_execution_quote(&self, _code: &str) -> Result<ExecutionQuote, String> {
        Ok(ExecutionQuote {
            price: 10.0,
            limit_down_price: 9.0,
            limit_up_price: 11.0,
            observed_at: chrono::Utc::now(),
        })
    }
}

/// One shared test-only provider keeps execution tests deterministic without
/// adding a mock/fallback registration path to production builds.
#[cfg(test)]
pub(crate) fn ensure_test_quote_provider() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        register_quote_provider(Box::new(FreshTestQuoteProvider))
            .expect("register one process-wide test quote provider");
    });
}

pub fn register_quote_provider(provider: Box<dyn QuoteProvider>) -> Result<(), String> {
    QUOTE_PROVIDER.set(provider).map_err(|_| {
        "QuoteProvider already registered; runtime replacement is forbidden".to_string()
    })
}

pub fn quote_provider_registered() -> bool {
    QUOTE_PROVIDER.get().is_some()
}

/// Fetch and validate the current price from the registered real provider.
pub fn quote_price(code: &str) -> Result<f64, String> {
    execution_quote(code).map(|quote| quote.price)
}

pub(crate) fn quote_provider() -> Result<&'static dyn QuoteProvider, String> {
    QUOTE_PROVIDER
        .get()
        .map(Box::as_ref)
        .ok_or_else(|| "QuoteProvider is not registered".to_string())
}

pub fn execution_quote(code: &str) -> Result<ExecutionQuote, String> {
    let quote = quote_provider()?.get_execution_quote(code)?;
    quote.check_age(code, chrono::Utc::now())?;
    Ok(quote)
}

/// Configure the only implemented production quote source.
///
/// Unsupported selections are rejected instead of silently downgrading to a
/// no-op or a different source.
pub fn detect_and_register() -> Result<BrokerSource, String> {
    let choice = std::env::var("BROKER_SOURCE").unwrap_or_else(|_| "public".to_string());
    match choice.trim().to_ascii_lowercase().as_str() {
        "" | "public" => {
            register_quote_provider(Box::new(PublicQuoteProvider))?;
            Ok(BrokerSource::PublicData)
        }
        unsupported => Err(format!(
            "BROKER_SOURCE={unsupported} is not implemented; supported value: public"
        )),
    }
}

fn validate_quote_price(code: &str, price: f64) -> Result<f64, String> {
    if price.is_finite() && price > 0.0 {
        Ok(price)
    } else {
        Err(format!("invalid realtime quote for {code}: price={price}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn st_type_mapping_is_stable() {
        assert_eq!(BrokerStType::Normal.as_db_value(), None);
        assert_eq!(BrokerStType::ST.as_db_value(), Some("ST"));
        assert_eq!(BrokerStType::StarST.as_db_value(), Some("*ST"));
        assert_eq!(BrokerStType::from_name("*ST华微"), BrokerStType::StarST);
        assert_eq!(BrokerStType::from_name("ST康美"), BrokerStType::ST);
        assert_eq!(BrokerStType::from_name("浦发银行"), BrokerStType::Normal);
    }

    #[test]
    fn quote_validation_rejects_missing_and_non_finite_prices() {
        for price in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(validate_quote_price("TEST_CODE_000001", price).is_err());
        }
        assert_eq!(validate_quote_price("TEST_CODE_000001", 10.25), Ok(10.25));
    }

    #[test]
    fn source_label_names_the_remote_gateway() {
        assert_eq!(BrokerSource::PublicData.label(), "远端统一实时行情");
    }
}

#[cfg(test)]
mod observed_band_tests {
    use super::*;
    use serde_json::json;

    fn record() -> serde_json::Value {
        json!({
            "date": "2026-11-18",
            "instrument": {"asset_class": "Equity", "code": "001216", "exchange": "Shenzhen"},
            "quality": "provider_observed",
            "source": "tdx-security-metadata",
            "observed_at": "2026-11-18T13:17:36+08:00",
            "source_at": null,
            "listed_on": "2021-10-19",
            "listing_state": "listed",
            "limit_up": 16.92,
            "limit_down": 13.84,
            "price_band_source": "tencent-market-statistics",
            "evidence": {"batch_id": "b1", "observed_at": "1", "provider": "Tdx", "source_at": null},
            "price_band_evidence": {"batch_id": "b2", "observed_at": "2", "provider": "Tencent", "source_at": null}
        })
    }

    #[test]
    fn observed_band_requires_listed_and_provider_band() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 11, 18).unwrap();
        let value = record();
        assert_eq!(limits_from_observed_fact(&value, "001216", date), Ok((13.84, 16.92)));

        let mut suspended = record();
        suspended["listing_state"] = json!("not_yet_listed");
        assert!(limits_from_observed_fact(&suspended, "001216", date).is_err());

        let mut no_band = record();
        no_band["price_band_source"] = json!(null);
        assert!(limits_from_observed_fact(&no_band, "001216", date).is_err());

        assert!(limits_from_observed_fact(&value, "001216", date.succ_opt().unwrap()).is_err());
    }
}
