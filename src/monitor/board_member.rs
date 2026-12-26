//! 板块 ← 成分股 反查表（2026-10-19）。
//!
//! ## 为什么需要它
//!
//! 按股票查归属时逐只请求，保留每份响应的源批次。按榜单查成分时使用板块编号。
//! 两个方向的返回范围不同，反查表不能证明榜单成分完整。
//!
//! ## 数据来源
//!
//! 配置 Windows 客户端包后，按股票调用 BoardMemberships，按榜单调用
//! BoardDirectory 和 BoardConstituents。独立 LocalBridge 保留原来的载荷。
//! 榜单只有名称可对照时，先核对目录的唯一匹配，再按实际分类和编号取成分。
//! 股票反查只更新已返回的关系，不能用于证明一整个板块已经更新。

use diesel::prelude::*;
use diesel::sql_types::Text;

use crate::data_gateway::grpc_source::bridge_for;
use crate::data_gateway::{BoardKind, GatewayBatch};
use crate::database::DatabaseManager;

/// 建表（幂等）。
pub fn create_schema(conn: &mut SqliteConnection) -> Result<(), diesel::result::Error> {
    diesel::sql_query(
        "CREATE TABLE IF NOT EXISTS board_member (\
         board_code TEXT NOT NULL,\
         board_name TEXT NOT NULL,\
         kind TEXT NOT NULL,\
         instrument_code TEXT NOT NULL,\
         updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,\
         PRIMARY KEY (board_code, instrument_code))",
    )
    .execute(conn)
    .map(|_| ())
}

/// PIT 快照表（0.15-3，2026-10-24）：`board_member` 是每天覆盖的当前索引，
/// 回看历史「这只票当时属于哪个板块」会用到今天的成分（前视）。这张表按交易日留版本。
pub fn create_snapshot_schema(conn: &mut SqliteConnection) -> Result<(), diesel::result::Error> {
    diesel::sql_query(
        "CREATE TABLE IF NOT EXISTS board_member_snapshot (\
         board_code TEXT NOT NULL,\
         board_name TEXT NOT NULL,\
         kind TEXT NOT NULL,\
         instrument_code TEXT NOT NULL,\
         trade_date TEXT NOT NULL,\
         captured_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,\
         PRIMARY KEY (board_code, instrument_code, trade_date))",
    )
    .execute(conn)
    .map(|_| ())
}

/// 把当前 `board_member` 全量快照到 `trade_date`（同日可重入：先删后插）。
/// 返回写入行数。由 `build_from_ranking` 在每次重建后调用。
pub fn snapshot_members(conn: &mut SqliteConnection, trade_date: &str) -> Result<usize, String> {
    create_snapshot_schema(conn)
        .map_err(|error| format!("board_member_snapshot 建表失败: {error}"))?;
    let date = trade_date.to_owned();
    conn.transaction::<usize, diesel::result::Error, _>(|conn| {
        diesel::sql_query("DELETE FROM board_member_snapshot WHERE trade_date = ?1")
            .bind::<Text, _>(date.clone())
            .execute(conn)?;
        diesel::sql_query(
            "INSERT INTO board_member_snapshot \
             (board_code, board_name, kind, instrument_code, trade_date) \
             SELECT board_code, board_name, kind, instrument_code, ?1 FROM board_member",
        )
        .bind::<Text, _>(date)
        .execute(conn)
    })
    .map_err(|error| format!("PIT 快照写入失败: {error}"))
}

/// 某只票在 `as_of`（含当日）最近一份快照里所属的板块名（PIT 查询）。
pub fn boards_as_of(
    conn: &mut SqliteConnection,
    code: &str,
    as_of: &str,
) -> Result<Vec<String>, String> {
    #[derive(diesel::QueryableByName)]
    struct BoardRow {
        #[diesel(sql_type = Text)]
        board_name: String,
    }
    create_snapshot_schema(conn)
        .map_err(|error| format!("board_member_snapshot 建表失败: {error}"))?;
    let rows: Vec<BoardRow> = diesel::sql_query(
        "SELECT board_name FROM board_member_snapshot \
          WHERE instrument_code = ?1 AND trade_date = (\
                SELECT MAX(trade_date) FROM board_member_snapshot \
                 WHERE instrument_code = ?1 AND trade_date <= ?2)",
    )
    .bind::<Text, _>(code.to_owned())
    .bind::<Text, _>(as_of.to_owned())
    .load(conn)
    .map_err(|error| format!("PIT 成分查询失败: {error}"))?;
    Ok(rows.into_iter().map(|row| row.board_name).collect())
}

fn kind_label(kind: BoardKind) -> &'static str {
    match kind {
        BoardKind::Industry => "industry",
        BoardKind::Concept => "concept",
        BoardKind::Region => "region",
    }
}

#[derive(Debug, Clone, Default)]
pub struct BuildReport {
    pub requested: usize,
    pub fetched: usize,
    pub empty: usize,
    pub failed: usize,
    pub rows: usize,
    pub boards: usize,
}

impl BuildReport {
    pub fn log(&self) {
        log::info!(
            "[板块成分] requested={} fetched={} empty={} failed={} rows={} boards={}",
            self.requested,
            self.fetched,
            self.empty,
            self.failed,
            self.rows,
            self.boards
        );
    }
}

/// 拉一批票的板块归属并写入 `board_member`。
///
/// 幂等：同一 `(board_code, instrument_code)` 覆盖 `board_name` / `kind` / `updated_at`。
///
/// `chunk` 仅为进度分组。BR-238 要求单票请求，最多并行两只。
pub async fn build(
    db: &DatabaseManager,
    codes: &[String],
    chunk: usize,
) -> Result<BuildReport, String> {
    let mut report = BuildReport {
        requested: codes.len(),
        ..Default::default()
    };
    if codes.is_empty() {
        return Ok(report);
    }

    let mut conn = db.get_conn().map_err(|e| e.to_string())?;
    create_schema(&mut conn).map_err(|e| e.to_string())?;

    let bridge = bridge_for("BoardConstituents").map_err(|e| e.to_string())?;
    let chunk = chunk.max(1);

    use futures::{stream, StreamExt};
    let bridge = bridge.as_ref();
    for (index, batch) in codes.chunks(chunk).enumerate() {
        let started = std::time::Instant::now();
        let mut pending = stream::iter(batch)
            .map(|code| async move { (code, bridge.board_constituents_async(code).await) })
            .buffered(2);
        while let Some((code, response)) = pending.next().await {
            match response {
                Ok(GatewayBatch::Available { records, .. }) => {
                    let written = conn
                        .transaction::<_, diesel::result::Error, _>(|conn| {
                            for record in &records {
                                diesel::sql_query(
                                    "INSERT INTO board_member \
                                     (board_code, board_name, kind, instrument_code) \
                                     VALUES (?, ?, ?, ?) \
                                     ON CONFLICT(board_code, instrument_code) DO UPDATE SET \
                                       board_name = excluded.board_name, kind = excluded.kind, \
                                       updated_at = CURRENT_TIMESTAMP",
                                )
                                .bind::<Text, _>(&record.board_code)
                                .bind::<Text, _>(&record.board_name)
                                .bind::<Text, _>(kind_label(record.kind))
                                .bind::<Text, _>(code)
                                .execute(conn)?;
                            }
                            Ok(records.len())
                        })
                        .map_err(|error| format!("写入 {code} 归属失败: {error}"))?;
                    report.rows += written;
                    report.fetched += 1;
                }
                Ok(GatewayBatch::VerifiedEmpty(_)) => report.empty += 1,
                Err(error) => {
                    report.failed += 1;
                    log::warn!("[板块成分] 批次 {index} 证券 {code} 失败: {error}");
                }
            }
        }
        log::info!(
            "[板块成分] 批次 {index} {} 只 用时 {:?} 累计 rows={}",
            batch.len(),
            started.elapsed(),
            report.rows
        );
    }

    // 统计板块数
    #[derive(QueryableByName)]
    struct CountRow {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        n: i64,
    }
    report.boards = diesel::sql_query("SELECT COUNT(DISTINCT board_code) AS n FROM board_member")
        .get_result::<CountRow>(&mut conn)
        .map_err(|error| format!("板块计数失败: {error}"))?
        .n as usize;

    Ok(report)
}

/// 按板块代码查成分股（P5 用这个）。
pub fn members_of(
    db: &DatabaseManager,
    board_code: &str,
    kind: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut conn = db.get_conn().map_err(|e| e.to_string())?;
    create_schema(&mut conn).map_err(|e| e.to_string())?;

    #[derive(QueryableByName)]
    struct CodeRow {
        #[diesel(sql_type = Text)]
        instrument_code: String,
    }

    let rows: Vec<CodeRow> = match kind {
        Some(k) => diesel::sql_query(
            "SELECT instrument_code FROM board_member \
              WHERE board_code = ? AND kind = ? ORDER BY instrument_code",
        )
        .bind::<Text, _>(board_code.to_owned())
        .bind::<Text, _>(k.to_owned())
        .load(&mut conn),
        None => diesel::sql_query(
            "SELECT instrument_code FROM board_member \
              WHERE board_code = ? ORDER BY instrument_code",
        )
        .bind::<Text, _>(board_code.to_owned())
        .load(&mut conn),
    }
    .map_err(|e| format!("查成分失败: {e}"))?;

    Ok(rows.into_iter().map(|row| row.instrument_code).collect())
}

/// 当日板块榜的板块条目。
#[derive(Debug, Clone)]
pub struct RankingBoard {
    pub board_code: String,
    pub rank_position: i32,
    pub board_name: String,
    pub change_pct: Option<f64>,
}

#[derive(Debug, Clone, Default)]
pub struct RankingBuildReport {
    pub boards_total: usize,
    pub boards_ok: usize,
    pub boards_failed: usize,
    pub rows: usize,
    /// (板块名, 解析出的 board_code, 成分股数)
    pub per_board: Vec<(String, String, usize)>,
    /// PIT 快照行数（0 表示快照失败，见 failures）
    pub snapshot_rows: usize,
    pub failures: Vec<String>,
}

impl RankingBuildReport {
    pub fn log(&self) {
        log::info!(
            "[板块成分] 榜单模式 boards={} ok={} failed={} rows={} pit_snapshot={}",
            self.boards_total,
            self.boards_ok,
            self.boards_failed,
            self.rows,
            self.snapshot_rows
        );
        for (name, code, count) in &self.per_board {
            log::info!("[板块成分]   {name} → {code} {count} 只");
        }
        for failure in &self.failures {
            log::warn!("[板块成分] 失败: {failure}");
        }
    }
}

/// 读当日板块榜前 N 名的板块（按 rank_position）。
pub fn load_ranking_boards(
    db: &DatabaseManager,
    trade_date: &str,
    top_n: usize,
) -> Result<Vec<RankingBoard>, String> {
    let mut conn = db.get_conn().map_err(|e| e.to_string())?;

    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        board_code: String,
        #[diesel(sql_type = diesel::sql_types::Integer)]
        rank_position: i32,
        #[diesel(sql_type = Text)]
        board_name: String,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Double>)]
        change_pct: Option<f64>,
    }

    let rows: Vec<Row> = diesel::sql_query(
        "SELECT MIN(rank_position) AS rank_position, COALESCE(MAX(CASE WHEN board_code LIKE 'BK%' THEN board_code END),MAX(board_code)) AS board_code, board_name, MAX(change_pct) AS change_pct \
           FROM board_ranking_daily \
          WHERE trade_date = ?1 AND rank_position < ?2
            AND (datetime(fetched_at,'+8 hours') >= ?1 || ' 15:00:00'
                 OR NOT EXISTS(SELECT 1 FROM board_ranking_daily WHERE trade_date=?1
                   AND datetime(fetched_at,'+8 hours') >= ?1 || ' 15:00:00'))
          GROUP BY board_name ORDER BY rank_position,board_name",
    )
    .bind::<Text, _>(trade_date.to_owned())
    .bind::<diesel::sql_types::Integer, _>(top_n as i32)
    .load(&mut conn)
    .map_err(|e| format!("读板块榜失败: {e}"))?;

    Ok(rows
        .into_iter()
        .map(|row| RankingBoard {
            board_code: row.board_code,
            rank_position: row.rank_position,
            board_name: row.board_name,
            change_pct: row.change_pct,
        })
        .collect())
}

fn exact_concept<'a>(directory: &[(&str, &'a str, u32)], name: &str) -> Option<(&'a str, u32)> {
    let mut matches = directory.iter().filter(|entry| entry.0 == name);
    let &(_, code, count) = matches.next()?;
    (matches.next().is_none()
        && count > 0
        && code.starts_with("BK")
        && code.len() == 6
        && code[2..].bytes().all(|c| c.is_ascii_digit()))
    .then_some((code, count))
}

/// 按榜单查成分股并落 `board_member`。
///
/// Windows TDX 只按目录中唯一的精确名称取成分，不能用相似名称推测编号。
/// 已有 BK 编号的榜单保持东财口径，禁止用其他分类体系的同名板块填补。
pub async fn build_from_ranking(
    db: &DatabaseManager,
    trade_date: &str,
    top_n: usize,
    limit: u32,
) -> Result<RankingBuildReport, String> {
    let boards = load_ranking_boards(db, trade_date, top_n)?;
    let mut report = RankingBuildReport {
        boards_total: boards.len(),
        ..Default::default()
    };
    if boards.is_empty() {
        return Ok(report);
    }

    let bridge = bridge_for("BoardConstituents").map_err(|e| e.to_string())?;
    let mut conn = db.get_conn().map_err(|e| e.to_string())?;
    create_schema(&mut conn).map_err(|e| e.to_string())?;

    let mut directory = Vec::new();
    let mut catalog_errors = Vec::new();
    if boards.iter().any(|b| b.board_code.starts_with("gn_")) {
        let kinds = if bridge.external_boards() {
            &[BoardKind::Concept, BoardKind::Industry][..]
        } else {
            &[BoardKind::Concept][..]
        };
        for &kind in kinds {
            match bridge.board_directory_async(kind, 4000).await {
                Ok(GatewayBatch::Available { records, .. }) if records.len() < 4000 => {
                    directory.extend(records)
                }
                Ok(_) => catalog_errors.push(format!("{kind:?} 目录为空或达到上限")),
                Err(e) => catalog_errors.push(format!("{kind:?} 目录不可用 {e}")),
            }
        }
    }
    let concepts: Vec<_> = directory
        .iter()
        .filter(|b| b.kind == BoardKind::Concept)
        .map(|b| (b.name.as_str(), b.code.as_str(), b.member_count))
        .collect();
    for board in &boards {
        let mut candidates = Vec::new();
        let mut landed = None;
        let mut errors = Vec::new();
        let mut expected = None;
        if board.board_code.starts_with("BK") {
            candidates.push((board.board_code.clone(), "industry"));
        } else if bridge.external_boards() && board.board_code.starts_with("gn_") {
            if !catalog_errors.is_empty() {
                errors.extend(catalog_errors.iter().cloned());
            } else {
                let mut matching = directory.iter().filter(|r| r.name == board.board_name);
                match (matching.next(), matching.next()) {
                    (Some(row), None) => {
                        expected = Some((row.code.as_str(), row.member_count, row.kind));
                        candidates.push((row.code.clone(), kind_label(row.kind)));
                    }
                    (None, _) => errors.push("Windows TDX 目录无同名板块".to_owned()),
                    _ => errors.push("Windows TDX 目录同名板块不唯一".to_owned()),
                }
            }
        } else if !bridge.external_boards() {
            candidates.push((format!("tdx:concept:{}", board.board_name), "concept"));
            candidates.push((format!("tdx:industry:{}", board.board_name), "industry"));
            if let Some((code, count)) = exact_concept(&concepts, &board.board_name) {
                expected = Some((code, count, BoardKind::Concept));
                candidates.push((code.to_owned(), "concept"));
            }
        } else {
            errors.push(format!("未识别的板块编号 {}", board.board_code));
        }

        for (board_code, kind) in candidates {
            let cap = if board_code.starts_with("BK") {
                limit.min(4000)
            } else {
                limit
            };
            match bridge
                .constituents_for_board(
                    &board_code,
                    cap,
                    (board_code.starts_with("BK") && kind == "industry")
                        .then_some(board.board_name.as_str()),
                )
                .await
            {
                Ok(GatewayBatch::Available { records, evidence }) if !records.is_empty() => {
                    // BK 成分请求没有日期选择器。只接受来源日与收盘榜一致的东财名单。
                    if board_code.starts_with("BK")
                        && evidence.provider == crate::market_domain::ProviderId::Eastmoney
                        && evidence.source_at.as_deref() != Some(trade_date)
                    {
                        errors.push(format!(
                            "{board_code} 成分来源日 {:?} 不符 {trade_date}",
                            evidence.source_at
                        ));
                        continue;
                    }
                    if let Some((_, total, expected_kind)) =
                        expected.filter(|(code, _, _)| *code == board_code.as_str())
                    {
                        if records.len() != total as usize
                            || records.iter().any(|r| {
                                r.board_name != board.board_name
                                    || r.board_code != board_code
                                    || r.kind != expected_kind
                            })
                        {
                            errors.push(format!(
                                "{board_code} 板块标识或数量不符 {}/{total}",
                                records.len()
                            ));
                            continue;
                        }
                    }
                    if records.len() >= cap as usize {
                        errors.push(format!("{board_code} 达到请求上限 {cap}，无法确认完整性"));
                        continue;
                    }
                    let codes: std::collections::BTreeSet<_> =
                        records.iter().map(|r| &r.instrument_code).collect();
                    if codes.len() != records.len()
                        || codes
                            .iter()
                            .any(|c| c.len() != 6 || !c.bytes().all(|b| b.is_ascii_digit()))
                    {
                        errors.push(format!("{board_code} 成分重复或代码无效"));
                        continue;
                    }
                    let codes = serde_json::to_string(&codes).map_err(|e| e.to_string())?;
                    let written = conn
                        .transaction::<_, diesel::result::Error, _>(|conn| {
                            // 本次有完整新名单才替换，避免昨日退出成分参与今日排名。
                            diesel::sql_query("DELETE FROM board_member WHERE board_code = ?")
                                .bind::<Text, _>(&board_code)
                                .execute(conn)?;
                            diesel::sql_query(
                            "INSERT INTO board_member (board_code,board_name,kind,instrument_code)
                             SELECT ?1,?2,?3,value FROM json_each(?4)",
                        )
                        .bind::<Text, _>(&board_code)
                        .bind::<Text, _>(&board.board_name)
                        .bind::<Text, _>(kind)
                        .bind::<Text, _>(codes)
                        .execute(conn)
                        })
                        .map_err(|e| format!("写入 {board_code} 失败: {e}"))?;
                    landed = Some((board_code, written));
                    break;
                }
                Ok(GatewayBatch::Available { .. }) | Ok(GatewayBatch::VerifiedEmpty(_)) => {
                    errors.push(format!("{board_code} 返回空"));
                }
                Err(error) => {
                    errors.push(format!("{board_code}: {error}"));
                }
            }
        }

        if !errors.is_empty() {
            log::warn!(
                "[板块成分] {} {} 各渠道失败 {}",
                board.board_code,
                board.board_name,
                errors.join("；")
            );
        }
        match landed {
            Some((board_code, count)) => {
                report.boards_ok += 1;
                report.rows += count;
                report
                    .per_board
                    .push((board.board_name.clone(), board_code, count));
            }
            None => {
                report.boards_failed += 1;
                report.failures.push(format!(
                    "#{} {} → {}",
                    board.rank_position + 1,
                    board.board_name,
                    errors.join("；")
                ));
            }
        }
    }

    // 0.15-3：留一份当日 PIT 快照（历史回看不再用今天的成分）。
    match snapshot_members(&mut conn, trade_date) {
        Ok(rows) => report.snapshot_rows = rows,
        Err(error) => report.failures.push(error),
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_fallback_requires_unique_exact_concept_and_complete_count() {
        let mut directory = vec![("水产品", "BK1234", 11), ("水域改革", "BK2345", 22)];
        assert_eq!(exact_concept(&directory, "水域改革"), Some(("BK2345", 22)));
        assert_eq!(exact_concept(&directory, "水域"), None);
        directory.push(("水域改革", "BK3456", 18));
        assert_eq!(exact_concept(&directory, "水域改革"), None);
        assert_eq!(exact_concept(&[("超大盘", "BK1234", 0)], "超大盘"), None);
    }
}
