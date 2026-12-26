//! 板块榜每日落库（2026-10-18）。
//!
//! ## 为什么不复用 `board_rotation_daily`
//!
//! 那张表的 `save_board_rotations` 要求 `news_title` **非空**（它的语义是"板块轮动 + 新闻标题"），
//! 而 `BoardRankingFact` 只有涨跌幅和资金流，没有新闻标题。硬塞一个板块名进去等于造假，
//! 所以另立一张表，各存各的语义。
//!
//! ## 两路排行
//!
//! - `f3`  涨幅榜（谁在涨）
//! - `f62` 主力净流入榜（钱在往哪走）
//!
//! 落库后观察池可以读"当日最强板块"、按板块成分挑票 —— 这是观察池的第二个输入
//! （第一个是新闻催化，目前上游断供）。
//!
//! ## 为什么每天都要跑
//!
//! 板块榜是当日快照，不落库就永久丢失。历史可比性（"这个板块连续三天上榜"）只能靠落库积累。

use diesel::prelude::*;
use diesel::sql_types::{BigInt, Double, Nullable, Text};
use encoding_rs::GBK;

use crate::database::DatabaseManager;

/// 盘中保留实时页大小。收盘日榜独立使用行业接口上限，排序后再取前十。
const TOP_N: usize = 100;
const SINA_CONCEPT_LIMIT: usize = 200;

/// 新浪板块 —— 东财 clist 不可用时的 f3 备用源（2026-10-18 实测 200）。
///
/// 为什么需要它：东财 `push2.eastmoney.com/api/qt/clist/get` 从本机返回 502
/// （同一 host 的 `stock/get` 却是 200），而新浪这两个接口稳定返回真实板块报价。
///
/// **只拉概念板块**（2026-10-18 实测依据）：
///
/// - 概念板块 `newFLJK.php?param=class` → `gn_hwqc,华为汽车` …
///   175 个板块里 98 个能对上 `stock_concepts`（601811 命中百度概念/参股金融/含H股/体育概念）
/// - 行业板块 `newSinaHy.php` → `new_fjzz,飞机制造` …
///   行业名在 `stock_concepts` 里 **0 匹配**（逐名验证过），
///   拉进来只会挤占 top30 名额，所以不用。
///
/// 返回格式：GBK 编码的 JS 变量，每行 13 个逗号分隔字段：
///
///     0 板块代码      1 板块名称    2 公司数      3 均价       4 涨跌额
///     5 涨跌幅(%)     6 成交量      7 成交额      8 领涨股代码 9 领涨股涨跌幅
///     10 领涨股价     11 领涨股涨跌额 12 领涨股名称
///
/// **只覆盖涨幅榜**：新浪没有主力净流入/量比/换手，这些列保持 NULL 不补 0（BR-222）。
const SINA_BOARD_URLS: [(&str, &str); 1] = [(
    "concept",
    "https://vip.stock.finance.sina.com.cn/q/view/newFLJK.php?param=class",
)];

/// 一行板块榜数据。
///
/// 字段全部 `Option` —— 不同数据源能提供的列不同，缺失就留 `None` 落库为 NULL。
/// 不补 0 的理由：0 是"跌了 0%"或"没有资金流入"的有效观测值，
/// 用 0 表示"没数据"会让下游把缺失误读成真实观测（BR-222）。
#[derive(Debug, Clone, Default)]
pub struct BoardRow {
    pub code: String,
    pub name: String,
    pub change_pct: Option<f64>,
    pub main_inflow: Option<f64>,
    pub leader_name: Option<String>,
    pub vol_ratio: Option<f64>,
    pub turnover: Option<f64>,
    pub day1_ratio: Option<f64>,
    pub day5_ratio: Option<f64>,
}

#[derive(Debug, Default, Clone)]
pub struct BoardReport {
    pub f3_count: usize,
    pub f62_count: usize,
    pub persisted: usize,
    pub errors: Vec<String>,
}

impl BoardReport {
    pub fn log(&self) {
        log::info!(
            "[板块榜] f3={} f62={} persisted={}",
            self.f3_count,
            self.f62_count,
            self.persisted
        );
        for error in &self.errors {
            log::warn!("[板块榜] {error}");
        }
    }
}

fn create_schema(conn: &mut SqliteConnection) -> Result<(), diesel::result::Error> {
    diesel::sql_query(
        "CREATE TABLE IF NOT EXISTS board_ranking_daily (\
            trade_date TEXT NOT NULL,\
            rank_fid TEXT NOT NULL,\
            rank_position INTEGER NOT NULL,\
            board_code TEXT NOT NULL,\
            board_name TEXT NOT NULL,\
            change_pct REAL,\
            main_inflow REAL,\
            leader_name TEXT,\
            vol_ratio REAL,\
            turnover REAL,\
            day1_ratio REAL,\
            day5_ratio REAL,\
            fetched_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,\
            PRIMARY KEY (trade_date, rank_fid, board_code)\
        )",
    )
    .execute(conn)?;
    diesel::sql_query(
        "CREATE INDEX IF NOT EXISTS ix_board_ranking_daily_date \
         ON board_ranking_daily (trade_date, rank_fid, rank_position)",
    )
    .execute(conn)?;
    Ok(())
}

/// 拉取新浪板块（概念 + 行业），合并后按涨幅排序取前 N。
async fn fetch_sina_boards(top_n: usize) -> Result<Vec<BoardRow>, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|error| format!("新浪板块 client 构造失败: {error}"))?;

    let mut rows: Vec<BoardRow> = Vec::new();
    let mut failures: Vec<String> = Vec::new();

    for (kind, url) in SINA_BOARD_URLS {
        let response = match client
            .get(url)
            .header("User-Agent", "Mozilla/5.0")
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                failures.push(format!("{kind} 请求失败: {error}"));
                continue;
            }
        };
        if !response.status().is_success() {
            failures.push(format!("{kind} HTTP {}", response.status()));
            continue;
        }
        let bytes = match response.bytes().await {
            Ok(bytes) => bytes,
            Err(error) => {
                failures.push(format!("{kind} 读取失败: {error}"));
                continue;
            }
        };
        let (text, _, _) = GBK.decode(&bytes);

        // 逐对提取 "板块代码":"逗号分隔字段"
        let mut parsed = 0usize;
        let mut rest: &str = text.as_ref();
        while let Some(colon) = rest.find(":\"") {
            let after = &rest[colon + 2..];
            let Some(quote) = after.find('"') else { break };
            let payload = &after[..quote];
            rest = &after[quote..];

            let fields: Vec<&str> = payload.split(',').collect();
            if fields.len() < 13 {
                continue;
            }
            parsed += 1;
            rows.push(BoardRow {
                code: fields[0].to_string(),
                name: fields[1].to_string(),
                change_pct: fields[5].parse::<f64>().ok(),
                main_inflow: None,
                leader_name: Some(fields[12].to_string()),
                vol_ratio: None,
                turnover: None,
                day1_ratio: None,
                day5_ratio: None,
            });
        }
        log::info!("[板块榜] 新浪 {kind} 解析 {parsed} 行");
    }

    if rows.is_empty() {
        return Err(format!(
            "新浪板块解析出 0 行（失败项: {}）",
            if failures.is_empty() {
                "无".to_string()
            } else {
                failures.join("; ")
            }
        ));
    }

    rank_changes(&mut rows);
    if rows.is_empty() {
        return Err("新浪涨幅全零或缺失，保留原榜".into());
    }
    // 同名板块保留涨幅较高的一条。
    let mut seen = std::collections::HashSet::new();
    rows.retain(|row| seen.insert(row.name.clone()));
    rows.truncate(top_n);
    Ok(rows)
}

/// 开盘前后可能收到整页零值。个别板块平盘仍有意义，整页平盘无法排序。
fn rank_changes(rows: &mut Vec<BoardRow>) {
    rows.retain(|row| row.change_pct.is_some_and(f64::is_finite));
    if rows.iter().all(|row| row.change_pct == Some(0.0)) {
        rows.clear();
        return;
    }
    rows.sort_by(|a, b| b.change_pct.partial_cmp(&a.change_pct).unwrap());
}

/// 两榜各自按有效指标排名。日榜只能使用目标交易日的来源时间。
fn ranked_rows(
    date: &str,
    batch: &crate::data_gateway::GatewayBatch<crate::data_gateway::BoardFlowFact>,
) -> Result<(Vec<BoardRow>, Vec<BoardRow>), String> {
    let evidence = batch.evidence();
    let source_at = evidence.source_at.as_deref().ok_or("缺少板块来源时间")?;
    let source = crate::data_gateway::parse_evidence_instant(
        "BoardFlows",
        evidence.provider,
        "source_at",
        source_at,
    )
    .map_err(|error| error.to_string())?;
    let day = source
        .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
        .date_naive();
    if day.to_string() != date {
        return Err(format!("板块来源日期 {day} 与目标 {date} 不一致"));
    }
    Ok(rank_metrics(batch.records()))
}

// 指定日期的日榜已由网关按交易日准入，实时榜由上面的来源时刻确定交易日。
fn rank_metrics(records: &[crate::data_gateway::BoardFlowFact]) -> (Vec<BoardRow>, Vec<BoardRow>) {
    let mut by_change = Vec::new();
    let mut by_inflow = Vec::new();
    for fact in records {
        let row = BoardRow {
            code: fact.code.clone(),
            name: fact.name.clone(),
            change_pct: fact.return_pct.filter(|v| v.is_finite()),
            main_inflow: fact.main_net_yuan.filter(|v| v.is_finite()),
            leader_name: fact.leader_name.clone(),
            ..Default::default()
        };
        if row.main_inflow.is_some() {
            by_inflow.push(row.clone());
        }
        by_change.push(row);
    }
    rank_changes(&mut by_change);
    by_inflow.sort_by(|a, b| b.main_inflow.partial_cmp(&a.main_inflow).unwrap());
    (by_change, by_inflow)
}

fn persist(
    conn: &mut SqliteConnection,
    date: &str,
    fid: &str,
    rows: &[BoardRow],
) -> diesel::QueryResult<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    conn.transaction(|conn| {
        diesel::sql_query("DELETE FROM board_ranking_daily WHERE trade_date = ? AND rank_fid = ?")
            .bind::<Text, _>(date)
            .bind::<Text, _>(fid)
            .execute(conn)?;
        let mut written = 0usize;
        for (index, row) in rows.iter().enumerate() {
            written += diesel::sql_query(
                "INSERT INTO board_ranking_daily (\
                trade_date, rank_fid, rank_position, board_code, board_name,\
                change_pct, main_inflow, leader_name, vol_ratio, turnover,\
                day1_ratio, day5_ratio\
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind::<Text, _>(date)
            .bind::<Text, _>(fid)
            .bind::<BigInt, _>(index as i64)
            .bind::<Text, _>(&row.code)
            .bind::<Text, _>(&row.name)
            // 缺失列写 NULL，不补 0（BR-222）
            .bind::<Nullable<Double>, _>(row.change_pct)
            .bind::<Nullable<Double>, _>(row.main_inflow)
            .bind::<Nullable<Text>, _>(row.leader_name.as_deref())
            .bind::<Nullable<Double>, _>(row.vol_ratio)
            .bind::<Nullable<Double>, _>(row.turnover)
            .bind::<Nullable<Double>, _>(row.day1_ratio)
            .bind::<Nullable<Double>, _>(row.day5_ratio)
            .execute(conn)?;
        }
        Ok(written)
    })
}

fn dated_snapshot(
    date: &str,
    now: chrono::NaiveDateTime,
) -> Result<Option<chrono::NaiveDate>, String> {
    let day = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|e| e.to_string())?;
    if day.to_string() != date || day > now.date() || !crate::calendar::is_trading_day(day) {
        return Err(format!("非法板块交易日 {date}"));
    }
    Ok((day <= crate::calendar::latest_completed_trading_day_at(now)).then_some(day))
}

pub async fn refresh_board_rankings(
    db: &DatabaseManager,
    date: &str,
) -> Result<BoardReport, String> {
    let mut report = BoardReport::default();

    let now = chrono::Utc::now().with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap());
    let dated = dated_snapshot(date, now.naive_local())?;
    let gateway = crate::data_gateway::BoardDataGateway::default();
    let bundle = std::env::var_os("GRPC_MARKET_CLIENT_BUNDLE")
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from);
    let mut f3 = Vec::new();
    let mut f62 = Vec::new();

    // 盘后先取指定交易日的完整行业页。盘中保持原顺序，历史补跑绝不使用当天快照。
    if let Some(day) = dated {
        if let Some(path) = &bundle {
            match gateway.external_industry_snapshot(path, Some(day)).await {
                Ok(batch) => (f3, f62) = rank_metrics(batch.records()),
                Err(e) => report.errors.push(format!("ExternalV1 日榜 {date}: {e}")),
            }
        } else {
            report.errors.push("缺少 GRPC_MARKET_CLIENT_BUNDLE".into());
        }
        if day != now.date_naive() && (f3.is_empty() || f62.is_empty()) {
            return Err(format!(
                "{date} 历史板块日榜不可用，禁止使用实时榜回填。{}",
                report.errors.join("；")
            ));
        }
    }
    if f3.is_empty() || f62.is_empty() {
        for external in [false, true] {
            let response = if external {
                let Some(path) = &bundle else { break };
                gateway.external_industry_snapshot(path, None).await
            } else {
                gateway
                    .day1_flows(crate::data_gateway::BoardKind::Industry, TOP_N as u32)
                    .await
            };
            match response
                .map_err(|e| e.to_string())
                .and_then(|batch| ranked_rows(date, &batch))
            {
                Ok((changes, flows)) => {
                    if f3.is_empty() {
                        f3 = changes;
                    }
                    if f62.is_empty() {
                        f62 = flows;
                    }
                    if !f3.is_empty() && !f62.is_empty() {
                        break;
                    }
                }
                Err(e) => {
                    let source = if external {
                        "ExternalV1"
                    } else {
                        "LocalBridge"
                    };
                    report.errors.push(format!("{source} BoardFlows: {e}"));
                }
            }
        }
    }
    if f62.is_empty() {
        report.errors.push(format!("{date} 无有效主力净流入榜"));
    }
    if f3.is_empty() {
        report
            .errors
            .push(format!("{date} 行业涨幅榜缺失或全零，尝试新浪概念榜"));
        match fetch_sina_boards(SINA_CONCEPT_LIMIT).await {
            Ok(rows) => f3 = rows,
            Err(error) if !f62.is_empty() => report.errors.push(error),
            Err(error) => return Err(format!("{}；{error}", report.errors.join("；"))),
        }
    }
    report.f3_count = f3.len();
    report.f62_count = f62.len();

    if f3.is_empty() && f62.is_empty() {
        return Ok(report);
    }

    let mut conn = db.get_conn().map_err(|e| e.to_string())?;
    create_schema(&mut conn).map_err(|e| e.to_string())?;

    report.persisted = conn
        .transaction::<_, diesel::result::Error, _>(|conn| {
            let written = persist(conn, date, "f3", &f3)?;
            Ok(written + persist(conn, date, "f62", &f62)?)
        })
        .map_err(|error| format!("{date} 板块榜写入失败: {error}"))?;

    Ok(report)
}

/// 读当日最强板块（按涨幅），供观察池选票。
pub fn top_gaining_boards(
    conn: &mut SqliteConnection,
    date: &str,
    limit: i64,
) -> Result<Vec<(String, String, f64)>, String> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        board_code: String,
        #[diesel(sql_type = Text)]
        board_name: String,
        #[diesel(sql_type = Nullable<Double>)]
        change_pct: Option<f64>,
    }
    let rows: Vec<Row> = diesel::sql_query(
        "SELECT board_code, board_name, change_pct \
         FROM board_ranking_daily \
         WHERE trade_date = ? AND rank_fid = 'f3' AND change_pct IS NOT NULL \
         ORDER BY change_pct DESC LIMIT ?",
    )
    .bind::<Text, _>(date)
    .bind::<BigInt, _>(limit)
    .load(conn)
    .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|row| {
            (
                row.board_code,
                row.board_name,
                row.change_pct.unwrap_or_default(),
            )
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_date_uses_shanghai_session_and_rejects_non_trading_days() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
        let before = day.and_hms_opt(14, 50, 0).unwrap();
        let close = day.and_hms_opt(15, 0, 0).unwrap();
        assert_eq!(dated_snapshot("2026-12-25", before).unwrap(), None);
        assert_eq!(dated_snapshot("2026-12-25", close).unwrap(), Some(day));
        let saturday = close + chrono::Duration::days(1);
        assert_eq!(dated_snapshot("2026-12-25", saturday).unwrap(), Some(day));
        assert!(dated_snapshot("2026-12-26", saturday).is_err());
        assert!(dated_snapshot("2026-12-28", saturday).is_err());
    }

    #[test]
    fn industry_snapshot_keeps_gainers_beyond_first_hundred_money_ranks() {
        use crate::data_gateway::{BatchEvidence, BoardFlowFact, BoardKind, GatewayBatch};
        let batch = GatewayBatch::Available {
            evidence: BatchEvidence {
                provider: crate::market_domain::ProviderId::Eastmoney,
                source: "grpc-mtls:test".into(),
                source_at: Some("2026-12-25".into()),
                observed_at: "unix-ms:1798260855907".into(),
                batch_id: "test-daily".into(),
            },
            records: (1..=128)
                .map(|rank| BoardFlowFact {
                    code: format!("BK{rank:04}"),
                    name: format!("板块{rank}"),
                    kind: BoardKind::Industry,
                    rank,
                    return_pct: Some(match rank {
                        56 => 1.93,
                        108 => 0.48,
                        _ => -0.5,
                    }),
                    main_net_yuan: Some(1000.0 - f64::from(rank)),
                    leader_name: None,
                    leader_code: None,
                })
                .collect(),
        };
        let (changes, flows) = rank_metrics(batch.records());
        assert_eq!((changes.len(), flows.len()), (128, 128));
        assert_eq!(changes[1].code, "BK0108");
        assert_eq!(flows[107].code, "BK0108");
        assert!(ranked_rows("2026-12-25", &batch).is_err());
    }

    #[test]
    fn board_flows_require_source_date_and_rank_each_observed_metric() {
        use crate::data_gateway::{BatchEvidence, BoardFlowFact, BoardKind, GatewayBatch};
        let fact = |code: &str, pct, net| BoardFlowFact {
            code: code.to_owned(),
            name: code.to_owned(),
            kind: BoardKind::Industry,
            rank: 1,
            return_pct: pct,
            main_net_yuan: net,
            leader_name: None,
            leader_code: None,
        };
        let batch = GatewayBatch::Available {
            evidence: BatchEvidence {
                provider: crate::market_domain::ProviderId::Eastmoney,
                source: "eastmoney-web".into(),
                source_at: Some("2026-12-22T06:50:00Z".into()),
                observed_at: "2026-12-22T06:50:01Z".into(),
                batch_id: "TEST_CODE".into(),
            },
            records: vec![
                fact("A", Some(2.0), None),
                fact("B", None, Some(0.0)),
                fact("C", Some(1.0), Some(100.0)),
            ],
        };
        assert!(ranked_rows("2026-12-23", &batch).is_err());
        let (changes, flows) = ranked_rows("2026-12-22", &batch).unwrap();
        let codes = |rows: Vec<BoardRow>| rows.into_iter().map(|r| r.code).collect::<Vec<_>>();
        assert_eq!(codes(changes), ["A", "C"]);
        assert_eq!(codes(flows), ["C", "B"]);

        let flat = GatewayBatch::Available {
            evidence: batch.evidence().clone(),
            records: vec![
                fact("A", Some(0.0), Some(100.0)),
                fact("B", Some(-0.0), None),
            ],
        };
        let (changes, flows) = ranked_rows("2026-12-22", &flat).unwrap();
        assert!(changes.is_empty(), "全零涨幅不能按接口的返回顺序排榜");
        assert_eq!(codes(flows), ["A"]);
    }

    #[test]
    fn changes_skip_invalid_values_but_keep_flat_boards_in_a_moving_market() {
        let mut rows: Vec<_> = [None, Some(f64::NAN), Some(0.0), Some(f64::INFINITY)]
            .into_iter()
            .map(|change_pct| BoardRow {
                change_pct,
                ..Default::default()
            })
            .collect();
        rank_changes(&mut rows);
        assert!(rows.is_empty());
        for change_pct in [-1.0, 0.0, 2.0] {
            rows.push(BoardRow {
                change_pct: Some(change_pct),
                ..Default::default()
            });
        }
        rank_changes(&mut rows);
        assert_eq!(
            rows.iter().filter_map(|r| r.change_pct).collect::<Vec<_>>(),
            [2.0, 0.0, -1.0]
        );
    }

    #[test]
    fn refresh_replaces_one_ranking_without_mixing_old_rows_or_losing_other_dates() {
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        create_schema(&mut conn).unwrap();
        let row = |code: &str| BoardRow {
            code: code.to_owned(),
            name: code.to_owned(),
            change_pct: Some(1.0),
            ..Default::default()
        };
        for day in ["2026-12-21", "2026-12-22"] {
            persist(&mut conn, day, "f3", &[row("BK1001"), row("BK1002")]).unwrap();
        }
        persist(&mut conn, "2026-12-22", "f3", &[row("gn_new")]).unwrap();
        assert!(persist(&mut conn, "2026-12-22", "f3", &[row("dup"), row("dup")]).is_err());
        persist(&mut conn, "2026-12-22", "f3", &[]).unwrap();
        let latest = top_gaining_boards(&mut conn, "2026-12-22", 10).unwrap();
        assert_eq!(
            latest,
            vec![("gn_new".to_owned(), "gn_new".to_owned(), 1.0)]
        );
        assert_eq!(
            top_gaining_boards(&mut conn, "2026-12-21", 10)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn top_n_is_bounded() {
        assert!(TOP_N > 0 && TOP_N <= 100);
    }
}
