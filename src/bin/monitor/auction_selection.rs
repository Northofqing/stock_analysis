//! P-02 开盘前观察名单。只记录竞价终态，不产生订单、推送或入池记录。
use chrono::{DateTime, NaiveDate, Utc};
use diesel::prelude::*;
use diesel::sql_types::{Double, Text};
use std::{
    io::Write,
    path::{Path, PathBuf},
};
use stock_analysis::{
    calendar,
    data_gateway::{
        current_auction_observations::{
            AuctionStage, CurrentAuctionObservation, CurrentAuctionRequest,
        },
        GatewayBatch,
    },
    database::DatabaseManager,
    market_domain::EvidenceTimestamp,
    risk::env_guard::{current_env, TradingEnv},
};

// 与观察池 op 61 的已验证请求规模相同。Live 仍保留原单次请求。
const FINAL_CHUNK: usize = 50;
type Part = (GatewayBatch<CurrentAuctionObservation>, DateTime<Utc>);

pub(super) struct Round {
    parts: Vec<Part>,
}

impl Round {
    pub(super) fn id(&self, day: NaiveDate) -> String {
        format!("{day}-{}", self.parts.last().unwrap().1.timestamp_micros())
    }

    pub(super) fn records(&self) -> impl Iterator<Item = &CurrentAuctionObservation> {
        self.parts.iter().flat_map(|(batch, _)| batch.records())
    }
}

fn final_record(obs: &CurrentAuctionObservation) -> bool {
    obs.requested_stage == AuctionStage::Final
        && obs.data_status == "final"
        && matches!(obs.auction_phase.as_str(), "matched" | "closed")
}

/// 上游最多领先一秒时暂存整轮，不能提前发布，也不改写原始接收时间。
fn clock_check(
    received: DateTime<Utc>,
    observed: EvidenceTimestamp,
    checked: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<bool, String> {
    let instant = |v: DateTime<Utc>| {
        EvidenceTimestamp::parse_instant(&v.to_rfc3339()).map_err(|e| e.to_string())
    };
    if observed > instant(received + chrono::Duration::seconds(1))?
        || observed >= instant(end)?
        || checked >= end
        || checked < received
    {
        return Err(format!(
            "观测越界或时钟偏差过大 received={received} checked={checked}"
        ));
    }
    Ok(observed <= instant(checked)?)
}

/// 全量请求已验证证券唯一，网关按片校验响应覆盖。每次调用只用本轮的原生批次。
pub(super) async fn fetch_round<F, Fut>(
    day: NaiveDate,
    request: &CurrentAuctionRequest,
    mut fetch: F,
) -> Result<Round, String>
where
    F: FnMut(CurrentAuctionRequest) -> Fut,
    Fut: std::future::Future<Output = Result<Part, String>>,
{
    let size = if request.stage() == AuctionStage::Final {
        FINAL_CHUNK
    } else {
        request.instruments().len()
    };
    let mut parts = Vec::new();
    let mut pending = Vec::new();
    for (index, chunk) in request.instruments().chunks(size).enumerate() {
        let part = CurrentAuctionRequest::new(chunk.to_vec(), request.stage())
            .map_err(|e| e.to_string())?;
        let (batch, received) = fetch(part)
            .await
            .map_err(|e| format!("op 61 片 {}: {e}", index + 1))?;
        if request.stage() == AuctionStage::Final {
            let start = day.and_hms_opt(1, 25, 0).unwrap().and_utc();
            let end = day.and_hms_opt(1, 30, 0).unwrap().and_utc();
            let parse = |s: &str| EvidenceTimestamp::parse_instant(s).map_err(|e| e.to_string());
            let earliest = parse(&start.to_rfc3339())?;
            let observed = parse(&batch.evidence().observed_at)?;
            let mut newest = observed;
            if !(start..end).contains(&received) || observed < earliest {
                return Err(format!(
                    "op 61 片 {} 超出终态窗口 observed={} received={received}",
                    index + 1,
                    batch.evidence().observed_at
                ));
            }
            for obs in batch.records() {
                let at = parse(obs.evidence.observed_at())?;
                if (!final_record(obs) && obs.data_status != "suspended") || at < earliest {
                    return Err(format!("op 61 片 {} 终态未齐", index + 1));
                }
                newest = newest.max(at);
            }
            if !clock_check(received, newest, received, end).map_err(|e| {
                format!(
                    "op 61 片 {} observed={} {e}",
                    index + 1,
                    batch.evidence().observed_at
                )
            })? {
                pending.push((index, received, newest, end));
            }
            // 上游曾在 09:25:28 才补齐量比。初段缺值等下一轮，不能用高开榜锁死全天。
            // 40 秒后仍缺值则按原合同展示，选股仍剔除，保留停牌和缺值证据。
            if received < start + chrono::Duration::seconds(40)
                && (batch.is_verified_empty()
                    || batch.records().iter().any(|obs| {
                        obs.data_status != "suspended"
                            && !obs.auction_volume_ratio.is_some_and(|r| r > 0.0)
                    }))
            {
                return Err(format!("op 61 片 {} 量比未就绪，等待下轮", index + 1));
            }
        }
        parts.push((batch, received));
    }
    if parts.iter().any(|(b, _)| b.is_verified_empty())
        && parts.iter().any(|(b, _)| !b.is_verified_empty())
    {
        return Err("op 61 终态部分分片为空，整轮不发布".into());
    }
    // 所有片共享一次有界等待，跨 09:30 或回拨则整轮拒绝。
    if let Some((_, last, _, _)) = pending.last() {
        let remaining = *last + chrono::Duration::seconds(1) - Utc::now();
        if let Ok(delay) = remaining.to_std() {
            tokio::time::sleep(delay.min(std::time::Duration::from_secs(1))).await;
        }
        let checked = Utc::now();
        for (index, received, observed, end) in pending {
            if !clock_check(received, observed, checked, end)? {
                return Err(format!("op 61 片 {} 复核时观测仍在未来", index + 1));
            }
            log::info!(
                "[竞价选股] 片 {} 时钟复核 observed={} received={received} checked={checked}",
                index + 1,
                parts[index].0.evidence().observed_at
            );
        }
    }
    Ok(Round { parts })
}

#[derive(serde::Serialize)]
struct Candidate<'a> {
    code: &'a str,
    batch_id: &'a str,
    name: Option<&'a str>,
    observed_at: &'a str,
    phase: &'a str,
    status: &'a str,
    price: Option<f64>,
    gap_pct: Option<f64>,
    ratio: Option<f64>,
    rank: Option<usize>,
    reason: &'static str,
    ma20: Option<f64>,
    ma60: Option<f64>,
    trend: &'static str,
    selected: bool,
    history: Vec<(String, f64, String)>,
}

fn select<'a>(
    day: NaiveDate,
    received: DateTime<Utc>,
    batch: &'a Round,
    conn: Option<&mut SqliteConnection>,
) -> Result<Vec<Candidate<'a>>, String> {
    // 北京时间 09:25 至 09:30 前。op61 不提供源时刻，观测时刻不可冒充源时刻。
    let start = day.and_hms_opt(1, 25, 0).unwrap().and_utc();
    let end = day.and_hms_opt(1, 30, 0).unwrap().and_utc();
    if !(start..end).contains(&received) || !calendar::verified_a_share_trading_day(day)? {
        return Err("不在交易日竞价终态窗口".into());
    }
    let parse = |value: &str| EvidenceTimestamp::parse_instant(value).map_err(|e| e.to_string());
    let earliest = parse(&start.to_rfc3339())?;
    let mut rows = Vec::new();
    for obs in batch.records() {
        let reason = if obs.data_status == "suspended" {
            "suspended"
        } else if !final_record(obs) {
            "not_final"
        } else if parse(obs.evidence.observed_at())? < earliest {
            "stale_observation"
        } else if !obs.auction_price.is_some_and(|v| v > 0.0) {
            "invalid_price"
        } else if obs.auction_pct.is_none() {
            "missing_gap"
        } else {
            match obs.auction_volume_ratio {
                None => "missing_ratio",
                Some(v) if v <= 0.0 => "invalid_ratio",
                Some(v) if v < 5.0 => "below_threshold",
                Some(_) => "qualified",
            }
        };
        rows.push(Candidate {
            code: obs.instrument.code(),
            batch_id: obs.evidence.batch_id(),
            name: obs.name.as_deref(),
            observed_at: obs.evidence.observed_at(),
            phase: &obs.auction_phase,
            status: &obs.data_status,
            price: obs.auction_price,
            gap_pct: obs.auction_pct,
            ratio: obs.auction_volume_ratio,
            reason,
            rank: None,
            ma20: None,
            ma60: None,
            trend: "not_evaluated",
            selected: false,
            history: Vec::new(),
        });
    }
    // 此时还没有推送 ID。原始量比不封顶，同值以代码打破平局。先定排名，趋势否决后不递补。
    rows.sort_by(
        |a, b| match (a.reason == "qualified", b.reason == "qualified") {
            (true, true) => b
                .ratio
                .unwrap()
                .total_cmp(&a.ratio.unwrap())
                .then(a.code.cmp(b.code)),
            (false, false) => a.code.cmp(b.code),
            (left, right) => right.cmp(&left),
        },
    );
    let previous = calendar::verified_prev_a_share_trading_day(day)?.to_string();
    let count = rows.iter().take_while(|r| r.reason == "qualified").count();
    let eligible = &mut rows[..count];
    for (i, row) in eligible.iter_mut().enumerate() {
        row.rank = Some(i + 1);
        row.trend = "history_unavailable";
    }
    if let Some(db) = conn.filter(|_| count > 0) {
        if let Err(e) = db.transaction(|db| evaluate_trend(db, &previous, eligible)) {
            // 保留原始排名，不混用查询中断前后的均线。
            log::warn!("[竞价选股] 均线不可用，保留量比名单: {e}");
            for row in eligible {
                row.history.clear();
                row.ma20 = None;
                row.ma60 = None;
                row.trend = "history_unavailable";
                row.selected = false;
            }
        }
    }
    Ok(rows)
}

fn evaluate_trend(
    db: &mut SqliteConnection,
    previous: &str,
    eligible: &mut [Candidate<'_>],
) -> QueryResult<()> {
    #[derive(QueryableByName)]
    struct Bar {
        #[diesel(sql_type=Text)]
        date: String,
        #[diesel(sql_type=Double)]
        close: f64,
        #[diesel(sql_type=Text)]
        updated_at: String,
    }
    for (i, row) in eligible.iter_mut().enumerate() {
        let bars = diesel::sql_query(
            "SELECT date,close,updated_at FROM stock_daily WHERE code=? AND date<=?
             AND is_suspended=0 AND volume>0 AND close>0 ORDER BY date DESC LIMIT 60",
        )
        .bind::<Text, _>(row.code)
        .bind::<Text, _>(previous)
        .load::<Bar>(db)?;
        if bars.len() != 60 || bars[0].date != previous || bars.iter().any(|b| !b.close.is_finite())
        {
            row.trend = "insufficient_history";
            continue;
        }
        let ma20 = bars[..20].iter().map(|b| b.close).sum::<f64>() / 20.0;
        let ma60 = bars.iter().map(|b| b.close).sum::<f64>() / 60.0;
        row.history = bars
            .into_iter()
            .map(|b| (b.date, b.close, b.updated_at))
            .collect();
        row.ma20 = Some(ma20);
        row.ma60 = Some(ma60);
        // 只评价盘前名单。此价格不是开盘后的可执行报价。
        let weak = row.price.unwrap() < ma60 && ma20 < ma60;
        row.trend = if weak { "weak" } else { "pass" };
        row.selected = i < 2 && !weak;
    }
    Ok(())
}

pub(super) fn snapshot_path(day: NaiveDate) -> PathBuf {
    crate::runtime_data_path(current_env() == TradingEnv::Test, "auction_selection")
        .join(format!("{day}.json"))
}

/// 先写完整临时文件，再用同目录硬链接一次性发布，重启和并发都不覆盖已有名单。
fn publish_once(path: &Path, bytes: &[u8]) -> std::io::Result<bool> {
    let tmp = path.with_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        Utc::now().timestamp_micros()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        match std::fs::hard_link(&tmp, path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    })();
    if let Err(e) = std::fs::remove_file(tmp) {
        log::warn!("[竞价选股] 临时文件清理失败: {e}");
    }
    result
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum FinalAction {
    ObserveOnly,
    Dispatch,
}

/// 终态采集和投递独立重试，任一成功都不能替另一项推进游标。
pub(super) fn final_action(
    now: chrono::NaiveDateTime,
    pushed: Option<NaiveDate>,
    path: &Path,
) -> Option<FinalAction> {
    let window = chrono::NaiveTime::from_hms_opt(9, 25, 0).unwrap()
        ..chrono::NaiveTime::from_hms_opt(9, 30, 0).unwrap();
    if !window.contains(&now.time()) || !calendar::is_trading_day(now.date()) {
        return None;
    }
    if pushed != Some(now.date()) {
        Some(FinalAction::Dispatch)
    } else if !path.exists() {
        Some(FinalAction::ObserveOnly)
    } else {
        None
    }
}

pub(super) fn observe(day: NaiveDate, request: CurrentAuctionRequest, batch: Round) {
    let received = batch.parts.last().unwrap().1;
    if request.stage() != AuctionStage::Final || snapshot_path(day).exists() {
        return;
    }
    // 不让历史查询或文件 I/O 拖延竞价推送。
    tokio::task::spawn_blocking(move || {
        if let Err(error) = freeze(day, received, &request, &batch) {
            log::warn!("[竞价选股] 终态观察未记录 date={day}: {error}");
        }
    });
}

fn freeze(
    day: NaiveDate,
    received: DateTime<Utc>,
    request: &CurrentAuctionRequest,
    batch: &Round,
) -> Result<(), String> {
    let path = snapshot_path(day);
    let mut connection = DatabaseManager::try_get().and_then(|db| match db.get_conn() {
        Ok(conn) => Some(conn),
        Err(error) => {
            log::warn!("[竞价选股] 日线连接不可用: {error}");
            None
        }
    });
    let rows = select(day, received, batch, connection.as_deref_mut())?;
    drop(connection);
    write_snapshot(&path, request, batch, &rows, received, Utc::now())
}

fn write_snapshot(
    path: &Path,
    request: &CurrentAuctionRequest,
    batch: &Round,
    rows: &[Candidate<'_>],
    received: DateTime<Utc>,
    frozen: DateTime<Utc>,
) -> Result<(), String> {
    // 已经限定在北京时间 09:25 至 09:30，UTC 与本地日期相同。
    let day = received.date_naive();
    if frozen < received || frozen >= day.and_hms_opt(1, 30, 0).unwrap().and_utc() {
        return Err("名单计算越过开盘时间，放弃迟到样本".into());
    }
    let top2: Vec<_> = rows
        .iter()
        .filter(|r| r.rank.is_some())
        .take(2)
        .map(|r| r.code)
        .collect();
    let trend_top2: Vec<_> = rows.iter().filter(|r| r.selected).map(|r| r.code).collect();
    let requested: Vec<_> = request.instruments().iter().map(|i| i.code()).collect();
    let parts: Vec<_> = batch
        .parts
        .iter()
        .zip(requested.chunks(FINAL_CHUNK))
        .map(|((part, arrival), codes)| {
            serde_json::json!({
                "batch_id":part.evidence().batch_id,"observed_at":part.evidence().observed_at,
                "received_at":arrival,"requested":codes,"verified_empty":part.is_verified_empty()
            })
        })
        .collect();
    let payload = serde_json::json!({
        "version":2,"date":day,"round_id":batch.id(day),
        "parts":parts,"received_at":received,
        "verified_empty":rows.is_empty(),"requested":requested,
        "frozen_at":frozen,"top2":top2,"trend_top2":trend_top2,"rows":rows,
    });
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    if publish_once(path, &bytes).map_err(|e| e.to_string())? {
        log::info!(
            "[竞价选股] 仅观察 date={day} requested={} rows={} top2={top2:?} trend_top2={trend_top2:?}",
            requested.len(),
            rows.len()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use diesel::connection::SimpleConnection;
    use stock_analysis::data_gateway::BatchEvidence;
    use stock_analysis::market_domain::{
        AssetClass, Exchange, InstrumentId, ProviderId, SourceEvidence,
    };

    const WHEN: &str = "2026-12-21T01:26:00Z";

    fn obs(code: &str, ratio: Option<f64>) -> CurrentAuctionObservation {
        CurrentAuctionObservation {
            instrument: InstrumentId::new(Exchange::Shanghai, code.to_owned(), AssetClass::Equity)
                .unwrap(),
            name: None,
            requested_stage: AuctionStage::Final,
            auction_phase: "matched".into(),
            data_status: "final".into(),
            auction_price: Some(9.0),
            auction_pct: Some(1.0),
            auction_volume_ratio: ratio,
            evidence: SourceEvidence::new(ProviderId::Tonghuashun, WHEN, "TEST_CODE_batch")
                .unwrap(),
            pre_close_price: None,
            auction_volume_shares: None,
            auction_amount: None,
            auction_unmatched: None,
            auction_turnover_pct: None,
            auction_yesterday_ratio_pct: None,
            float_market_cap: None,
            last_price: None,
            open_price: None,
        }
    }

    fn batch(records: Vec<CurrentAuctionObservation>) -> Round {
        Round {
            parts: vec![(raw_batch(records), WHEN.parse().unwrap())],
        }
    }

    fn raw_batch(
        records: Vec<CurrentAuctionObservation>,
    ) -> GatewayBatch<CurrentAuctionObservation> {
        let evidence = BatchEvidence {
            provider: ProviderId::HithinkFinance,
            source: "TEST_CODE".into(),
            source_at: None,
            observed_at: WHEN.into(),
            batch_id: "TEST_CODE_batch".into(),
        };
        if records.is_empty() {
            GatewayBatch::VerifiedEmpty(evidence)
        } else {
            GatewayBatch::Available { records, evidence }
        }
    }

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 21).unwrap()
    }

    fn pool(n: usize) -> CurrentAuctionRequest {
        CurrentAuctionRequest::new(
            (0..n)
                .map(|i| obs(&(600000 + i).to_string(), None).instrument)
                .collect(),
            AuctionStage::Final,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn final_round_ranks_across_chunks_once_and_preserves_batch_ids() {
        for n in [50, 51, 108, 145, 200] {
            let request = pool(n);
            let now = WHEN.parse().unwrap();
            let mut sizes = Vec::new();
            let round = fetch_round(day(), &request, |req| {
                sizes.push(req.instruments().len());
                let id = format!("chunk-{}", sizes.len());
                let rows = req
                    .instruments()
                    .iter()
                    .map(|i| {
                        let mut row =
                            obs(i.code(), Some(i.code().parse::<f64>().unwrap() - 599990.0));
                        row.evidence =
                            SourceEvidence::new(ProviderId::Tonghuashun, WHEN, &id).unwrap();
                        row
                    })
                    .collect();
                let mut chunk = raw_batch(rows);
                if let GatewayBatch::Available { evidence, .. } = &mut chunk {
                    evidence.batch_id = id;
                }
                async move { Ok((chunk, now)) }
            })
            .await
            .unwrap();
            assert_eq!(sizes.len(), n.div_ceil(50));
            assert!(sizes.iter().all(|v| *v <= 50));
            let rows = select(day(), now, &round, None).unwrap();
            assert_eq!(rows.len(), n);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("day.json");
            write_snapshot(&path, &request, &round, &rows, now, now).unwrap();
            let json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            assert_eq!(
                json["top2"],
                serde_json::json!([(599999 + n).to_string(), (599998 + n).to_string()])
            );
            assert_eq!(json["parts"].as_array().unwrap().len(), sizes.len());
            assert_eq!(
                json["rows"][0]["batch_id"],
                format!("chunk-{}", sizes.len())
            );
        }
    }

    #[tokio::test]
    async fn single_final_waits_for_volume_then_keeps_missing_data_explicit() {
        for (at, status, ratio, accepted) in [
            ("2026-12-21T01:25:02Z", "final", None, false),
            ("2026-12-21T01:25:39Z", "final", Some(0.0), false),
            ("2026-12-21T01:25:39Z", "final", Some(9.0), true),
            ("2026-12-21T01:25:40Z", "final", None, true),
            ("2026-12-21T01:26:00Z", "live", Some(12.0), false),
            ("2026-12-21T01:30:00Z", "final", Some(9.0), false),
        ] {
            let result = fetch_round(day(), &pool(1), |_| async move {
                let mut row = obs("600000", ratio);
                row.data_status = status.to_owned();
                row.evidence =
                    SourceEvidence::new(ProviderId::Tonghuashun, at, "TEST_CODE_batch").unwrap();
                let mut chunk = raw_batch(vec![row]);
                if let GatewayBatch::Available { evidence, .. } = &mut chunk {
                    evidence.observed_at = at.to_owned();
                }
                Ok((chunk, at.parse().unwrap()))
            })
            .await;
            assert_eq!(result.is_ok(), accepted, "{at}");
        }
    }

    #[tokio::test]
    async fn incomplete_final_round_never_returns_a_partial_ranking() {
        for mode in ["failed", "empty", "unready", "stale"] {
            let mut count = 0;
            let result = fetch_round(day(), &pool(145), |req| {
                count += 1;
                let step = count;
                async move {
                    let mut rows: Vec<_> = req
                        .instruments()
                        .iter()
                        .map(|i| obs(i.code(), Some(10.0)))
                        .collect();
                    if step == 2 {
                        match mode {
                            "failed" => return Err("transport".into()),
                            "empty" => rows.clear(),
                            "unready" => rows[0].data_status = "live".into(),
                            _ => {
                                rows[0].evidence = SourceEvidence::new(
                                    ProviderId::Tonghuashun,
                                    "2026-12-18T01:26:00Z",
                                    "TEST_CODE_batch",
                                )
                                .unwrap()
                            }
                        }
                    }
                    Ok((raw_batch(rows), WHEN.parse().unwrap()))
                }
            })
            .await;
            assert!(result.is_err(), "{mode}");
        }
    }

    #[test]
    fn small_clock_lead_requires_real_recheck_before_open() {
        let received: DateTime<Utc> = WHEN.parse().unwrap();
        let end = day().and_hms_opt(1, 30, 0).unwrap().and_utc();
        let ms = chrono::Duration::milliseconds;
        let until = |dt: DateTime<Utc>| EvidenceTimestamp::parse_instant(&dt.to_rfc3339()).unwrap();
        let seen = until(received + ms(735));
        assert_eq!(clock_check(received, seen, received, end), Ok(false));
        assert_eq!(
            clock_check(received, seen, received + ms(735), end),
            Ok(true)
        );
        assert!(clock_check(
            received,
            until(received + ms(1001)),
            received + ms(1500),
            end
        )
        .is_err());
        assert!(clock_check(end - ms(700), until(end), end - ms(700), end).is_err());
        assert!(clock_check(end - ms(700), until(end - ms(1)), end, end).is_err());
    }

    #[test]
    fn final_tick_never_dispatches_after_live_success() {
        use FinalAction::*;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.json");
        let tick =
            |minute, pushed| final_action(day().and_hms_opt(9, minute, 0).unwrap(), pushed, &path);
        assert_eq!(tick(24, None), None);
        assert_eq!(tick(25, None), Some(Dispatch));
        assert_eq!(tick(25, Some(day())), Some(ObserveOnly));
        assert_eq!(tick(26, Some(day())), Some(ObserveOnly));
        publish_once(&path, b"frozen").unwrap();
        assert_eq!(tick(27, Some(day())), None);
        assert_eq!(tick(29, None), Some(Dispatch));
        assert_eq!(tick(29, day().pred_opt()), Some(Dispatch));
        assert_eq!(tick(30, None), None);
    }

    #[test]
    fn ranking_keeps_rejections_and_does_not_promote_a_third_stock() {
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        conn.batch_execute(
           "CREATE TABLE stock_daily(code TEXT,date TEXT,close REAL,volume REAL,is_suspended INTEGER);
            WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<59)
            INSERT INTO stock_daily SELECT '600002',date('2026-12-18','-'||i||' days'),
            CASE WHEN i<20 THEN 9.0 ELSE 12.0 END, 100,0 FROM n;
            INSERT INTO stock_daily VALUES ('600002','2026-12-21',5000,100,0),
                ('600001','2026-12-18',10,100,0); ALTER TABLE stock_daily ADD COLUMN updated_at TEXT DEFAULT '2026-12-18';"
        ).unwrap();
        let mut rows = vec![
            obs("600003", Some(5.0)),
            obs("600002", Some(15.0)),
            obs("600001", Some(15.0)),
            obs("600004", None),
            obs("600005", Some(4.99)),
            obs("600006", Some(100.0)),
            obs("600007", Some(90.0)),
        ];
        rows[5].auction_price = None;
        rows[6].data_status = "live".into();
        let b = batch(rows);
        let result = select(day(), WHEN.parse().unwrap(), &b, Some(&mut conn)).unwrap();
        assert_eq!(result.len(), 7);
        assert_eq!(result[0].code, "600001");
        assert_eq!(result[0].rank, Some(1));
        assert_eq!(result[0].trend, "insufficient_history");
        assert_eq!(result[1].ma60, Some(11.0));
        assert_eq!(result[1].trend, "weak");
        assert_eq!(result[2].rank, Some(3));
        assert!(!result.iter().any(|row| row.selected));
        assert_eq!(result[3].reason, "missing_ratio");
        assert_eq!(result[4].reason, "below_threshold");
        assert_eq!(result[5].reason, "invalid_price");
        assert_eq!(result[6].reason, "not_final");
    }

    #[test]
    fn reject_live_or_stale_data_and_never_use_gap_in_place_of_ratio() {
        let mut live = obs("600001", Some(25.0));
        live.requested_stage = AuctionStage::Live;
        let mut stale = obs("600002", Some(12.0));
        stale.evidence = SourceEvidence::new(
            ProviderId::Tonghuashun,
            "2026-12-18T01:26:00Z",
            "TEST_CODE_batch",
        )
        .unwrap();
        let b = batch(vec![live, stale, obs("600003", None)]);
        let rows = select(day(), WHEN.parse().unwrap(), &b, None).unwrap();
        assert!(rows.iter().all(|row| row.rank.is_none() && !row.selected));
        assert_eq!(rows[1].reason, "stale_observation");
        assert!(select(day(), "2026-12-21T01:30:00Z".parse().unwrap(), &b, None).is_err());
        assert!(select(day(), WHEN.parse().unwrap(), &batch(vec![]), None)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn raw_ratios_break_score_ties_even_if_history_query_fails() {
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        let b = batch(vec![obs("600001", Some(13.0)), obs("600002", Some(30.0))]);
        let rows = select(day(), WHEN.parse().unwrap(), &b, Some(&mut conn)).unwrap();
        assert_eq!(rows[0].code, "600002");
        assert_eq!(rows[0].rank, Some(1));
        assert_eq!(rows[1].rank, Some(2));
        assert!(rows
            .iter()
            .all(|r| r.trend == "history_unavailable" && !r.selected));
    }

    #[test]
    fn first_frozen_snapshot_survives_retry_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("date.json");
        assert!(publish_once(&path, b"first").unwrap());
        assert!(!publish_once(&path, b"replacement").unwrap());
        assert_eq!(std::fs::read(path).unwrap(), b"first");
    }

    #[test]
    fn equality_and_no_lookahead_keep_valid_candidates() {
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        conn.batch_execute(
            "CREATE TABLE stock_daily(code TEXT,date TEXT,close REAL,volume REAL,is_suspended INTEGER);
            WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<59)
            INSERT INTO stock_daily SELECT '600001',date('2026-12-18','-'||i||' days'),
                CASE WHEN i<20 THEN 8.0 ELSE 9.5 END,100,0 FROM n;
            INSERT INTO stock_daily VALUES ('600001','2026-12-21',5000,100,0); ALTER TABLE stock_daily ADD COLUMN updated_at TEXT DEFAULT '2026-12-18';"
        ).unwrap();
        let b = batch(vec![obs("600001", Some(5.0))]);
        let rows = select(day(), WHEN.parse().unwrap(), &b, Some(&mut conn)).unwrap();
        assert_eq!(rows[0].ma60, Some(9.0));
        assert_eq!(rows[0].trend, "pass");
        assert!(rows[0].selected);
        let request = CurrentAuctionRequest::new(
            vec![b.records().next().unwrap().instrument.clone()],
            AuctionStage::Final,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("date.json");
        let now = WHEN.parse().unwrap();
        let late = "2026-12-21T01:30:00Z".parse().unwrap();
        assert!(write_snapshot(&path, &request, &b, &rows, now, late).is_err());
        assert!(!path.exists());
        write_snapshot(&path, &request, &b, &rows, now, now).unwrap();
        let payload: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(payload["top2"], serde_json::json!(["600001"]));
        assert_eq!(payload["trend_top2"], payload["top2"]);
        assert_eq!(payload["requested"], payload["top2"]);
        assert_eq!(payload["date"], "2026-12-21");
        let unavailable = select(day(), WHEN.parse().unwrap(), &b, None).unwrap();
        assert_eq!(unavailable[0].trend, "history_unavailable");
        assert!(!unavailable[0].selected);
    }
}
