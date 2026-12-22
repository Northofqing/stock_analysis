//! 盘中选票（2026-10-24）：14:50 用实时行情 + 当日实时板块榜再选一次。
//!
//! 为什么要有这一轮：盘后 15:40 的观察池是给「明日计划」用的，盘中想买只能等第二天；
//! 而盘前/盘中的 `stock_daily` 还没有当日行，`collect_board_picks` 会退到 2~3 个交易日前的
//! 涨幅（10-19 那批 note 写的是「成分股 2026-10-16」）。这里用两条实时数据补上：
//! 1. `BoardFlows` 当日实时板块榜（15:30 的盘后任务随后会用最终值覆盖同一批行）；
//! 2. `RealtimeQuotes` 当日实时涨幅，覆盖 `collect_board_picks` 的排序字段。
//!
//! 记账口径：这一轮开出的票 `source='board_rotation_pm'`、note 带「盘中14:50」，
//! 与盘后 `board_rotation` 分开，复盘时能直接比较两种时点。

use crate::data_gateway::grpc_source;
use crate::database::DatabaseManager;
use crate::monitor::{
    board_member, board_ranking_snapshot, quote_coverage::QuoteCoverage, ticket_entry_proposal,
    ticket_watch_pool,
};
use diesel::sql_types::{Integer, Nullable, Text};
use diesel::RunQueryDsl as _;
use std::collections::{HashMap, HashSet};

/// 盘中轮动的来源标记（与盘后 `board_rotation` 分开记）。
pub const INTRADAY_SOURCE: &str = "board_rotation_pm";
/// note 里的口径标签。
pub const INTRADAY_LABEL: &str = "盘中14:50";
/// 取当日榜 top 板块数，与 `BOARD_TOP_N` 对齐。
const TOP_BOARDS: usize = 10;

pub struct IntradayReport {
    pub boards: usize,
    pub member_codes: usize,
    pub quoted: usize,
    pub quote_coverage: QuoteCoverage,
    pub candidates: usize,
    pub opened: usize,
    pub picks: Vec<(String, String)>,
}

impl IntradayReport {
    pub fn summary_line(&self) -> String {
        format!(
            "[盘中选票] 板块 {} 个 / 成分 {} 只 / 有行情 {} 只 / 候选 {} / 新开 {} / 推送 {} 只 / {}",
            self.boards,
            self.member_codes,
            self.quoted,
            self.candidates,
            self.opened,
            self.picks.len(),
            self.quote_coverage.summary()
        )
    }
}

/// 只在收盘前采集，重启时不补跑已过期的盘中任务。
pub fn selection_window(time: chrono::NaiveTime) -> bool {
    (chrono::NaiveTime::from_hms_opt(14, 50, 0).unwrap()
        ..chrono::NaiveTime::from_hms_opt(15, 0, 0).unwrap())
        .contains(&time)
}

fn require_live_quotes(
    date: &str,
    now: chrono::NaiveDateTime,
    count: usize,
    requested: usize,
) -> Result<(), String> {
    if date != now.date().to_string() || !selection_window(now.time()) {
        return Err(format!("盘中选票已过采集窗口 date={date} now={now}"));
    }
    if requested == 0 || count * 100 < requested * 85 {
        return Err(format!(
            "盘中行情覆盖 {count}/{requested}，不足 85%，暂停新增和推送"
        ));
    }
    Ok(())
}

/// 每个交易日最多尝试一次。行情不足时不写票，保留独立的盘后选股。
pub async fn run(db: &DatabaseManager, date: &str) -> Result<IntradayReport, String> {
    // 1) 当日实时板块榜（BoardFlows；失败时函数内部已回退新浪，只有两路都失败才 Err）。
    let board_report = board_ranking_snapshot::refresh_board_rankings(db, date).await?;
    board_report.log();

    // 2) 当日榜单 top 板块 → 成分股（TDX 目录）。
    let members = board_member::build_from_ranking(db, date, TOP_BOARDS, 10_000).await?;
    members.log();
    if members.boards_ok == 0 || members.boards_ok * 100 < members.boards_total * 85 {
        return Err(format!(
            "板块成分覆盖不足 {}/{}，暂停盘中选票",
            members.boards_ok, members.boards_total
        ));
    }

    // 3) 涨停池 + 板块龙头：与盘后 15:40 同一口径，失败不阻断。
    let limit_up_codes = collect_limit_up_codes(date);
    let leader_codes = collect_leader_codes().await;

    // 4) top 板块成分股 → 实时涨幅。
    let codes = member_codes(db, date)?;
    let (pct_by_code, quote_coverage) = fetch_pct_map(&codes).await;
    let quoted = quote_coverage.accepted;
    require_live_quotes(
        date,
        chrono::Local::now().naive_local(),
        quoted,
        quote_coverage.requested,
    )?;
    let partial = quoted * 100 < quote_coverage.requested * 95
        || members.boards_ok * 100 < members.boards_total * 95;
    if partial {
        log::warn!("[盘中选票] 成分或报价覆盖不足 95%，每板块最多观察一只，不生成即时入场提醒");
    }

    // 5) 用实时涨幅建池（source=board_rotation_pm）。
    let live = ticket_watch_pool::LiveSnapshot {
        pct_by_code,
        label: INTRADAY_LABEL.to_string(),
        source: INTRADAY_SOURCE,
        partial,
    };
    let empty_members: HashMap<String, Vec<String>> = HashMap::new();
    let report = ticket_watch_pool::build_watch_pool(
        db,
        date,
        None,
        false,
        &limit_up_codes,
        &leader_codes,
        &empty_members,
        Some(&live),
    )?;
    report.log();

    if partial {
        return Ok(IntradayReport {
            boards: board_report.f3_count,
            member_codes: codes.len(),
            quoted,
            quote_coverage,
            candidates: report.candidates,
            opened: report.opened,
            picks: Vec::new(),
        });
    }

    // 6) 有买点的票立刻给入场区间（observing → entry_proposed），当日可执行。
    match ticket_entry_proposal::propose_intraday(db, date) {
        Ok(proposal) => log::info!("{}", proposal.summary_line()),
        Err(error) => log::warn!("[盘中选票] 入场参考失败: {error}"),
    }

    // 7) 本轮开出来的票（供推送）。
    let picks = tickets_for_source(db, date, INTRADAY_SOURCE)?;

    Ok(IntradayReport {
        boards: board_report.f3_count,
        member_codes: codes.len(),
        quoted,
        quote_coverage,
        candidates: report.candidates,
        opened: report.opened,
        picks,
    })
}

fn collect_limit_up_codes(date: &str) -> HashSet<String> {
    let Ok(bridge) = grpc_source::bridge_for("LimitPools") else {
        log::warn!("[盘中选票] 涨停池桥不可用，本轮退回涨幅排序");
        return HashSet::new();
    };
    let Ok(day) = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d") else {
        return HashSet::new();
    };
    match bridge.limit_pools(day) {
        Ok(batch) => batch
            .records()
            .iter()
            .map(|entry| entry.instrument.code().to_owned())
            .collect(),
        Err(error) => {
            log::warn!("[盘中选票] 涨停池拉取失败，本轮退回涨幅排序: {error}");
            HashSet::new()
        }
    }
}

pub async fn collect_leader_codes() -> HashSet<String> {
    use crate::data_gateway::board::{BoardDataGateway, BoardKind};
    let mut set = HashSet::new();
    for kind in [BoardKind::Industry, BoardKind::Concept] {
        match BoardDataGateway::default()
            .day1_flows(kind, TOP_BOARDS as u32)
            .await
        {
            Ok(batch) => {
                for fact in batch.records() {
                    if let Some(code) = &fact.leader_code {
                        let code = code.trim();
                        if !code.is_empty() {
                            set.insert(code.to_owned());
                        }
                    }
                }
            }
            Err(error) => log::warn!("[选票] 板块龙头拉取失败({kind:?}): {error}"),
        }
    }
    set
}

/// 当日榜 top 板块的成分股（去重）。
fn member_codes(db: &DatabaseManager, date: &str) -> Result<Vec<String>, String> {
    #[derive(diesel::QueryableByName)]
    struct CodeRow {
        #[diesel(sql_type = Text)]
        instrument_code: String,
    }
    let mut conn = db.get_conn().map_err(|error| error.to_string())?;
    let rows: Vec<CodeRow> = diesel::sql_query(
        "SELECT DISTINCT m.instrument_code \
           FROM board_member m \
           JOIN board_ranking_daily r \
             ON r.board_name = m.board_name AND r.trade_date = ?1 \
          WHERE r.rank_position < ?2 AND r.rank_fid IN ('f3','f62')
           AND datetime(r.fetched_at,'+8 hours') BETWEEN ?1 || ' 14:50:00' AND ?1 || ' 14:59:59'
           AND datetime(m.updated_at,'+8 hours') BETWEEN ?1 || ' 14:50:00' AND ?1 || ' 14:59:59'",
    )
    .bind::<Text, _>(date.to_owned())
    .bind::<Integer, _>(TOP_BOARDS as i32)
    .load(&mut *conn)
    .map_err(|error| format!("盘中候选成分查询失败: {error}"))?;
    Ok(rows.into_iter().map(|row| row.instrument_code).collect())
}

/// 行情桥要求 code 非空、无首尾空白且不重复；整批里只要有一只违规就全批失败。
fn normalized_unique_codes(codes: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    codes
        .iter()
        .filter_map(|code| {
            let code = code.trim();
            if code.is_empty() || !seen.insert(code.to_owned()) {
                None
            } else {
                Some(code.to_owned())
            }
        })
        .collect()
}

/// 批量拉实时涨幅；单批失败只记录，不影响其它批次。
async fn fetch_pct_map(codes: &[String]) -> (HashMap<String, f64>, QuoteCoverage) {
    let mut map = HashMap::new();
    let codes = normalized_unique_codes(codes);
    if codes.is_empty() {
        let coverage = QuoteCoverage::default();
        coverage.log("intraday");
        return (map, coverage);
    }
    let Ok(bridge) = grpc_source::bridge_for("RealtimeQuotes") else {
        log::warn!("[盘中选票] 行情桥不可用，本轮不选票");
        let failed = QuoteCoverage::failed(&codes);
        failed.log("intraday");
        return (map, failed);
    };
    let result = bridge.realtime_quotes_with_isolation(&codes).await;
    let coverage = QuoteCoverage::from_isolation(&codes, &result);
    if let Some(reason) = result.last_failure {
        log::warn!("[盘中选票] 行情子批失败 last_reason={reason}");
    }
    for quote in result.quotes {
        map.insert(quote.code, quote.change_percent);
    }
    coverage.log("intraday");
    (map, coverage)
}

fn tickets_for_source(
    db: &DatabaseManager,
    date: &str,
    source: &str,
) -> Result<Vec<(String, String)>, String> {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        code: String,
        #[diesel(sql_type = Nullable<Text>)]
        note: Option<String>,
    }
    let mut conn = db.get_conn().map_err(|error| error.to_string())?;
    let rows: Vec<Row> = diesel::sql_query(
        "SELECT code, note FROM ticket_lifecycle \
          WHERE open_date = ?1 AND source = ?2 ORDER BY code",
    )
    .bind::<Text, _>(date.to_owned())
    .bind::<Text, _>(source.to_owned())
    .load(&mut *conn)
    .map_err(|error| format!("盘中票查询失败: {error}"))?;
    Ok(rows
        .into_iter()
        .map(|row| (row.code, row.note.unwrap_or_default()))
        .collect())
}

/// 推送正文：只列本轮新开的票，附板块与实时涨幅；无票返回空串。
pub fn render_push(db: &DatabaseManager, report: &IntradayReport) -> String {
    if report.picks.is_empty() {
        return String::new();
    }
    let mut names: HashMap<String, String> = HashMap::new();
    if let Ok(mut conn) = db.get_conn() {
        for (code, _) in &report.picks {
            if let Some(name) = crate::monitor::buy_zone::resolve_name(&mut conn, code) {
                names.insert(code.clone(), name);
            }
        }
    }
    let mut text = format!(
        "【盘中选票 14:50】{} 只（板块 {} / 成分 {} / 有行情 {}）\n",
        report.picks.len(),
        report.boards,
        report.member_codes,
        report.quoted
    );
    for (code, note) in &report.picks {
        let name = names.get(code).map(|value| value.as_str()).unwrap_or("-");
        text.push_str(&format!("· {code} {name} ｜ {note}\n"));
    }
    text.push_str("口径：盘中按实时涨幅选；15:40 盘后还会再选一次（来源 board_rotation_pm / board_rotation 分开记账）。\n");
    text.push_str("假设执行、非真实收益。");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intraday_selection_needs_live_prices_before_close() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
        let check =
            |h, m, n| require_live_quotes("2026-12-21", day.and_hms_opt(h, m, 0).unwrap(), n, 100);
        assert!(check(14, 49, 100).is_err());
        assert!(check(14, 50, 1).is_err());
        assert!(check(14, 50, 84).is_err());
        assert!(check(14, 50, 85).is_ok());
        assert!(check(14, 50, 100).is_ok());
        assert!(check(14, 55, 0).is_err());
        assert!(check(15, 0, 100).is_err());
        assert!(check(21, 8, 100).is_err());
    }

    #[test]
    fn quote_codes_are_trimmed_unique_and_non_empty() {
        let got = normalized_unique_codes(&[
            " 600396 ".to_string(),
            "600396".to_string(),
            "".to_string(),
            "001216".to_string(),
        ]);
        assert_eq!(got, vec!["600396".to_string(), "001216".to_string()]);
    }
}
