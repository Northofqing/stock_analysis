//! 观察池定向监控（2026-10-18）。
//!
//! ## 为什么现在才做
//!
//! 技术条件一直齐备：`realtime_quotes_async` 存在、观察池 `ticket_lifecycle` 存在、
//! 主循环本来就是 30 秒一轮（`main.rs` 的 `sleep(Duration::from_secs(30))`）。
//! 之前把它列为"没做"只是因为没排优先级，不是做不了。
//!
//! ## 三条异动规则（任一命中）
//!
//! 1. **日内涨跌幅** 绝对值 >= 3%
//! 2. **相对上次观测价** 变动 >= 1%（捕捉盘中急拉急跌）
//! 3. **换手异常** —— 暂不实现，需要成交量字段，当前行情批次没带
//!
//! ## 边界
//!
//! - **只扫描**，不做决策、不改 `stage`，仅记录新闻去重键
//! - 去重由调用方负责（同一只票反复触发同一条规则时不该反复推送）
//! - 行情批次不完整（`Partial`）时照常返回能拿到的部分，但调用方应记录缺口
//! - 停牌票拿不到行情，自动不出现在结果里，这是正确行为不是 bug

use std::collections::{HashMap, HashSet};

use diesel::prelude::*;
use diesel::sql_types::{BigInt, Text};

use crate::data_gateway::GatewayBatch;
use crate::database::ticket_lifecycle;
use crate::database::DatabaseManager;
use crate::monitor::quote_coverage::QuoteCoverage;
use crate::monitor::{ticket_card, ticket_decision};

/// 日内涨跌幅阈值（%）
pub const DAY_CHANGE_THRESHOLD: f64 = 3.0;
/// 相对上次观测价的变动阈值（小数，0.01 = 1%）
pub const TICK_CHANGE_THRESHOLD: f64 = 0.01;
/// 新闻催化回看窗口（秒）。10 分钟足够覆盖盘中快讯，
/// 又不会把早上的新闻反复报出来。
pub const NEWS_LOOKBACK_SECS: i64 = 600;
/// 同板块关联票的涨幅阈值（%）。
///
/// 设 5% 而不是 3%：板块内每天都有一堆 3% 的票，报出来等于噪音；
/// 5% 以上才算「板块里有票在独立走强」，对判断板块是否还在有参考价值。
pub const PEER_CHANGE_THRESHOLD: f64 = 5.0;
/// 每轮最多查多少只关联票行情（保护行情接口，也避免日志爆炸）。
/// 同板块关联票单次最多拉取的候选数。
///
/// 200 会直接触发 provider 拒绝：Tencent 行情接口对单次批量有上限，
/// 超限返回 internal，导致每 30 秒刷一条 warn 且规则整轮跳过。
/// 50 是实测可用的批量；超出部分下一轮继续（`load_peer_alerts` 按板块分组，
/// 每个板块只报最强一只，50 只足以覆盖观察池 16 只票的同板块邻居）。
const PEER_QUERY_LIMIT: usize = 50;

#[derive(Debug, Clone)]
pub struct WatchAlert {
    pub code: String,
    pub name: String,
    pub price: f64,
    pub change_percent: f64,
    /// 触发了哪几条规则，用"；"分隔
    pub reason: String,
    /// 日线量价形态（放量滞涨/缩量涨停等），盘中只作参考。
    pub volume_price_note: Option<String>,
    /// 最新提案区间与现价位置；无提案时写原因。
    pub plan_note: Option<String>,
    /// 去重用的状态键（in_zone/above/below/abandon/no_plan/...）。
    /// 状态变化时即使未满 30 分钟也应推送。
    pub state_key: String,
    /// 是否已到涨停价附近（按板块 10cm/20cm/30cm 阈值判定）。
    /// 涨停当刻不可成交，文案必须说“强度确认”，不能写成买入机会。
    pub limit_up: bool,
}

impl WatchAlert {
    pub fn render(&self) -> String {
        if self.limit_up {
            let mut text = format!(
                "{} {} 现价 {:.2}（{:+.2}%）— 涨停强度确认，当前不可成交",
                self.code, self.name, self.price, self.change_percent
            );
            text.push_str(&format!("\n  触发: {}", self.reason));
            if let Some(note) = &self.plan_note {
                text.push_str(&format!("\n  提案 {note}"));
            }
            return text;
        }
        let mut text = format!(
            "{} {} 现价 {:.2}（{:+.2}%）— {}",
            self.code, self.name, self.price, self.change_percent, self.reason
        );
        let mut extras = Vec::new();
        if let Some(note) = &self.volume_price_note {
            // volume_price_note 已是 volume_description 输出（自带「量价」前缀），
            // 不重复加前缀（2026-12-08 审计：91% 定向监控出现「量价 量价」双前缀）。
            if note.starts_with("量价") {
                extras.push(note.clone());
            } else {
                extras.push(format!("量价 {note}"));
            }
        }
        if let Some(note) = &self.plan_note {
            extras.push(format!("提案 {note}"));
        }
        if !extras.is_empty() {
            text.push_str(&format!("\n  {}", extras.join("｜")));
        }
        text
    }
}

/// 监控标的：观察池全部 active ticket + 当前持仓。
fn watch_codes(conn: &mut SqliteConnection) -> Result<Vec<String>, String> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        code: String,
    }
    let mut set: HashSet<String> = HashSet::new();
    let rows: Vec<Row> =
        diesel::sql_query("SELECT code FROM ticket_lifecycle WHERE close_date IS NULL")
            .load(conn)
            .map_err(|e| e.to_string())?;
    for row in rows {
        set.insert(row.code);
    }
    for position in crate::portfolio::load_positions().unwrap_or_default() {
        set.insert(position.code);
    }
    let mut codes: Vec<String> = set.into_iter().collect();
    codes.sort();
    Ok(codes)
}

/// 行情请求要求「非空且唯一」，而 ticket/板块/概念三个来源可能有重复或空白。
/// 在发请求前统一清理，避免整批被 invalid_request 拒绝。
fn normalized_unique_codes(codes: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    codes
        .into_iter()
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

/// 扫描一轮。返回本轮触发的异动。
///
/// `last_prices` 是上一轮的观测价（调用方维护），用于判断盘中急变。
/// 首轮传空 map 即可 —— 此时只有"日内涨跌幅"规则能触发。
pub async fn scan(
    db: &DatabaseManager,
    last_prices: &HashMap<String, f64>,
) -> Result<Vec<WatchAlert>, String> {
    let (codes, news) = {
        let mut conn = db.get_conn().map_err(|e| e.to_string())?;
        let codes = normalized_unique_codes(watch_codes(&mut conn)?);
        if codes.is_empty() {
            return Ok(Vec::new());
        }
        let cutoff = chrono::Utc::now().timestamp() - NEWS_LOOKBACK_SECS;
        let news = load_fresh_news(&mut conn, &codes, cutoff);
        (codes, news)
    };

    // 新闻查询失败时仍运行价格和关联票规则。
    let news_hits = match news {
        Ok(hits) => {
            log::info!(
                "[观察池][P3.1] health=available rows={} watch_codes={}",
                hits.len(),
                codes.len()
            );
            hits
        }
        Err(error) => {
            log::warn!(
                "[观察池][P3.1] health=unavailable watch_codes={} error={}",
                codes.len(),
                error
            );
            log::warn!("[观察池] 新闻查询失败, 本轮只跑价格规则: {}", error);
            Vec::new()
        }
    };

    // P3.3: 同板块关联票异动。观察池的票今天可能不动，但它所在板块里
    // 已经有票在走强 —— 这是「板块还在不在」的直接证据，值得报。
    let peer_alerts = match load_peer_alerts(db, &codes).await {
        Ok(alerts) => alerts,
        Err(error) => {
            log::warn!("[观察池] 关联票查询失败, 本轮跳过该规则: {error}");
            HashMap::new()
        }
    };

    let bridge = crate::data_gateway::grpc_source::bridge_for("RealtimeQuotes")
        .map_err(|error| error.to_string())?;
    let quotes = match bridge.realtime_quotes_async(&codes).await {
        Ok(GatewayBatch::Available { records, .. }) => {
            QuoteCoverage::observed(&codes, &records).log("watch_main");
            records
        }
        Ok(GatewayBatch::VerifiedEmpty(_)) => {
            QuoteCoverage::observed(&codes, &[]).log("watch_main");
            return Ok(Vec::new());
        }
        // 整批被拒绝（停牌/无最新价/provider internal 等）时，二分隔离出坏票，
        // 好票继续参与异动判断；坏票本轮直接丢，不造价格（BR-222）。
        Err(error) => {
            let reason = error.reason_code().to_owned();
            let isolated = bridge.realtime_quotes_with_isolation(&codes).await;
            let mut coverage = QuoteCoverage::observed(&codes, &isolated.quotes);
            coverage.rejected = isolated.isolated.clone();
            coverage.batches = isolated.requests;
            coverage.log("watch_main_isolated");
            log::warn!(
                "[观察池] RealtimeQuotes 被 {} 拒绝, 二分隔离后取到 {} 只 / 隔离 {} 只 / 请求 {} 次{}",
                reason,
                isolated.quotes.len(),
                isolated.isolated.len(),
                isolated.requests,
                if isolated.isolated.is_empty() {
                    String::new()
                } else {
                    format!("（隔离: {}）", isolated.isolated.join(","))
                }
            );
            if isolated.quotes.is_empty() {
                return Ok(Vec::new());
            }
            isolated.quotes
        }
    };

    let mut news_by_code: HashMap<String, Vec<(i64, String)>> = HashMap::new();
    for hit in news_hits {
        news_by_code
            .entry(hit.code.clone())
            .or_default()
            .push((hit.id, hit.title));
    }

    let mut alerts: Vec<WatchAlert> = Vec::new();
    let mut notified_news: Vec<i64> = Vec::new();
    for quote in quotes {
        let mut reasons: Vec<String> = Vec::new();

        if quote.change_percent.abs() >= DAY_CHANGE_THRESHOLD {
            reasons.push(format!("日内 {:+.2}%", quote.change_percent));
        }

        if let Some(previous) = last_prices.get(&quote.code) {
            if *previous > 0.0 {
                let tick = (quote.price - *previous) / *previous;
                if tick.abs() >= TICK_CHANGE_THRESHOLD {
                    reasons.push(format!("较上次 {:+.2}%", tick * 100.0));
                }
            }
        }

        if let Some(items) = news_by_code.get(&quote.code) {
            if let Some((_, title)) = items.first() {
                let trimmed: String = title.chars().take(40).collect();
                if items.len() == 1 {
                    reasons.push(format!("新闻：{trimmed}"));
                } else {
                    reasons.push(format!("新闻 {} 条：{trimmed}", items.len()));
                }
                for (id, _) in items {
                    notified_news.push(*id);
                }
            }
        }

        if let Some(peers) = peer_alerts.get(&quote.code) {
            for peer in peers {
                reasons.push(format!(
                    "{}「{}」{} {} {:+.2}%",
                    peer.source, peer.board_name, peer.code, peer.name, peer.change_pct
                ));
            }
        }

        if reasons.is_empty() {
            continue;
        }
        let limit_up =
            quote.change_percent + 0.05 >= crate::monitor::ticket_regime::limit_up_pct(&quote.code);
        alerts.push(WatchAlert {
            code: quote.code,
            name: quote.name,
            price: quote.price,
            change_percent: quote.change_percent,
            reason: reasons.join("；"),
            volume_price_note: None,
            plan_note: None,
            state_key: "no_plan".to_string(),
            limit_up,
        });
    }

    enrich_alerts(db, &mut alerts);

    if !notified_news.is_empty() {
        if let Err(error) = db
            .get_conn()
            .map_err(|e| e.to_string())
            .and_then(|mut conn| mark_news_notified(&mut conn, &notified_news))
        {
            log::warn!("[观察池] 新闻去重写入失败，可能重复提醒: {error}");
        }
    }

    alerts.sort_by(|a, b| {
        b.change_percent
            .abs()
            .partial_cmp(&a.change_percent.abs())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(alerts)
}

/// 盘中给已触发的异动补量价/提案上下文；没有日线或提案时留空，不阻断价格告警。
fn enrich_alerts(db: &DatabaseManager, alerts: &mut [WatchAlert]) {
    if alerts.is_empty() {
        return;
    }
    let Ok(mut conn) = db.get_conn() else {
        return;
    };
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    for alert in alerts {
        if let Ok(view) = ticket_card::volume_price_before(&mut conn, &alert.code, &today) {
            if let Some(note) = ticket_card::volume_description(&view) {
                alert.volume_price_note = Some(note);
            }
        }
        let (note, state) = plan_state_for(&mut conn, &alert.code, alert.price);
        alert.plan_note = note;
        alert.state_key = state;
    }
}

fn plan_state_for(conn: &mut SqliteConnection, code: &str, price: f64) -> (Option<String>, String) {
    let Ok(Some(ticket)) = ticket_lifecycle::find_active_ticket(conn, code) else {
        return (None, "no_plan".to_string());
    };
    let Some(context) = ticket_card::latest_decision(conn, ticket.id).ok().flatten() else {
        return (None, "no_proposal".to_string());
    };
    let status = ticket_decision::latest_proposal_status(conn, ticket.id)
        .ok()
        .flatten();
    let terminal = matches!(
        status.map(|value| value.as_str()),
        Some("triggered" | "invalidated" | "expired" | "superseded")
    );
    let (state, mut note) = match (context.price_low, context.price_high) {
        (Some(low), Some(high)) if high > 0.0 => {
            classify_plan_state(price, low, high, context.abandon)
        }
        _ => ("no_range", "无区间".to_string()),
    };
    if terminal {
        note.push_str("｜提案已终态");
    }
    (Some(note), state.to_string())
}

fn classify_plan_state(
    price: f64,
    low: f64,
    high: f64,
    abandon: Option<f64>,
) -> (&'static str, String) {
    let zero_width = (high - low).abs() < 0.005;
    let range = if zero_width {
        format!("参考价 {low:.2}")
    } else {
        format!("区间 {low:.2}~{high:.2}")
    };
    if let Some(abandon) = abandon {
        if price <= abandon {
            return ("abandon", format!("{range}｜跌破放弃 {abandon:.2}"));
        }
    }
    if price > high {
        let state = if zero_width {
            "高于参考价"
        } else {
            "高于上沿"
        };
        ("above", format!("{range}｜{state}"))
    } else if price < low {
        let state = if zero_width {
            "低于参考价"
        } else {
            "低于下沿"
        };
        ("below", format!("{range}｜{state}"))
    } else if zero_width {
        ("in_zone", format!("{range}｜等于参考价"))
    } else {
        ("in_zone", format!("{range}｜在区间内"))
    }
}

/// 同板块里异动的一只票。
struct PeerHit {
    code: String,
    name: String,
    price: f64,
    change_pct: f64,
    /// 「同板块」/「同概念」——两个来源的强弱不同，文案里必须能分开
    source: &'static str,
    board_name: String,
}

/// 同板块关联票异动：观察池的票属于哪些板块，这些板块里今天还有谁在走强。
///
/// 为什么是「同板块」而不是「关联公司」：`chain_relation_candidate` 存的
/// 是产业环节（钢材/原料药），`object_code` 全部是 NULL，盯不了股价。
/// 目前唯一带可交易代码的关联关系是「同板块」，取自 `board_member`。
///
/// 每个板块只保留涨幅最高的一只，避免同一板块刷出十几条。
async fn load_peer_alerts(
    db: &DatabaseManager,
    codes: &[String],
) -> Result<HashMap<String, Vec<PeerHit>>, String> {
    #[derive(QueryableByName)]
    struct MemberRow {
        #[diesel(sql_type = Text)]
        board_code: String,
        #[diesel(sql_type = Text)]
        board_name: String,
        #[diesel(sql_type = Text)]
        instrument_code: String,
    }

    let mut conn = db.get_conn().map_err(|e| e.to_string())?;
    // 同时需要观察股所属板块及板块内其他成员。
    let members: Vec<MemberRow> =
        diesel::sql_query("SELECT board_code, board_name, instrument_code FROM board_member")
            .load(&mut conn)
            .map_err(|error| format!("板块成分查询失败: {error}"))?;
    drop(conn);

    let watched: HashSet<&str> = codes.iter().map(String::as_str).collect();
    let mut boards_of: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
    let mut board_members: HashMap<&str, Vec<&str>> = HashMap::new();
    for row in &members {
        board_members
            .entry(row.board_code.as_str())
            .or_default()
            .push(row.instrument_code.as_str());
        if watched.contains(row.instrument_code.as_str()) {
            boards_of
                .entry(row.instrument_code.as_str())
                .or_default()
                .push((row.board_code.as_str(), row.board_name.as_str()));
        }
    }

    log::info!(
        "[观察池][P3.3] board_member_rows={} watch_codes={} matched_watch={}",
        members.len(),
        codes.len(),
        boards_of.len()
    );

    let mut candidates: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for boards in boards_of.values() {
        for (board_code, _) in boards {
            if let Some(list) = board_members.get(board_code) {
                for code in list {
                    if watched.contains(code) || !seen.insert(code) {
                        continue;
                    }
                    candidates.push((*code).to_owned());
                    if candidates.len() >= PEER_QUERY_LIMIT {
                        break;
                    }
                }
            }
            if candidates.len() >= PEER_QUERY_LIMIT {
                break;
            }
        }
        if candidates.len() >= PEER_QUERY_LIMIT {
            break;
        }
    }
    // 批 2.5（拓 2.3，2026-10-24）：概念共现作为第二来源。
    // `stock_concepts` 覆盖 1265 只，比 `board_member` 的采集范围广；
    // 一次装载（ConceptIndex）后按票分组，不再逐票全表扫。
    let concept_map: HashMap<String, Vec<crate::monitor::concept_peers::Peer>> =
        match crate::monitor::concept_peers::ConceptIndex::load(db) {
            Ok(index) => index.peers_many(codes, crate::monitor::concept_peers::DEFAULT_MIN_SHARED),
            Err(error) => {
                log::warn!("[观察池] 概念装载失败, 本轮只用板块: {error}");
                HashMap::new()
            }
        };
    let mut candidate_set: HashSet<String> = candidates.iter().cloned().collect();
    'concept_candidates: for peers in concept_map.values() {
        for peer in peers {
            if candidates.len() >= PEER_QUERY_LIMIT {
                break 'concept_candidates;
            }
            if candidate_set.insert(peer.code.clone()) {
                candidates.push(peer.code.clone());
            }
        }
    }

    let candidates = normalized_unique_codes(candidates);
    if candidates.is_empty() {
        QuoteCoverage::default().log("watch_peer");
        return Ok(HashMap::new());
    }

    let bridge = match crate::data_gateway::grpc_source::bridge_for("RealtimeQuotes") {
        Ok(bridge) => bridge,
        Err(error) => {
            // 桥接器构造失败也要留下 coverage；否则验收只能看到旧的
            // “关联票查询失败”，无法区分源不可用和真的没有候选。
            QuoteCoverage::failed(&candidates).log("watch_peer_failed");
            return Err(format!("关联票行情拉取失败: {error}"));
        }
    };
    let quotes = {
        // provider 对一批里某些代码会整批返回 internal（常见于停牌/退市/
        // 板块成分里的陈旧代码）。不能因为一个坏代码把整组关联票丢掉：
        // 失败批次二分，直到隔离出单只坏票；coverage 记录每个子批次。
        let mut queue: std::collections::VecDeque<Vec<String>> = std::collections::VecDeque::new();
        queue.push_back(candidates.clone());
        let mut coverage = QuoteCoverage::default();
        let mut records = Vec::new();
        let mut last_error: Option<String> = None;
        while let Some(batch) = queue.pop_front() {
            match bridge.realtime_quotes_async(&batch).await {
                Ok(GatewayBatch::Available { records: got, .. }) => {
                    coverage.merge(QuoteCoverage::observed(&batch, &got));
                    records.extend(got);
                }
                Ok(GatewayBatch::VerifiedEmpty(_)) => {
                    coverage.merge(QuoteCoverage::observed(&batch, &[]));
                }
                Err(error) => {
                    last_error = Some(error.to_string());
                    if batch.len() > 1 {
                        let mid = batch.len() / 2;
                        queue.push_front(batch[mid..].to_vec());
                        queue.push_front(batch[..mid].to_vec());
                    } else {
                        coverage.merge(QuoteCoverage::failed(&batch));
                    }
                }
            }
        }
        coverage.log("watch_peer");
        if records.is_empty() && coverage.failed_batches > 0 && coverage.accepted == 0 {
            let detail = last_error.unwrap_or_else(|| "all batches failed".to_owned());
            return Err(format!("关联票行情拉取失败: {detail}"));
        }
        records
    };
    let by_code: HashMap<&str, &crate::data_gateway::RealtimeMarketQuote> = quotes
        .iter()
        .map(|quote| (quote.code.as_str(), quote))
        .collect();

    // subject -> board_code -> 最强的一只 peer
    let mut best: HashMap<String, HashMap<String, PeerHit>> = HashMap::new();
    for (subject, boards) in &boards_of {
        for (board_code, board_name) in boards {
            let Some(list) = board_members.get(board_code) else {
                continue;
            };
            for peer in list {
                if watched.contains(peer) {
                    continue;
                }
                let Some(quote) = by_code.get(peer) else {
                    continue;
                };
                if quote.change_percent < PEER_CHANGE_THRESHOLD {
                    continue;
                }
                let slot = best
                    .entry((*subject).to_owned())
                    .or_default()
                    .entry((*board_code).to_owned())
                    .or_insert_with(|| PeerHit {
                        code: quote.code.clone(),
                        name: quote.name.clone(),
                        price: quote.price,
                        change_pct: quote.change_percent,
                        source: "同板块",
                        board_name: (*board_name).to_owned(),
                    });
                if quote.change_percent > slot.change_pct {
                    slot.code = quote.code.clone();
                    slot.name = quote.name.clone();
                    slot.price = quote.price;
                    slot.change_pct = quote.change_percent;
                }
            }
        }
    }

    // 同概念只报最强一只（概念组多，逐组报会刷屏）。
    for (subject, peers) in &concept_map {
        for peer in peers {
            let Some(quote) = by_code.get(peer.code.as_str()) else {
                continue;
            };
            if quote.change_percent < PEER_CHANGE_THRESHOLD {
                continue;
            }
            let slot = best
                .entry(subject.clone())
                .or_default()
                .entry("concept".to_string())
                .or_insert_with(|| PeerHit {
                    code: quote.code.clone(),
                    name: quote.name.clone(),
                    price: quote.price,
                    change_pct: quote.change_percent,
                    source: "同概念",
                    board_name: peer.shared.join("、"),
                });
            if quote.change_percent > slot.change_pct {
                slot.code = quote.code.clone();
                slot.name = quote.name.clone();
                slot.price = quote.price;
                slot.change_pct = quote.change_percent;
                slot.board_name = peer.shared.join("、");
            }
        }
    }

    Ok(best
        .into_iter()
        .map(|(subject, boards)| (subject, boards.into_values().collect()))
        .collect())
}

#[derive(QueryableByName)]
struct FreshNews {
    #[diesel(sql_type = BigInt)]
    id: i64,
    #[diesel(sql_type = Text)]
    code: String,
    #[diesel(sql_type = Text)]
    title: String,
}

/// 先限定观察池再取最新 200 条，避免突发的池外新闻占满名额。
fn load_fresh_news(
    conn: &mut SqliteConnection,
    codes: &[String],
    cutoff: i64,
) -> Result<Vec<FreshNews>, String> {
    diesel::sql_query(
        "SELECT n.id, n.code, n.title
           FROM news_items n
          WHERE n.fetched_at > ?
            AND n.code IN (SELECT value FROM json_each(?))
            AND NOT EXISTS (
                  SELECT 1 FROM news_dedup d WHERE d.key = 'watch_news:' || n.id
                )
          ORDER BY n.published_at DESC, n.id DESC
          LIMIT 200",
    )
    .bind::<BigInt, _>(cutoff)
    .bind::<Text, _>(serde_json::to_string(codes).map_err(|e| e.to_string())?)
    .load(conn)
    .map_err(|error| format!("新闻查询失败: {error}"))
}

/// 记下已通知的新闻，避免下一轮重复。
fn mark_news_notified(conn: &mut SqliteConnection, ids: &[i64]) -> Result<usize, String> {
    diesel::sql_query(
        "INSERT INTO news_dedup (key)
         SELECT 'watch_news:' || value FROM json_each(?) WHERE true
         ON CONFLICT(key) DO NOTHING",
    )
    .bind::<Text, _>(serde_json::to_string(ids).map_err(|e| e.to_string())?)
    .execute(conn)
    .map_err(|error| error.to_string())
}

/// 定向监控内容感知去重判定（供 main 调用方）。
/// 同键*同内容*当日已推 → 抑制（静态状态如「涨停不可成交」价格不变，30min 冷却到期
/// 重推是纯噪声，2026-12-08 审计 353 条冗余）；内容变化但仍在 30min 窗内 → 抑制；否则推。
/// 状态变化（换 key）走 None 分支立即推。
pub fn directional_suppress(
    prev: Option<&(chrono::DateTime<chrono::Utc>, u64)>,
    content_hash: u64,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    if let Some((previous, prev_hash)) = prev {
        if *prev_hash == content_hash {
            return true;
        }
        if (now - *previous).num_minutes() < 30 {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_news_filters_before_the_limit_and_respects_cutoff_and_dedup() {
        use diesel::connection::SimpleConnection;
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        conn.batch_execute(
            "CREATE TABLE news_items(id INTEGER PRIMARY KEY, code TEXT, title TEXT, published_at, fetched_at);
             CREATE TABLE news_dedup(key TEXT PRIMARY KEY);
             WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<201)
             INSERT INTO news_items SELECT i,'outside','irrelevant',1000+i,101 FROM ids;
             INSERT INTO news_items VALUES (202,'watch','older',3,101),(203,'watch','newer',3,101),
                (204,'watch','expired',10,100),(205,'watch','sent',11,102),(206,NULL,'macro',12,101);
             INSERT INTO news_dedup VALUES ('watch_news:205');",
        ).unwrap();
        let hits = load_fresh_news(&mut conn, &["watch".into(), "watch".into()], 100).unwrap();
        assert_eq!(
            hits.iter().map(|hit| hit.id).collect::<Vec<_>>(),
            [203, 202]
        );
        assert_eq!(hits[0].title, "newer");
        assert_eq!(
            mark_news_notified(&mut conn, &[202, 203, 203, 205]).unwrap(),
            2
        );
        assert_eq!(mark_news_notified(&mut conn, &[202, 203]).unwrap(), 0);
        assert!(load_fresh_news(&mut conn, &["watch".into()], 100)
            .unwrap()
            .is_empty());
        let capped = load_fresh_news(&mut conn, &["outside".into()], 100).unwrap();
        assert_eq!(capped.len(), 200);
        assert_eq!(capped[0].id, 201);
        assert!(load_fresh_news(&mut conn, &[], 100).unwrap().is_empty());
    }

    #[test]
    fn directional_dedup_suppresses_identical_static_state() {
        // 2026-12-08 审计回归：静态「涨停不可成交」同内容每 30min 重推是噪声。
        let now = chrono::Utc::now();
        let h = 123u64;
        // 同内容已推（即使超 30min）→ 抑制（静态状态当日不重推）。
        let old = (now - chrono::Duration::minutes(45), h);
        assert!(directional_suppress(Some(&old), h, now));
        // 内容变化但 30min 窗内 → 抑制。
        let recent = (now - chrono::Duration::minutes(10), h);
        assert!(directional_suppress(Some(&recent), 999, now));
        // 内容变化且超 30min → 推（动态更新）。
        assert!(!directional_suppress(Some(&old), 999, now));
        // 首次（状态变化换 key）→ 推。
        assert!(!directional_suppress(None, h, now));
    }

    #[test]
    fn thresholds_are_documented_values() {
        assert!((DAY_CHANGE_THRESHOLD - 3.0).abs() < f64::EPSILON);
        assert!((TICK_CHANGE_THRESHOLD - 0.01).abs() < f64::EPSILON);
    }

    #[test]
    fn tick_detection_math() {
        let previous = 10.0_f64;
        let now = 10.15_f64;
        let tick = (now - previous) / previous;
        assert!(tick >= TICK_CHANGE_THRESHOLD);
        // 0.5% 变动不该触发
        let small = (10.05_f64 - previous) / previous;
        assert!(small < TICK_CHANGE_THRESHOLD);
    }

    #[test]
    fn alert_render_includes_code_and_name() {
        let alert = WatchAlert {
            code: "600703".to_string(),
            name: "三安光电".to_string(),
            price: 10.18,
            change_percent: -3.5,
            reason: "日内 -3.50%".to_string(),
            volume_price_note: None,
            plan_note: None,
            state_key: "no_plan".to_string(),
            limit_up: false,
        };
        let text = alert.render();
        assert!(text.contains("600703"));
        assert!(text.contains("三安光电"));
        assert!(text.contains("-3.50%"));
    }

    #[test]
    fn alert_render_includes_volume_and_plan_when_present() {
        let alert = WatchAlert {
            code: "002205".to_string(),
            name: "国统股份".to_string(),
            price: 10.10,
            change_percent: -1.20,
            reason: "较上次 -1.20%".to_string(),
            volume_price_note: Some("量价 缩量回调".to_string()),
            plan_note: Some("区间 10.25~10.85｜低于下沿".to_string()),
            state_key: "below".to_string(),
            limit_up: false,
        };
        let text = alert.render();
        assert!(text.contains("量价 缩量回调"));
        assert!(!text.contains("量价 量价"), "双前缀回归: {text}");
        assert!(!text.contains("5日量比"));
        assert!(text.contains("提案 区间 10.25~10.85"));
        assert!(text.contains("低于下沿"));
    }

    #[test]
    fn limit_up_alert_is_strength_not_buy_opportunity() {
        let alert = WatchAlert {
            code: "600703".to_string(),
            name: "三安光电".to_string(),
            price: 11.00,
            change_percent: 9.95,
            reason: "日内 +9.95%".to_string(),
            volume_price_note: None,
            plan_note: None,
            state_key: "limit_up".to_string(),
            limit_up: true,
        };
        let text = alert.render();
        assert!(text.contains("涨停强度确认，当前不可成交"));
        assert!(!text.contains("建议买入"));
    }

    #[test]
    fn classify_plan_state_covers_zone_and_abandon() {
        assert_eq!(
            classify_plan_state(10.50, 10.25, 10.85, Some(9.21)).0,
            "in_zone"
        );
        assert_eq!(
            classify_plan_state(10.90, 10.25, 10.85, Some(9.21)).0,
            "above"
        );
        assert_eq!(
            classify_plan_state(10.10, 10.25, 10.85, Some(9.21)).0,
            "below"
        );
        assert_eq!(
            classify_plan_state(9.10, 10.25, 10.85, Some(9.21)).0,
            "abandon"
        );
        let (state, note) = classify_plan_state(10.50, 10.50, 10.50, Some(9.21));
        assert_eq!(state, "in_zone");
        assert_eq!(note, "参考价 10.50｜等于参考价");
        assert_eq!(
            classify_plan_state(10.60, 10.50, 10.50, Some(9.21)).1,
            "参考价 10.50｜高于参考价"
        );
    }

    #[test]
    fn normalized_codes_trim_and_dedupe() {
        let got = normalized_unique_codes(vec![
            "001216".to_string(),
            " 001216 ".to_string(),
            "".to_string(),
            "  ".to_string(),
            "600396".to_string(),
            "600396".to_string(),
        ]);
        assert_eq!(got, vec!["001216".to_string(), "600396".to_string()]);
    }
}
