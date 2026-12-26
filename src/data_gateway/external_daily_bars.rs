//! Windows ExternalV1 同花顺区间日线及 TDX 文件日线。只用于显式区间补缺，不能替代实盘日线准入。

use std::path::Path;

use crate::grpc_client::client::external_historical_read::ExternalHistoricalReadClient;
use crate::grpc_client::external_v1::{
    build_external_historical_bars_query_request, FileDailyRead,
};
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

// 文件批次明确绑定市场、证券、截止日、根数与本轮观测时间。
fn check_file_batch(
    instrument: &InstrumentId,
    day: chrono::NaiveDate,
    count: u32,
    observed: &str,
    batch: &str,
) -> Result<(), String> {
    let market = match instrument.exchange() {
        Exchange::Shanghai => "sh",
        Exchange::Shenzhen => "sz",
        Exchange::Beijing => "bj",
    };
    let prefix = format!(
        "tdx-day-file:{market}{}:{day}:{count}:{observed}:",
        instrument.code()
    );
    if observed.parse::<u64>().ok().is_some_and(|v| v > 0)
        && batch
            .strip_prefix(&prefix)
            .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        Ok(())
    } else {
        Err(format!("{} TDX 文件批次与请求不符", instrument.code()))
    }
}

fn file_bar(
    instrument: &InstrumentId,
    batch: &str,
    observed: &str,
    value: &serde_json::Value,
) -> Result<ExternalDailyBar, String> {
    if value["instrument"] != serde_json::json!(instrument)
        || value["interval"] != "Day"
        || value["adjustment"] != "Unadjusted"
        || value["batch_id"] != batch
        || value["observed_at"] != observed
        || value["provider"] != "Tdx"
    {
        return Err("TDX 日线身份、口径或批次不符".into());
    }
    let bar = decode_bar_record(instrument.code(), value)?;
    if value["source_at"] != bar.date || bar.volume <= 0.0 || !bar.amount.is_some_and(|v| v > 0.0) {
        return Err(format!("{} TDX 日线来源日或量额无效", instrument.code()));
    }
    Ok(bar)
}

/// 客户端已检查准入、完整性和请求指定的供应商。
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
    let file = result.selected_provider == "Tdx";
    if file {
        if start != end
            || limit != 1
            || result.records.len() != 1
            || result.source_at != end.to_string()
        {
            return Err("TDX 文件日线要求指定交易日唯一一根".into());
        }
        check_file_batch(instrument, end, 1, &result.observed_at, &result.batch_id)?;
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
        if file {
            let bar = file_bar(instrument, &result.batch_id, &result.observed_at, &value)?;
            if bar.date != result.source_at {
                return Err("TDX 文件日线交易日不符".into());
            }
            return Ok(vec![bar]);
        }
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

fn decode_file_outcome(
    instrument: &InstrumentId,
    day: chrono::NaiveDate,
    result: &crate::grpc_client::envelope::QueryResult,
) -> Result<Vec<ExternalDailyBar>, String> {
    let [record] = result.records.as_slice() else {
        return Err("复盘要求唯一一条结果记录".into());
    };
    if record.schema != "magic.market.outcome_daily_bars"
        || record.schema_version != 1
        || record.content_type != "application/json; charset=utf-8"
        || result.source_at != day.to_string()
    {
        return Err("复盘记录格式或截止日期不符".into());
    }
    let value: serde_json::Value =
        serde_json::from_slice(&record.data).map_err(|e| e.to_string())?;
    let digest = string_field(&value, "input_digest_sha256")?;
    if value["instrument"] != serde_json::json!(instrument)
        || value["requested_through"] != result.source_at
        || value["requested_limit"] != 5
        || value["outcome_due_at"] != format!("{day}T15:35:00+08:00")
        || value["algorithm_id"] != "magic.outcome_daily_bars"
        || value["algorithm_revision"] != 1
        || digest.len() != 64
        || !digest.bytes().all(|c| c.is_ascii_hexdigit())
        || result.batch_id != format!("tdx:outcome-daily-bars:{digest}")
    {
        return Err("复盘结果与请求、算法或摘要不符".into());
    }
    let evidence = value["input_evidence"]
        .as_array()
        .filter(|e| e.len() == 1)
        .map(|e| &e[0])
        .ok_or("复盘输入证据不唯一")?;
    let batch = string_field(evidence, "batch_id")?;
    if evidence["source_at"] != result.source_at
        || evidence["observed_at"] != result.observed_at
        || evidence["provider"] != "Tdx"
    {
        return Err("复盘输入来源不符".into());
    }
    check_file_batch(instrument, day, 5, &result.observed_at, &batch)?;
    let rows = value["bars"]
        .as_array()
        .filter(|rows| rows.len() == 5)
        .ok_or("复盘日线不足或超出五根")?;
    let dates = crate::calendar::recent_trading_days(day, 5);
    rows.iter()
        .zip(dates.iter().rev())
        .map(|(row, expected)| {
            let bar = file_bar(instrument, &batch, &result.observed_at, row)?;
            if bar.date != expected.to_string() {
                return Err(format!(
                    "复盘日线日期不符，期望 {expected}，收到 {}",
                    bar.date
                ));
            }
            Ok(bar)
        })
        .collect()
}

/// 拉取某只票的指定日文件记录。
pub async fn fetch_file_day(
    bundle: &Path,
    code: &str,
    day: chrono::NaiveDate,
) -> Result<ExternalDailyBar, String> {
    let mut bars = fetch_file_bars(bundle, code, day, FileDailyRead::Day).await?;
    bars.pop().ok_or_else(|| "TDX 日线为空".into())
}

/// 仅接受以目标日为终点的五根已结算日线。
pub async fn fetch_file_outcome(
    bundle: &Path,
    code: &str,
    day: chrono::NaiveDate,
) -> Result<Vec<ExternalDailyBar>, String> {
    let now = chrono::Utc::now().with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap());
    if now.naive_local() < day.and_hms_opt(15, 35, 0).unwrap() {
        return Err(format!("{day} 复盘尚未到期"));
    }
    fetch_file_bars(bundle, code, day, FileDailyRead::Outcome).await
}

async fn fetch_file_bars(
    bundle: &Path,
    code: &str,
    day: chrono::NaiveDate,
    read: FileDailyRead,
) -> Result<Vec<ExternalDailyBar>, String> {
    let exchange = exchange_for_code(code).ok_or("仅接受当前沪深北 A 股")?;
    let now = chrono::Utc::now().with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap());
    if !crate::calendar::is_trading_day(day)
        || day > crate::calendar::latest_completed_trading_day_at(now.naive_local())
    {
        return Err(format!("交易日无效或尚未收盘 {day}"));
    }
    let instrument =
        InstrumentId::new(exchange, code, AssetClass::Equity).map_err(|e| e.to_string())?;
    let mut reader = ExternalHistoricalReadClient::connect_client_bundle(bundle)
        .await
        .map_err(|e| format!("连接失败: {e}"))?;
    let result = reader
        .query_file(read, &instrument, day)
        .await
        .map_err(|e| format!("TDX 文件查询失败: {e}"))?;
    match read {
        FileDailyRead::Day => decode_bars(&instrument, day, day, 1, &result),
        FileDailyRead::Outcome => decode_file_outcome(&instrument, day, &result),
    }
}

/// 拉取某只票 `[start, end]` 窗口内的日线。
///
/// 区间请求保留同花顺 v1。TDX 文件单日请求须显式选择。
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

/// 归因主路径失败时才使用。终值不具备选股结算凭据，不能写成已准入的实盘窗口。
pub fn attribution_fallback_close(code: &str, day: chrono::NaiveDate) -> Option<f64> {
    use crate::data_gateway::{grpc_source, GatewayError};
    use crate::market_domain::ProviderId;
    let exchange = exchange_for_code(code)?;
    let now = chrono::Utc::now().with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap());
    if let Some(bundle) = std::env::var_os("GRPC_MARKET_CLIENT_BUNDLE")
        .filter(|v| !v.is_empty() && now.naive_local() >= day.and_hms_opt(15, 35, 0).unwrap())
    {
        let result = grpc_source::block_on_gateway(async {
            fetch_file_outcome(Path::new(&bundle), code, day)
                .await
                .map_err(|error| {
                    GatewayError::unavailable(
                        "OutcomeDailyBars",
                        Some(ProviderId::Tdx),
                        false,
                        error,
                    )
                })
        });
        match result {
            Ok(bars) => return bars.last().map(|bar| bar.close),
            Err(error) => {
                log::warn!("[归因] {code} {day} Windows TDX 五日窗口未通过，保留原桥查询: {error}")
            }
        }
    }
    let market = match exchange {
        Exchange::Shanghai => "SH",
        Exchange::Shenzhen => "SZ",
        Exchange::Beijing => "BJ",
    };
    let id = InstrumentId::new(exchange, code, AssetClass::Equity).ok()?;
    let bridge = grpc_source::bridge_for("OutcomeDailyBars").ok()?;
    let fetched = bridge
        .outcome_daily_bars_adaptive(
            id,
            market.into(),
            code.into(),
            5,
            5,
            day - chrono::Duration::days(5),
        )
        .ok()?;
    let date = day.to_string();
    fetched
        .batch
        .records()
        .iter()
        .find(|bar| bar.bar_start() == date)
        .map(|bar| bar.close().get())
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
    fn tdx_file_day_is_exact_and_bound_to_the_requested_security() {
        use crate::grpc_client::envelope::{
            AcquisitionProvenance, CanonicalRecord, QueryAdmission, QueryResult,
        };
        use serde_json::json;
        let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
        let id = InstrumentId::new(Exchange::Beijing, "920008", AssetClass::Equity).unwrap();
        let batch = format!(
            "tdx-day-file:bj920008:2026-12-25:1:1798302185:{}",
            "d".repeat(64)
        );
        let row = json!({"instrument":id,"interval":"Day","adjustment":"Unadjusted","provider":"Tdx",
            "batch_id":batch,"observed_at":"1798302185","bar_start":day,"bar_end":day,"source_at":day,
            "open":14.6,"high":14.6,"low":13.57,"close":13.62,"volume":4689.77,"amount":6501530.5});
        let mut q = QueryResult {
            admission: QueryAdmission::Admitted,
            complete: true,
            diagnostic_blocker: String::new(),
            selected_provider: "Tdx".into(),
            batch_id: batch,
            observed_at: "1798302185".into(),
            source_at: day.to_string(),
            provenance: AcquisitionProvenance::ExternalMtlsAuthority("grpc-mtls:test".into()),
            records: vec![CanonicalRecord {
                schema: BAR_SCHEMA.into(),
                schema_version: 1,
                content_type: "application/json; charset=utf-8".into(),
                data: serde_json::to_vec(&row).unwrap(),
            }],
        };
        let read = |q: &QueryResult| decode_bars(&id, day, day, 1, q);
        let bars = read(&q).unwrap();
        assert_eq!(bars[0].volume, 4689.77);
        assert_eq!(bars[0].pct_chg, None);
        assert!(decode_bars(&id, day, day, 5, &q).is_err());
        for (key, v) in [
            ("provider", json!("Tonghuashun")),
            ("source_at", json!("2026-12-24")),
            ("amount", json!(null)),
            ("volume", json!(0)),
        ] {
            let mut bad = row.clone();
            bad[key] = v;
            q.records[0].data = serde_json::to_vec(&bad).unwrap();
            assert!(read(&q).is_err(), "{key}");
        }
        q.batch_id = q.batch_id.replace("bj920008", "sh600519");
        let mut bad = row.clone();
        bad["batch_id"] = json!(q.batch_id);
        q.records[0].data = serde_json::to_vec(&bad).unwrap();
        assert!(read(&q).is_err());
        q.records.clear();
        assert!(read(&q).is_err());
    }

    #[test]
    fn outcome_requires_exact_window_and_file_evidence() {
        use crate::grpc_client::envelope::{
            AcquisitionProvenance, CanonicalRecord, QueryAdmission, QueryResult,
        };
        use serde_json::json;
        let id = InstrumentId::new(Exchange::Shanghai, "600519", AssetClass::Equity).unwrap();
        let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
        let file = format!(
            "tdx-day-file:sh600519:2026-12-25:5:1798302137:{}",
            "a".repeat(64)
        );
        let bars: Vec<_> = (21..=25).map(|n| {
            let date=format!("2026-12-{n}");
            json!({"instrument":id,"interval":"Day","adjustment":"Unadjusted","provider":"Tdx",
                "batch_id":file,"observed_at":"1798302137","bar_start":date,"bar_end":date,"source_at":date,
                "open":10,"high":12,"low":9,"close":11,"volume":100,"amount":110000})
        }).collect();
        let digest = "b".repeat(64);
        let data = json!({"instrument":id,"requested_through":day,"requested_limit":5,
            "outcome_due_at":"2026-12-25T15:35:00+08:00","bars":bars,
            "algorithm_id":"magic.outcome_daily_bars","algorithm_revision":1,"input_digest_sha256":digest,
            "input_evidence":[{"provider":"Tdx","source_at":day,"observed_at":"1798302137","batch_id":file}]});
        let mut q = QueryResult {
            admission: QueryAdmission::Admitted,
            complete: true,
            diagnostic_blocker: String::new(),
            selected_provider: "Tdx".into(),
            batch_id: format!("tdx:outcome-daily-bars:{digest}"),
            observed_at: "1798302137".into(),
            source_at: day.to_string(),
            provenance: AcquisitionProvenance::ExternalMtlsAuthority("grpc-mtls:test".into()),
            records: vec![CanonicalRecord {
                schema: "magic.market.outcome_daily_bars".into(),
                schema_version: 1,
                content_type: "application/json; charset=utf-8".into(),
                data: serde_json::to_vec(&data).unwrap(),
            }],
        };
        let read = |q: &QueryResult| decode_file_outcome(&id, day, q);
        let ok = read(&q).unwrap();
        assert_eq!(ok.len(), 5);
        assert_eq!(ok[4].date, "2026-12-25");
        for (key, bad) in [
            ("/requested_through", json!("2026-12-24")),
            ("/requested_limit", json!(4)),
            ("/input_evidence/0/provider", json!("Tencent")),
            ("/bars/2/batch_id", json!("other")),
            ("/input_digest_sha256", json!("a".repeat(64))),
            ("/bars/2", bars[1].clone()),
            ("/bars/4", bars[3].clone()),
            ("/bars", json!([])),
            ("/outcome_due_at", json!("2026-12-27T15:35:00+08:00")),
        ] {
            let mut wrong = data.clone();
            *wrong.pointer_mut(key).unwrap() = bad;
            q.records[0].data = serde_json::to_vec(&wrong).unwrap();
            assert!(read(&q).is_err(), "{key}");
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
