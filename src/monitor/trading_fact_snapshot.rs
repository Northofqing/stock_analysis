//! op 67 价格带每日落库（P1.3, 2026-10-17）。
//!
//! ## 为什么必须每日落库
//!
//! 对端明确：`price_band` 只在**观测快照日**有值（行情快照本身不携带历史价格带）。
//! 也就是说「今天不查，昨天的价格带就永久拿不到」——不能等用的时候再查。
//!
//! ## 存什么、不存什么
//!
//! 存：code / trade_date / 来源 / listing_state / listed_on / limit_up / limit_down /
//!     price_band_source / evidence_batch / observed_at。
//! 不存：任何推导值。非快照日 `limit_up/limit_down` 保持 NULL（BR-222）。
//!
//! ## 与权威模型的边界
//!
//! 这里落的是 **provider-observed 观察值**（`quality` 恒 `provider_observed`），
//! 不是 `trading_facts_authority` 的权威证明。消费方必须看 `quality` 字段区分。

use std::collections::BTreeSet;

use diesel::prelude::*;
use diesel::sql_types::Text;
use serde_json::{json, Value};

use crate::data_gateway::grpc_source;
use crate::data_gateway::instrument_identity::resolve_production_equity;
use crate::data_gateway::provider_observed_trading_facts::{self, ProviderObservedTradingFact};
use crate::database::DatabaseManager;
use crate::grpc_client::envelope::{QueryAdmission, QueryResult};
use crate::market_domain::InstrumentId;

/// op 67 的 instruments 上限（对端清单 §1.2）。
const MAX_INSTRUMENTS_PER_QUERY: usize = 50;

#[derive(Debug, Default, Clone)]
pub struct SnapshotReport {
    pub targets: usize,
    pub queried: usize,
    pub persisted: usize,
    pub without_price_band: usize,
    pub errors: Vec<String>,
}

impl SnapshotReport {
    pub fn log(&self) {
        log::info!(
            "[价格带落库] targets={} queried={} persisted={} without_price_band={}",
            self.targets,
            self.queried,
            self.persisted,
            self.without_price_band
        );
        for error in &self.errors {
            log::warn!("[价格带落库] {error}");
        }
    }
}

pub fn create_schema(conn: &mut SqliteConnection) -> Result<(), String> {
    diesel::sql_query(
        "CREATE TABLE IF NOT EXISTS trading_fact_snapshot (\
            code TEXT NOT NULL,\
            trade_date TEXT NOT NULL,\
            quality TEXT NOT NULL,\
            source TEXT NOT NULL,\
            listing_state TEXT,\
            listed_on TEXT,\
            limit_up REAL,\
            limit_down REAL,\
            price_band_source TEXT,\
            evidence_batch TEXT,\
            observed_at TEXT NOT NULL,\
            recorded_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,\
            PRIMARY KEY (code, trade_date)\
        )",
    )
    .execute(conn)
    .map_err(|e| format!("create trading_fact_snapshot: {e}"))?;
    Ok(())
}

/// 标的集合 = 当日 active tickets + 当前实际持仓。
fn collect_target_codes(conn: &mut SqliteConnection) -> Result<Vec<String>, String> {
    #[derive(QueryableByName)]
    struct CodeRow {
        #[diesel(sql_type = Text)]
        code: String,
    }

    let mut codes: BTreeSet<String> = BTreeSet::new();

    let ticket_rows: Vec<CodeRow> =
        diesel::sql_query("SELECT code FROM ticket_lifecycle WHERE close_date IS NULL")
            .load(conn)
            .map_err(|e| format!("读取活跃票据失败: {e}"))?;
    for row in ticket_rows {
        codes.insert(row.code);
    }

    for position in crate::portfolio::load_positions()? {
        codes.insert(position.code);
    }

    Ok(codes.into_iter().collect())
}

/// 组合响应的价格带证据有自己的供应商和批次，按证券、交易日和观测时间关联。
fn parse_snapshot_batch(
    result: &QueryResult,
    requested: &[InstrumentId],
    trade_date: &str,
) -> Result<Vec<ProviderObservedTradingFact>, String> {
    if result.admission != QueryAdmission::Admitted
        || !result.diagnostic_blocker.is_empty()
        || !result.complete
        || result.selected_provider != "Composition"
        || result.observed_at.trim().is_empty()
        || result.records.len() != requested.len()
    {
        return Err(format!(
            "价格带未准入或响应不完整 provider={} complete={} records={}/{} blocker={}",
            result.selected_provider,
            result.complete,
            result.records.len(),
            requested.len(),
            result.diagnostic_blocker
        ));
    }
    let mut pending: std::collections::HashSet<_> = requested.iter().collect();
    let mut facts = Vec::with_capacity(requested.len());
    for record in &result.records {
        if record.schema != "magic.market.qualified_trading_fact"
            || record.schema_version != 1
            || record.content_type != "application/json; charset=utf-8"
        {
            return Err(format!(
                "价格带记录格式不符: {} v{}",
                record.schema, record.schema_version
            ));
        }
        let value: Value = serde_json::from_slice(&record.data).map_err(|e| e.to_string())?;
        let fact =
            provider_observed_trading_facts::parse_fact(&value).map_err(|e| e.to_string())?;
        let id: InstrumentId =
            serde_json::from_value(value["instrument"].clone()).map_err(|e| e.to_string())?;
        if !pending.remove(&id) || fact.date != trade_date || fact.observed_at != result.observed_at
        {
            return Err(format!(
                "{} {} 标的重复、未请求或观测不匹配",
                fact.code, fact.date
            ));
        }
        if let Some(evidence) = &fact.price_band_evidence {
            let source = evidence.source_at.as_deref().ok_or("价格带缺少来源时间")?;
            let instant = crate::data_gateway::parse_evidence_instant(
                "QualifiedTradingFacts",
                crate::market_domain::ProviderId::Tencent,
                "price_band_evidence.source_at",
                source,
            )
            .map_err(|e| e.to_string())?;
            let day = instant
                .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
                .date_naive();
            if day.to_string() != trade_date
                || evidence.batch_id.trim().is_empty()
                || evidence.provider != "Tencent"
                || fact.price_band_source
                    != Some(
                        provider_observed_trading_facts::TradingFactSource::TencentMarketStatistics,
                    )
            {
                return Err(format!("{} 价格带来源或交易日不符: {source}", fact.code));
            }
        }
        facts.push(fact);
    }
    Ok(facts)
}

pub async fn refresh_daily_snapshots(
    db: &DatabaseManager,
    trade_date: &str,
) -> Result<SnapshotReport, String> {
    let mut report = SnapshotReport::default();

    let codes = {
        let mut conn = db.get_conn().map_err(|e| e.to_string())?;
        // 懒建表：本模块不属于 database::init 的建表清单（避免 monitor→database 反向依赖）
        create_schema(&mut *conn)?;
        collect_target_codes(&mut conn)?
    };
    report.targets = codes.len();
    if codes.is_empty() {
        return Ok(report);
    }

    let bridge = grpc_source::bridge_for("QualifiedTradingFacts")
        .map_err(|e| format!("grpc bridge unavailable: {e}"))?;

    let mut targets = Vec::with_capacity(codes.len());
    for code in codes {
        match resolve_production_equity(&code, None) {
            Ok(identity) => targets.push(identity.instrument().clone()),
            Err(error) => report.errors.push(format!("标的 {code} 无法识别: {error}")),
        }
    }
    for instruments in targets.chunks(MAX_INSTRUMENTS_PER_QUERY) {
        let params = json!({
            "instruments": instruments,
            "dates": [trade_date],
            "include": ["lifecycle", "price_band"],
        });

        let result = match bridge.qualified_trading_facts_async(params).await {
            Ok(result) => result,
            Err(error) => {
                report
                    .errors
                    .push(format!("查询失败 ({}..): {error}", instruments[0].code()));
                continue;
            }
        };
        let facts = match parse_snapshot_batch(&result, instruments, trade_date) {
            Ok(facts) => facts,
            Err(error) => {
                report
                    .errors
                    .push(format!("{}.. {error}", instruments[0].code()));
                continue;
            }
        };
        report.queried += facts.len();
        let mut conn = db.get_conn().map_err(|e| e.to_string())?;
        match conn.transaction(|conn| facts.iter().try_for_each(|fact| persist(conn, fact))) {
            Ok(()) => {
                report.persisted += facts.len();
                report.without_price_band +=
                    facts.iter().filter(|f| !f.price_band_available()).count();
            }
            Err(error) => report
                .errors
                .push(format!("{}.. 批量落库失败: {error}", instruments[0].code())),
        }
    }

    Ok(report)
}

fn persist(
    conn: &mut SqliteConnection,
    fact: &ProviderObservedTradingFact,
) -> diesel::QueryResult<()> {
    let quality = match fact.quality {
        provider_observed_trading_facts::TradingFactQuality::ProviderObserved => {
            "provider_observed"
        }
    };
    let listing_state = fact.listing_state.map(|state| match state {
        provider_observed_trading_facts::ListingState::Listed => "listed",
        provider_observed_trading_facts::ListingState::NotYetListed => "not_yet_listed",
        provider_observed_trading_facts::ListingState::Unknown => "unknown",
    });
    let evidence_batch = fact
        .price_band_evidence
        .as_ref()
        .map(|evidence| evidence.batch_id.as_str());

    diesel::sql_query(
        "INSERT INTO trading_fact_snapshot (\
            code, trade_date, quality, source, listing_state, listed_on,\
            limit_up, limit_down, price_band_source, evidence_batch, observed_at\
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)\
         ON CONFLICT(code, trade_date) DO UPDATE SET \
            quality=excluded.quality,\
            source=excluded.source,\
            listing_state=excluded.listing_state,\
            listed_on=excluded.listed_on,\
            limit_up=excluded.limit_up,\
            limit_down=excluded.limit_down,\
            price_band_source=excluded.price_band_source,\
            evidence_batch=excluded.evidence_batch,\
            observed_at=excluded.observed_at,\
            recorded_at=CURRENT_TIMESTAMP",
    )
    .bind::<Text, _>(&fact.code)
    .bind::<Text, _>(&fact.date)
    .bind::<Text, _>(quality)
    .bind::<Text, _>(fact.source.as_str())
    .bind::<diesel::sql_types::Nullable<Text>, _>(listing_state)
    .bind::<diesel::sql_types::Nullable<Text>, _>(fact.listed_on.as_deref())
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Double>, _>(fact.limit_up)
    .bind::<diesel::sql_types::Nullable<diesel::sql_types::Double>, _>(fact.limit_down)
    .bind::<diesel::sql_types::Nullable<Text>, _>(
        fact.price_band_source.map(|source| source.as_str()),
    )
    .bind::<diesel::sql_types::Nullable<Text>, _>(evidence_batch)
    .bind::<Text, _>(&fact.observed_at)
    .execute(conn)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchange_infers_shanghai_for_6_and_shenzhen_for_0_or_3() {
        use crate::market_domain::Exchange;
        for (code, exchange) in [
            ("600396", Exchange::Shanghai),
            ("000813", Exchange::Shenzhen),
            ("300750", Exchange::Shenzhen),
            ("920522", Exchange::Beijing),
        ] {
            assert_eq!(
                resolve_production_equity(code, None)
                    .unwrap()
                    .instrument()
                    .exchange(),
                exchange
            );
        }
        assert!(resolve_production_equity("830799", None).is_err());
    }

    #[test]
    fn price_band_binds_the_entire_request_and_source_day() {
        use crate::grpc_client::envelope::{AcquisitionProvenance, CanonicalRecord};
        let id = resolve_production_equity("600519", None).unwrap();
        let day = "2026-12-25";
        let observed = "2026-12-26T12:54:37+08:00";
        let row = json!({"instrument":id.instrument(),"date":day,"quality":"provider_observed",
            "source":"tdx-security-metadata","observed_at":observed,
            "limit_down":9.0,"limit_up":11.0,"price_band_source":"tencent-market-statistics",
            "price_band_evidence":{"provider":"Tencent","source_at":"2026-12-25T16:14:44+08:00",
                "observed_at":"1798260877","batch_id":"inner"}});
        let mut q = QueryResult {
            admission: QueryAdmission::Admitted,
            diagnostic_blocker: String::new(),
            selected_provider: "Composition".into(),
            batch_id: "outer".into(),
            observed_at: observed.into(),
            source_at: String::new(),
            complete: true,
            provenance: AcquisitionProvenance::ExternalMtlsAuthority("grpc-mtls:test".into()),
            records: vec![CanonicalRecord {
                schema: "magic.market.qualified_trading_fact".into(),
                schema_version: 1,
                content_type: "application/json; charset=utf-8".into(),
                data: serde_json::to_vec(&row).unwrap(),
            }],
        };
        let requested = std::slice::from_ref(id.instrument());
        let parse = |q: &QueryResult| parse_snapshot_batch(q, requested, day);
        assert_eq!(parse(&q).unwrap()[0].limit_up, Some(11.0));
        let other = resolve_production_equity("000001", None).unwrap();
        assert!(parse_snapshot_batch(&q, std::slice::from_ref(other.instrument()), day).is_err());
        assert!(parse_snapshot_batch(&q, requested, "2026-12-24").is_err());
        q.records.push(q.records[0].clone());
        assert!(parse_snapshot_batch(
            &q,
            &[id.instrument().clone(), other.instrument().clone()],
            day
        )
        .is_err());
        q.records.pop();
        q.complete = false;
        assert!(parse(&q).is_err());
        q.complete = true;
        let mut wrong = row.clone();
        wrong["price_band_evidence"]["source_at"] = json!("2026-12-24T15:00:00+08:00");
        q.records[0].data = serde_json::to_vec(&wrong).unwrap();
        assert!(parse(&q).is_err());
        let mut missing = row;
        for key in [
            "price_band_evidence",
            "price_band_source",
            "limit_up",
            "limit_down",
        ] {
            missing[key] = Value::Null;
        }
        q.records[0].data = serde_json::to_vec(&missing).unwrap();
        assert!(!parse(&q).unwrap()[0].price_band_available());
    }
}
