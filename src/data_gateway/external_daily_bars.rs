//! Windows ExternalV1 同花顺不复权日线。只用于显式区间补缺，不能替代实盘日线准入。

use std::path::Path;

use crate::grpc_client::client::external_historical_read::ExternalHistoricalReadClient;
use crate::grpc_client::external_v1::build_external_historical_bars_query_request;
use crate::market_domain::{AssetClass, Exchange, InstrumentId};

/// ExternalV1 的日线记录 schema。
const BAR_SCHEMA: &str = "magic.market.bar";

/// 一根已归一化的日线。
#[derive(Clone, Debug, PartialEq)]
pub struct ExternalDailyBar {
    pub code: String,
    /// `YYYY-MM-DD`
    pub date: String,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    /// 手（100 股），与 `stock_daily.volume` 同口径。
    pub volume: f64,
    /// 供应商未提供成交额时为 `None`。
    pub amount: Option<f64>,
    /// 交易所口径涨跌幅；上游缺失时为 `None`，不得用 close/prev_close 猜。
    pub pct_chg: Option<f64>,
    pub provider: String,
}

fn f64_field(value: &serde_json::Value, key: &str) -> Result<f64, String> {
    value
        .get(key)
        .and_then(serde_json::Value::as_f64)
        .ok_or_else(|| format!("缺少数值字段 {key}"))
}

fn string_field(value: &serde_json::Value, key: &str) -> Result<String, String> {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("缺少字符串字段 {key}"))
}

/// 解一根日线记录；单日约束在调用方保证。
fn decode_bar_record(code: &str, value: &serde_json::Value) -> Result<ExternalDailyBar, String> {
    let bar_end = string_field(value, "bar_end")?;
    let bar_start = string_field(value, "bar_start")?;
    if bar_start != bar_end {
        return Err(format!("非单日记录: {bar_start}..{bar_end}"));
    }
    let bar = ExternalDailyBar {
        code: code.to_owned(),
        date: bar_end,
        open: f64_field(value, "open")?,
        high: f64_field(value, "high")?,
        low: f64_field(value, "low")?,
        close: f64_field(value, "close")?,
        volume: f64_field(value, "volume")?,
        amount: serde_json::from_value(value["amount"].clone())
            .map_err(|e| format!("amount: {e}"))?,
        pct_chg: serde_json::from_value(value["pct_chg"].clone())
            .map_err(|e| format!("pct_chg: {e}"))?,
        provider: string_field(value, "provider")?,
    };
    if bar.low <= 0.0
        || bar.low > bar.open.min(bar.close)
        || bar.high < bar.open.max(bar.close)
        || bar.volume < 0.0
        || bar.amount.is_some_and(|amount| amount < 0.0)
    {
        return Err(format!("{} 价格或成交量额异常", bar.date));
    }
    Ok(bar)
}

/// 客户端已检查准入、完整性和 HithinkFinance。每行还必须能对应本次请求与批次。
fn decode_bars(
    instrument: &InstrumentId,
    start: chrono::NaiveDate,
    end: chrono::NaiveDate,
    limit: u32,
    result: &crate::grpc_client::envelope::QueryResult,
) -> Result<Vec<ExternalDailyBar>, String> {
    if result.batch_id.trim().is_empty()
        || result.observed_at.trim().is_empty()
        || result.records.len() > limit as usize
    {
        return Err("日线批次缺失或超出请求上限".into());
    }
    let mut bars = Vec::with_capacity(result.records.len());
    let mut seen = std::collections::HashSet::new();
    let requested = serde_json::json!(instrument);
    for record in &result.records {
        if record.schema != BAR_SCHEMA
            || record.schema_version != 1
            || record.content_type != "application/json; charset=utf-8"
        {
            return Err(format!(
                "日线记录格式不符: {} v{}",
                record.schema, record.schema_version
            ));
        }
        let value: serde_json::Value = serde_json::from_slice(&record.data)
            .map_err(|error| format!("记录解码失败: {error}"))?;
        if value["instrument"] != requested
            || value["interval"] != "Day"
            || value["adjustment"] != "Unadjusted"
            || value["batch_id"] != result.batch_id
            || value["observed_at"] != result.observed_at
            || !matches!(
                value["provider"].as_str(),
                Some("Tonghuashun" | "HithinkFinance")
            )
        {
            return Err(format!(
                "{} 日线标的、周期、复权或来源不符",
                instrument.code()
            ));
        }
        let bar = decode_bar_record(instrument.code(), &value)?;
        let day = bar
            .date
            .parse::<chrono::NaiveDate>()
            .map_err(|e| format!("日线日期: {e}"))?;
        if day.to_string() != bar.date
            || value["source_at"] != bar.date
            || !(start..=end).contains(&day)
            || !seen.insert(day)
        {
            return Err(format!("日线来源日不符、越界或重复: {}", bar.date));
        }
        bars.push(bar);
    }
    Ok(bars)
}

/// 拉取某只票 `[start, end]` 窗口内的日线。
///
/// provider 固定为 HithinkFinance：ExternalV1 上只有它同时满足
/// "接受显式日期区间" 与 "返回成交额" 两个条件。Tencent 臂拒绝区间，
/// Tdx 臂要求省略区间，Baidu 臂缺连续性证据——都会被服务端以 Unimplemented 拒绝。
///
/// 失败原因分三类：连接/健康（`connect`）、远端拒绝（`query`）、记录解码。
/// 调用方应当把失败码写进审计，而不是静默重试。
pub async fn fetch_daily_bars_window(
    bundle: &Path,
    exchange: Exchange,
    code: &str,
    start: chrono::NaiveDate,
    end: chrono::NaiveDate,
    limit: u32,
) -> Result<Vec<ExternalDailyBar>, String> {
    let instrument = InstrumentId::new(exchange, code, AssetClass::Equity)
        .map_err(|error| format!("非法标的: {error}"))?;
    let query = build_external_historical_bars_query_request(&instrument, start, end, limit)
        .map_err(|error| format!("构造请求失败: {error:?}"))?;
    let mut reader = ExternalHistoricalReadClient::connect_client_bundle(bundle)
        .await
        .map_err(|error| format!("连接失败: {error}"))?;
    let observation = reader
        .query_once(query)
        .await
        .map_err(|error| format!("查询失败: {error}"))?;
    let result = observation.result.map_err(|e| format!("远端拒绝: {e}"))?;
    decode_bars(&instrument, start, end, limit, &result)
}

/// 6 位代码按统一证券身份解析，只接受当前沪深北 A 股。
pub fn exchange_for_code(code: &str) -> Option<Exchange> {
    let identity = super::instrument_identity::resolve_production_equity(code, None).ok()?;
    identity.require_a_share().ok()?;
    Some(identity.exchange())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_rejects_mislabelled_or_duplicate_data() {
        use crate::grpc_client::envelope::{
            AcquisitionProvenance, CanonicalRecord, QueryAdmission, QueryResult,
        };
        use serde_json::json;
        let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
        let id = InstrumentId::new(Exchange::Shanghai, "600519", AssetClass::Equity).unwrap();
        let row = json!({"instrument":id,"interval":"Day","adjustment":"Unadjusted","provider":"Tonghuashun",
            "batch_id":"one","observed_at":"1798260861","bar_start":day,"bar_end":day,"source_at":day,
            "open":1,"high":2,"low":1,"close":2,"volume":100});
        let mut q = QueryResult {
            admission: QueryAdmission::Admitted,
            complete: true,
            diagnostic_blocker: String::new(),
            selected_provider: "HithinkFinance".into(),
            batch_id: "one".into(),
            observed_at: "1798260861".into(),
            source_at: "unix-ms:1798128000000".into(),
            provenance: AcquisitionProvenance::ExternalMtlsAuthority("grpc-mtls:test".into()),
            records: vec![CanonicalRecord {
                schema: BAR_SCHEMA.into(),
                schema_version: 1,
                content_type: "application/json; charset=utf-8".into(),
                data: serde_json::to_vec(&row).unwrap(),
            }],
        };
        let read = |q: &QueryResult| decode_bars(&id, day, day, 5, q);
        assert_eq!(read(&q).unwrap().len(), 1);
        assert!(decode_bars(&id, day.succ_opt().unwrap(), day.succ_opt().unwrap(), 5, &q).is_err());
        q.records.push(q.records[0].clone());
        assert!(read(&q).is_err());
        q.records.pop();
        for (field, bad) in [
            (
                "instrument",
                json!({"code":"000001","exchange":"Shenzhen","asset_class":"Equity"}),
            ),
            ("batch_id", json!("other")),
            ("adjustment", json!("Forward")),
            ("interval", json!("Minute")),
            ("provider", json!("Tdx")),
            ("source_at", json!("2026-12-24")),
        ] {
            let mut wrong = row.clone();
            wrong[field] = bad;
            q.records[0].data = serde_json::to_vec(&wrong).unwrap();
            assert!(read(&q).is_err(), "{field}");
        }
    }

    #[test]
    fn daily_record_rejects_bad_price_and_volume() {
        let mut value = serde_json::json!({
            "bar_start":"2026-12-25","bar_end":"2026-12-25",
            "open":1.0,"close":2.0,"high":2.0,"low":1.0,"volume":100,"amount":12000.0,
            "provider":"Tonghuashun"
        });
        for (field, bad) in [
            ("high", 1.9),
            ("low", 0.0),
            ("volume", -1.0),
            ("amount", -1.0),
        ] {
            let old = value[field].take();
            value[field] = serde_json::json!(bad);
            assert!(decode_bar_record("600519", &value).is_err(), "{field}");
            value[field] = old;
        }
    }

    #[test]
    fn decode_bar_record_preserves_exchange_pct_chg() {
        let value = serde_json::json!({
            "bar_start": "2026-12-01",
            "bar_end": "2026-12-01",
            "open": 16.2,
            "high": 16.8,
            "low": 16.1,
            "close": 16.63,
            "volume": 12345.0,
            "amount": 20456789.0,
            "pct_chg": 1.34,
            "provider": "HithinkFinance"
        });
        let bar = decode_bar_record("001216", &value).unwrap();
        assert_eq!(bar.pct_chg, Some(1.34));
        assert_eq!(bar.date, "2026-12-01");
    }

    #[test]
    fn decode_bar_record_keeps_missing_pct_chg_as_none() {
        let value = serde_json::json!({
            "bar_start": "2026-12-01",
            "bar_end": "2026-12-01",
            "open": 16.2,
            "high": 16.8,
            "low": 16.1,
            "close": 16.63,
            "volume": 12345.0,
            "amount": 20456789.0,
            "provider": "Tonghuashun",
            "pct_chg": null
        });
        let bar = decode_bar_record("001216", &value).unwrap();
        assert_eq!(bar.pct_chg, None);
    }

    #[test]
    fn exchange_inference_covers_current_a_shares_and_rejects_ambiguous_codes() {
        assert_eq!(exchange_for_code("600396"), Some(Exchange::Shanghai));
        assert_eq!(exchange_for_code("002131"), Some(Exchange::Shenzhen));
        assert_eq!(exchange_for_code("300570"), Some(Exchange::Shenzhen));
        assert_eq!(exchange_for_code("920083"), Some(Exchange::Beijing));
        assert_eq!(exchange_for_code("920522"), Some(Exchange::Beijing));
        assert_eq!(exchange_for_code("830799"), None);
        assert_eq!(exchange_for_code("900901"), None);
        assert_eq!(exchange_for_code("6bad"), None);
    }
}
