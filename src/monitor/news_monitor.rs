//! Registered business rules: BR-053.
//! 消息监控中枢（Phase 1.5 独立子系统）。
//!
//! 与价格扫描器平级，共用 SignalStateMachine + AlertRouter。
//! 运行窗口独立：消息通知时段来自启动时加载的 `config/strategy.toml`。
//!
//! 核心流程：采集 → 去重 → 实体关联 → 分类分级 → 衰减策略 → 告警

use crate::announcement::{self, AnnLevel};
use crate::monitor::detector::{AlertCategory, AlertDetail, AlertEvent, AlertLevel};
use crate::monitor::entity_linker::EntityLinker;
use chrono::{Local, Timelike};
use diesel::prelude::*;
use log::info;
use std::collections::HashSet;

// ── 消息类型 ──

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewsType {
    Flash,
    Policy,
    Announcement,
    Research,
}

impl NewsType {
    /// 衰减策略：快讯正常衰减，政策/公告开盘前不衰减
    pub fn decay_lambda(&self) -> f64 {
        match self {
            NewsType::Flash => 0.05,
            NewsType::Policy => 0.0,
            NewsType::Announcement => 0.0,
            NewsType::Research => 0.005,
        }
    }

    /// 开盘后衰减系数（政策/公告在 09:30 后切换到正常衰减）
    pub fn post_open_lambda(&self) -> f64 {
        match self {
            NewsType::Flash => 0.05,
            NewsType::Policy => 0.01,
            NewsType::Announcement => 0.01,
            NewsType::Research => 0.005,
        }
    }
}

// ── 消息事件 ──

#[derive(Debug, Clone)]
pub struct NewsEvent {
    pub title: String,
    pub source: String,
    pub news_type: NewsType,
    pub direction: i8,  // +1 利好, -1 利空, 0 中性
    pub importance: u8, // 1-5
    pub hits: Vec<crate::monitor::entity_linker::EntityHit>,
    pub received_at: chrono::DateTime<Local>,
}

// ── 消息监控器 ──

/// BR-224: 持久去重键的一次性认领结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DedupClaim {
    /// 本次调用是该键的第一个认领者。
    Claimed,
    /// 该键此前已被认领（同进程重复轮询或跨进程重启）。
    AlreadyClaimed,
    /// 去重存储不可用，认领结果未知；调用方必须显式失败，不得放行。
    Unavailable,
}

pub struct NewsMonitor {
    linker: EntityLinker,
    /// 已处理的事件标题（去重用）
    seen_titles: HashSet<String>,
    /// 被动统一新闻/公告源统计（用于舆情放量）
    passive_count_today: u64,
    /// 主动搜索统计（SerpAPI等，不计入舆情放量）
    active_count_today: u64,
    /// 告警计数器
    emergency_count: u32,
    important_count: u32,
    info_count: u32,
}

impl NewsMonitor {
    pub fn new() -> Self {
        let mut linker = EntityLinker::new();
        // 加载持仓
        if let Some(db) = crate::database::DatabaseManager::try_get() {
            if let Ok(positions) = db.get_all_open_positions() {
                for p in &positions {
                    linker.register_position(&p.code, &p.name);
                }
                info!("[NewsMonitor] 注册 {} 只持仓股", positions.len());
            }
        }
        // BR-138: explicit watch loading belongs to the outer monitor loop's
        // single background task. Constructor-time network/name resolution
        // must never delay policy or critical-flash startup.
        Self {
            linker,
            seen_titles: HashSet::new(),
            passive_count_today: 0,
            active_count_today: 0,
            emergency_count: 0,
            important_count: 0,
            info_count: 0,
        }
    }

    /// 新闻监控运行窗口由启动时加载的 `config/strategy.toml` 控制，默认 08:00 — 22:00。
    /// 覆盖盘前隔夜消息 + 盘中快讯 + 盘后公告高峰(21:00)。
    /// 修改 news_window_start_hour / news_window_end_hour 后需重启 monitor。
    pub fn should_run() -> bool {
        Self::should_run_at(Local::now().hour())
    }

    /// 可测试的窗口判断：按小时判断当前是否处于消息通知窗口。
    pub fn should_run_at(hour: u32) -> bool {
        let cfg = crate::config::get_monitor_config();
        let start = u32::from(cfg.news_window_start_hour);
        let end = u32::from(cfg.news_window_end_hour);

        if start >= end {
            return (8..22).contains(&hour);
        }

        hour >= start && hour < end
    }

    /// 处理已拉取的公告列表（去重+关联+分级，纯CPU无阻塞）
    /// `resolved_codes`: 异步预解析的 name→code 映射（补API缺失的代码）
    pub fn process_announcements(
        &mut self,
        anns: &[announcement::Announcement],
        resolved_codes: &std::collections::HashMap<String, String>,
    ) -> Vec<AlertEvent> {
        self.process_announcements_indexed(anns, resolved_codes)
            .into_iter()
            .map(|(_, event)| event)
            .collect()
    }

    /// BR-137: preserves each emitted alert's original provider-batch index so
    /// normalized dispositions can be joined without relying on optional or
    /// duplicate provider identities.
    pub fn process_announcements_indexed(
        &mut self,
        anns: &[announcement::Announcement],
        resolved_codes: &std::collections::HashMap<String, String>,
    ) -> Vec<(usize, AlertEvent)> {
        let mut events = Vec::new();
        let immediate_count = anns
            .iter()
            .filter(|announcement| {
                announcement::announcement_is_immediate_notification_candidate(announcement)
            })
            .count();
        let drop_local_only = anns.len().saturating_sub(immediate_count);
        self.passive_count_today += immediate_count as u64;
        // b011 P1-1: 漏斗计数 — 每级过滤器输出 进N→出M|丢弃原因分布
        let mut drop_seen_dup: usize = 0;
        let mut drop_no_match: usize = 0;

        for (input_index, ann) in anns.iter().enumerate().filter(|(_, announcement)| {
            announcement::announcement_is_immediate_notification_candidate(announcement)
        }) {
            // review #14: char_indices().nth() 找第 40 字符的 byte 边界, 一次性扫描,
            // 避免 chars().take(40).collect::<String>() + format! 双重分配.
            let title_prefix: &str = ann
                .title
                .char_indices()
                .nth(40)
                .map(|(i, _)| &ann.title[..i])
                .unwrap_or(&ann.title);
            let key = format!("ann:{title_prefix}");
            if !self.seen_titles.insert(key) {
                drop_seen_dup += 1;
                continue;
            }

            // 实体关联（纯 CPU 计算，但输入短不需要 spawn_blocking）
            let hits = self.linker.link(&ann.title);

            // 分级 (b013 P1-12: 计数移到 L1/L2 通过之后, 之前丢弃的公告不再膨胀 stats)
            let (level, cat) = match ann.level {
                AnnLevel::Emergency => (AlertLevel::Emergency, AlertCategory::ChainRisk),
                AnnLevel::Important => (AlertLevel::Important, AlertCategory::ChainRisk),
                AnnLevel::Info => (AlertLevel::Info, AlertCategory::FlashNews),
                AnnLevel::Skip => (AlertLevel::Info, AlertCategory::FlashNews),
            };

            // 名称/代码兜底：API 有时返回空，从标题解析
            let name = if ann.name.is_empty() {
                parse_company_from_title(&ann.title)
            } else {
                ann.name.clone()
            };
            let code = if ann.code.is_empty() {
                // 层级1: 反向索引查全名（已缓存过的 name→code）
                self.linker
                    .lookup_code_by_name(&name)
                    .map(|s| s.to_string())
                    // 层级2: entity_linker 模糊匹配（简称/片段）
                    .or_else(|| self.linker.link(&name).first().map(|h| h.code.clone()))
                    // 层级3: 外部预解析的 name→code（异步反查结果）
                    .or_else(|| resolved_codes.get(&name).cloned())
                    .unwrap_or_default()
            } else {
                ann.code.clone()
            };

            // 自学习：完整 name+code 缓存到反向索引
            if !name.is_empty() && !code.is_empty() {
                self.linker.register_name_code(&name, &code);
            }

            // L1 实体过滤：代码/名称精确匹配持仓自选
            let l1_match =
                self.linker.is_registered(&code, &name) || hits.iter().any(|h| h.confidence > 0.8);

            // L2 概念匹配：公告标题命中板块名 → 成份股里有我们的标的
            let mut l2_concept = String::new();
            let mut l2_codes: Vec<String> = Vec::new();
            if !l1_match {
                for (concept, codes) in self.linker.concept_index() {
                    if ann.title.contains(concept.as_str()) {
                        l2_concept = concept.clone();
                        l2_codes = codes.clone();
                        break;
                    }
                }
            }

            if !l1_match && l2_concept.is_empty() {
                drop_no_match += 1;
                continue; // L1和L2都不匹配 → 丢弃
            }

            // review #14: 用 String + write! 拼接, 避免每次 format! 触发 String 分配.
            // 先预算容量 (人均 ~30 字节), 减少 grow.
            let mut hit_summary = String::with_capacity(hits.len() * 32);
            for (i, h) in hits.iter().enumerate() {
                if i > 0 {
                    hit_summary.push_str(", ");
                }
                let _ = std::fmt::Write::write_fmt(
                    &mut hit_summary,
                    format_args!("{}({})", h.name, h.code),
                );
            }
            if !l2_concept.is_empty() {
                let _ = std::fmt::Write::write_fmt(
                    &mut hit_summary,
                    format_args!(", 板块'{}'关联: {}", l2_concept, l2_codes.join(",")),
                );
            }

            // 标题中剥离公司名前缀（避免和header的公司名重复）
            let short_title = strip_company_prefix(&ann.title, &name);

            match level {
                AlertLevel::Emergency => self.emergency_count += 1,
                AlertLevel::Important => self.important_count += 1,
                AlertLevel::Info => self.info_count += 1,
            }
            events.push((
                input_index,
                AlertEvent {
                    level,
                    category: cat,
                    code,
                    name,
                    message: format!("[公告] {} | {}", short_title, ann.reason),
                    detail: AlertDetail {
                        price: None,
                        change_pct: None,
                        volume_ratio: None,
                        main_flow_yi: None,
                        threshold: None,
                        news_title: Some(ann.title.clone()),
                        news_summary: {
                            // 回退链：正文 → API摘要 → 标题内容
                            if !ann.content.is_empty() {
                                Some(truncate_str(&ann.content, 150))
                            } else if !ann.summary.is_empty() {
                                Some(truncate_str(&ann.summary, 150))
                            } else {
                                // 最后回退：显示公告标题（剥离公司名前缀）
                                Some(truncate_str(&short_title, 100))
                            }
                        },
                        news_importance: None,
                        ai_decision: None,
                        t1_locked: false,
                        extra: if hit_summary.is_empty() {
                            None
                        } else {
                            Some(format!("命中: {hit_summary}"))
                        },
                    },
                    triggered_at: Local::now(),
                    routed_external_id: ann.external_id.clone(),
                },
            ));
        }

        // b011 P1-1: 漏斗可观测 — 32 条进 0 条出这类"静默归零"必须能一眼看出丢在哪级
        if !anns.is_empty() {
            log::info!(
                "[公告漏斗][BR-138] 实体关联: 进{} → 出{} | 本地生命周期={} 已见重复={} L1/L2未命中={}",
                anns.len(),
                events.len(),
                drop_local_only,
                drop_seen_dup,
                drop_no_match
            );
        }
        events
    }

    /// 对快讯文本做关联+分级（供外部轮询调用）。
    /// 支持重要性跳跃击穿：官方公告/标星快讯可突破30分钟去重缓存。
    pub fn process_flash(
        &mut self,
        title: &str,
        source: &str,
        importance: u8,
    ) -> Option<AlertEvent> {
        let key = format!("flash:{}", &title.chars().take(40).collect::<String>());
        // 击穿检测：来源升级或重要级跳跃
        let should_bypass = source.contains("公告") || importance >= 4;
        if !should_bypass && !self.seen_titles.insert(key.clone()) {
            return None;
        }
        if should_bypass {
            self.seen_titles.insert(key);
        }
        self.passive_count_today += 1;

        let hits = self.linker.link(title);

        // 分级：命中持仓 → 升级
        let has_position = hits.iter().any(|h| h.confidence > 0.8);
        let level = match (importance, has_position) {
            (4.., true) => AlertLevel::Emergency,
            (3.., true) => AlertLevel::Important,
            (4.., false) => AlertLevel::Important,
            (2.., false) => AlertLevel::Info,
            _ => return None,
        };

        let hit_names: Vec<String> = hits
            .iter()
            .map(|h| format!("{}({})", h.name, h.code))
            .collect();

        Some(AlertEvent {
            level,
            category: AlertCategory::FlashNews,
            code: hits.first().map(|h| h.code.clone()).unwrap_or_default(),
            name: hits.first().map(|h| h.name.clone()).unwrap_or_default(),
            message: format!("[{}] {}", source, title),
            detail: AlertDetail {
                price: None,
                change_pct: None,
                volume_ratio: None,
                main_flow_yi: None,
                threshold: None,
                news_title: Some(title.to_string()),
                news_summary: None,
                news_importance: Some(importance),
                ai_decision: None,
                t1_locked: false,
                extra: if hit_names.is_empty() {
                    None
                } else {
                    Some(format!("命中: {}", hit_names.join(", ")))
                },
            },
            triggered_at: Local::now(),
            routed_external_id: None,
        })
    }

    /// 统计摘要
    pub fn stats(&self) -> String {
        format!(
            "被动{}条/主动{}条 | 🔴{} 🟠{} 🟡{}",
            self.passive_count_today,
            self.active_count_today,
            self.emergency_count,
            self.important_count,
            self.info_count
        )
    }

    /// 标记主动搜索（不计入舆情放量统计）
    pub fn mark_active_search(&mut self, count: u64) {
        self.active_count_today += count;
    }

    /// 暴露 linker 引用（供外部预查 name→code）
    pub fn linker_ref(&self) -> &EntityLinker {
        &self.linker
    }

    /// 暴露 linker 可变引用（供外部注入概念索引）
    pub fn linker_mut(&mut self) -> &mut EntityLinker {
        &mut self.linker
    }

    /// 将 seen_titles 批量写入 news_dedup 表，每 5 分钟调用一次
    pub fn flush_dedup(&self) {
        let Some(db) = crate::database::DatabaseManager::try_get() else {
            return;
        };
        let mut conn = match db.get_conn() {
            Ok(c) => c,
            Err(_) => return,
        };
        // 单事务内多行批量 INSERT，避免逐行 fsync 和逐行 SQL 解析
        let keys: Vec<&String> = self.seen_titles.iter().collect();
        let _ = conn.transaction::<_, diesel::result::Error, _>(|conn| {
            for chunk in keys.chunks(200) {
                let placeholders = std::iter::repeat_n("(?)", chunk.len())
                    .collect::<Vec<_>>()
                    .join(",");
                let sql = format!("INSERT OR IGNORE INTO news_dedup(key) VALUES {placeholders}");
                let mut q = diesel::sql_query(sql).into_boxed::<diesel::sqlite::Sqlite>();
                for k in chunk {
                    q = q.bind::<diesel::sql_types::Text, _>(*k);
                }
                q.execute(&mut *conn)?;
            }
            Ok(())
        });
    }

    /// BR-224: 一次性认领持久去重键。返回 `Claimed` 表示本进程是第一个认领者。
    ///
    /// 与 `seen_titles` 的进程内 `HashSet` 不同，本方法直接落 `news_dedup`
    /// 表并依赖 `INSERT OR IGNORE` 的受影响行数判定，因此对同一天内的重复轮询
    /// 和进程重启都成立。数据库不可用时返回 `Unavailable`，**不得**被调用方
    /// 当作 `Claimed` 处理。
    pub fn claim_dedup_key(key: &str) -> DedupClaim {
        let Some(db) = crate::database::DatabaseManager::try_get() else {
            return DedupClaim::Unavailable;
        };
        let mut conn = match db.get_conn() {
            Ok(conn) => conn,
            Err(_) => return DedupClaim::Unavailable,
        };
        let inserted = diesel::sql_query("INSERT OR IGNORE INTO news_dedup(key) VALUES (?)")
            .bind::<diesel::sql_types::Text, _>(key)
            .execute(&mut *conn);
        match inserted {
            Ok(1) => DedupClaim::Claimed,
            Ok(_) => DedupClaim::AlreadyClaimed,
            Err(_) => DedupClaim::Unavailable,
        }
    }

    /// BR-224: 释放此前认领的去重键。返回 `false` 表示释放未确认成功。
    pub fn release_dedup_key(key: &str) -> bool {
        let Some(db) = crate::database::DatabaseManager::try_get() else {
            return false;
        };
        let mut conn = match db.get_conn() {
            Ok(conn) => conn,
            Err(_) => return false,
        };
        diesel::sql_query("DELETE FROM news_dedup WHERE key = ?")
            .bind::<diesel::sql_types::Text, _>(key)
            .execute(&mut *conn)
            .is_ok()
    }

    /// 启动时从 news_dedup 恢复今天的 seen_titles，清理过期 key
    pub fn restore_dedup(&mut self) {
        let Some(db) = crate::database::DatabaseManager::try_get() else {
            return;
        };
        let mut conn = match db.get_conn() {
            Ok(c) => c,
            Err(_) => return,
        };
        let shanghai = chrono::FixedOffset::east_opt(8 * 60 * 60).expect("Shanghai offset");
        let today = chrono::Utc::now().with_timezone(&shanghai).date_naive();
        match restore_dedup_on(&mut conn, today) {
            Ok(keys) => self.seen_titles.extend(keys),
            Err(error) => log::warn!("[NewsMonitor] 持久去重恢复失败: {error}"),
        }
    }
}

/// Existing databases store SQLite `datetime('now')` in UTC. Compare both
/// restoration and cleanup against the same Shanghai midnight in that format;
/// changing CREATE IF NOT EXISTS would not migrate an existing table.
fn restore_dedup_on(
    conn: &mut diesel::SqliteConnection,
    today: chrono::NaiveDate,
) -> diesel::QueryResult<Vec<String>> {
    #[derive(QueryableByName)]
    struct DedupKey {
        #[diesel(sql_type = diesel::sql_types::Text)]
        key: String,
    }
    let cutoff = (today.and_hms_opt(0, 0, 0).expect("midnight") - chrono::Duration::hours(8))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    conn.transaction(|conn| {
        let keys = diesel::sql_query("SELECT key FROM news_dedup WHERE created_at >= ?1")
            .bind::<diesel::sql_types::Text, _>(&cutoff)
            .load::<DedupKey>(conn)?;
        diesel::sql_query("DELETE FROM news_dedup WHERE created_at < ?1")
            .bind::<diesel::sql_types::Text, _>(&cutoff)
            .execute(conn)?;
        Ok(keys.into_iter().map(|row| row.key).collect())
    })
}

/// L2 概念索引刷新（独立函数，在 blocking worker 中执行同步 Gateway 调用）。
///
/// BR-188: 对完整监控代码集合逐证券取得 Magic TDX memberships；任一请求
/// 失败即拒绝本轮，不能安装部分索引。全体来源确认空是可提交的空索引。
/// L2 概念索引整批 deadline。超过预算即拒绝本轮、保留上一份索引；
/// 避免 35s/只 × 全量把 L2 刷新拖到 15:40（观察池/盘后任务窗口）。
const L2_CONCEPT_INDEX_BATCH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

pub fn refresh_concept_index_blocking(
    our_codes: &std::collections::HashSet<String>,
) -> Result<std::collections::HashMap<String, Vec<String>>, String> {
    let gateway = crate::data_gateway::BoardDataGateway::production_tdx();
    let deadline = std::time::Instant::now() + L2_CONCEPT_INDEX_BATCH_DEADLINE;
    const BACKOFF: std::time::Duration = std::time::Duration::from_millis(800);
    // 2026-10-27：桥的连接池偶发 attestation 失败会让单只票在 35s 后被取消，
    // 而索引是「全体成功才安装」，一次瞬时取消就废掉整轮。
    // 这里对单只票重试一次（800ms 退避），仍失败才按原语义拒绝整批。
    build_concept_index_from_memberships(our_codes, Some(deadline), |code| {
        let mut attempt = 0u8;
        loop {
            match gateway.memberships_blocking(code) {
                Ok(batch) => return Ok(batch),
                Err(error) => {
                    let message = format!("code={code} memberships Gateway 失败: {error}");
                    if attempt == 0
                        && error.retryable()
                        && std::time::Instant::now() + BACKOFF < deadline
                    {
                        attempt = 1;
                        log::warn!("[BR-188] {message}；800ms 后重试一次");
                        std::thread::sleep(BACKOFF);
                        if std::time::Instant::now() >= deadline {
                            return Err(message);
                        }
                    } else {
                        return Err(message);
                    }
                }
            }
        }
    })
}

fn build_concept_index_from_memberships<F>(
    our_codes: &std::collections::HashSet<String>,
    deadline: Option<std::time::Instant>,
    mut fetch: F,
) -> Result<std::collections::HashMap<String, Vec<String>>, String>
where
    F: FnMut(
        &str,
    ) -> Result<
        crate::data_gateway::GatewayBatch<crate::data_gateway::BoardMembershipRecord>,
        String,
    >,
{
    use crate::data_gateway::{BoardKind, GatewayBatch};
    use std::collections::{BTreeMap, BTreeSet};

    let mut codes: Vec<&str> = our_codes.iter().map(String::as_str).collect();
    codes.sort_unstable();
    let total = codes.len();
    let mut by_board: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for (processed, code) in codes.iter().enumerate() {
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Err(format!(
                "L2 concept index batch deadline exceeded after {processed}/{total} codes; keep previous index"
            ));
        }
        let batch = fetch(code)?;
        // 请求开始于截止前、但在截止后才返回：不能在超时后安装整批索引。
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Err(format!(
                "L2 concept index batch deadline exceeded after {}/{total} codes; keep previous index",
                processed + 1
            ));
        }
        let evidence = batch.evidence();
        match &batch {
            GatewayBatch::Available { records, .. } => {
                if records.is_empty() {
                    return Err(format!("code={code} memberships 返回非法 Available 空批次"));
                }
                for record in records {
                    if record.instrument_code != *code {
                        return Err(format!(
                            "code={code} memberships 身份不一致: returned={}",
                            record.instrument_code
                        ));
                    }
                    if record.kind != BoardKind::Concept {
                        continue;
                    }
                    if record.board_name.trim() != record.board_name
                        || record.board_name.is_empty()
                        || record.board_code.trim() != record.board_code
                        || record.board_code.is_empty()
                    {
                        return Err(format!(
                            "code={code} memberships 含非法概念板块身份: code={:?} name={:?}",
                            record.board_code, record.board_name
                        ));
                    }
                    by_board
                        .entry(record.board_name.clone())
                        .or_default()
                        .insert((*code).to_owned());
                }
                log::info!(
                    "[NewsMonitor][BR-188] code={} status=available records={} provider={:?} observed_at={} batch_id={}",
                    code,
                    records.len(),
                    evidence.provider,
                    evidence.observed_at,
                    evidence.batch_id
                );
            }
            GatewayBatch::VerifiedEmpty(_) => {
                log::info!(
                    "[NewsMonitor][BR-188] code={} status=verified_empty provider={:?} observed_at={} batch_id={}",
                    code,
                    evidence.provider,
                    evidence.observed_at,
                    evidence.batch_id
                );
            }
        }
    }

    let index = by_board
        .into_iter()
        .map(|(board, codes)| (board, codes.into_iter().collect()))
        .collect::<std::collections::HashMap<_, _>>();
    log::info!(
        "[NewsMonitor][BR-188] L2 membership index status=available tracked_codes={} concept_boards={}",
        codes.len(),
        index.len()
    );
    Ok(index)
}

impl Default for NewsMonitor {
    fn default() -> Self {
        Self::new()
    }
}

// review #15: 委托给 util::truncate_chars (DRY, 之前 news_monitor + notification
// 各自实现了一份字节级相同的 truncate).
fn truncate_str(s: &str, max: usize) -> String {
    crate::util::truncate_chars(s, max)
}

/// 从公告标题中提取公司名（格式："公司名:公告内容" 或 "公司名关于..."）
fn parse_company_from_title(title: &str) -> String {
    // 取冒号前部分
    if let Some(pos) = title.find(['：', ':']) {
        let prefix = title[..pos].trim();
        if prefix.chars().count() >= 2 && prefix.chars().count() <= 8 {
            return prefix.to_string();
        }
    }
    // 取"关于"前部分（如"达实智能关于..."）
    if let Some(pos) = title.find("关于") {
        let prefix = title[..pos].trim();
        if prefix.chars().count() >= 2 && prefix.chars().count() <= 8 {
            return prefix.to_string();
        }
    }
    String::new()
}

/// 从标题中剥离公司名前缀（"达实智能:关于XXX" → "关于XXX"）
fn strip_company_prefix(title: &str, name: &str) -> String {
    if name.is_empty() {
        return title.to_string();
    }
    // "公司名:内容" 或 "公司名：内容"
    for sep in [":", "："] {
        if let Some(rest) = title.strip_prefix(&format!("{}{}", name, sep)) {
            return rest.trim().to_string();
        }
    }
    // "公司名关于内容"
    if let Some(rest) = title.strip_prefix(name) {
        return rest.trim().to_string();
    }
    title.to_string()
}

/// Resolve a company name only through the unified identity contract.
///
/// The in-process linker is attempted by the caller first. The released Magic
/// contracts do not yet expose a verified name-to-code lookup, so a miss stays
/// explicit instead of reintroducing a consumer-owned suggestion protocol.
pub async fn resolve_code_by_name(name: &str) -> anyhow::Result<Option<String>> {
    let name = name.trim();
    if name.chars().count() < 2 {
        anyhow::bail!("公告公司名过短，无法反查证券身份: {name:?}");
    }
    anyhow::bail!(
        "公告公司名 {name:?} 未命中本地 Linker，且当前 Magic 数据契约不支持可验证的公司名反查；BR-164 禁止旧协议回退"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_shanghai_midnight_retains_utc_evening_and_restart_claim() {
        let mut conn = diesel::SqliteConnection::establish(":memory:").unwrap();
        diesel::sql_query("CREATE TABLE news_dedup (key TEXT PRIMARY KEY, created_at TEXT NOT NULL DEFAULT (datetime('now')))")
            .execute(&mut conn).unwrap();
        diesel::sql_query("INSERT INTO news_dedup VALUES ('old','2026-10-06 15:59:59'),('midnight','2026-10-06 16:00:00'),('early','2026-10-06 23:59:59'),('morning','2026-10-07 00:00:00')")
            .execute(&mut conn).unwrap();
        let today = chrono::NaiveDate::from_ymd_opt(2026, 10, 7).unwrap();
        let restored: std::collections::BTreeSet<_> = restore_dedup_on(&mut conn, today)
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(
            restored,
            ["midnight", "early", "morning"].map(String::from).into()
        );
        for key in &restored {
            assert_eq!(
                diesel::sql_query("INSERT OR IGNORE INTO news_dedup(key) VALUES (?1)")
                    .bind::<diesel::sql_types::Text, _>(key)
                    .execute(&mut conn)
                    .unwrap(),
                0
            );
        }
        assert_eq!(restore_dedup_on(&mut conn, today).unwrap().len(), 3);
        assert!(restore_dedup_on(&mut conn, today.succ_opt().unwrap())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn dedup_restore_cleanup_error_rolls_back_and_keeps_claims() {
        let mut conn = diesel::SqliteConnection::establish(":memory:").unwrap();
        diesel::sql_query("CREATE TABLE news_dedup (key TEXT PRIMARY KEY, created_at TEXT NOT NULL DEFAULT (datetime('now')))")
            .execute(&mut conn).unwrap();
        diesel::sql_query("INSERT INTO news_dedup VALUES ('old','2026-10-06 15:59:59'),('early','2026-10-06 23:00:00')")
            .execute(&mut conn).unwrap();
        diesel::sql_query("CREATE TRIGGER deny_dedup_delete BEFORE DELETE ON news_dedup BEGIN SELECT RAISE(ABORT,'TEST_CODE_cleanup_failure'); END")
            .execute(&mut conn).unwrap();
        let today = chrono::NaiveDate::from_ymd_opt(2026, 10, 7).unwrap();
        assert!(restore_dedup_on(&mut conn, today).is_err());
        diesel::sql_query("DROP TRIGGER deny_dedup_delete")
            .execute(&mut conn)
            .unwrap();
        assert_eq!(
            restore_dedup_on(&mut conn, today.pred_opt().unwrap())
                .unwrap()
                .len(),
            2
        );
    }

    fn membership_batch(
        batch_id: &str,
        records: Vec<crate::data_gateway::BoardMembershipRecord>,
    ) -> crate::data_gateway::GatewayBatch<crate::data_gateway::BoardMembershipRecord> {
        crate::data_gateway::GatewayBatch::Available {
            records,
            evidence: crate::data_gateway::BatchEvidence {
                provider: crate::market_domain::ProviderId::Tdx,
                source: "TEST_CODE_tdx-block-files".to_owned(),
                source_at: None,
                observed_at: "1785290400.000000000".to_owned(),
                batch_id: batch_id.to_owned(),
            },
        }
    }

    fn membership(
        instrument_code: &str,
        board_code: &str,
        board_name: &str,
        kind: crate::data_gateway::BoardKind,
    ) -> crate::data_gateway::BoardMembershipRecord {
        crate::data_gateway::BoardMembershipRecord {
            instrument_code: instrument_code.to_owned(),
            board_code: board_code.to_owned(),
            board_name: board_name.to_owned(),
            kind,
        }
    }

    #[test]
    fn br188_concept_index_consumes_complete_target_memberships_only() {
        use crate::data_gateway::BoardKind;

        let codes = std::collections::HashSet::from([
            "TEST_CODE_000002".to_owned(),
            "TEST_CODE_000001".to_owned(),
        ]);
        let index = build_concept_index_from_memberships(&codes, None, |code| {
            let records = match code {
                "TEST_CODE_000001" => vec![
                    membership(code, "tdx:concept:机器人", "机器人", BoardKind::Concept),
                    membership(code, "tdx:industry:工业", "工业", BoardKind::Industry),
                    membership(code, "tdx:region:深圳", "深圳", BoardKind::Region),
                ],
                "TEST_CODE_000002" => vec![
                    membership(code, "tdx:concept:机器人", "机器人", BoardKind::Concept),
                    membership(code, "tdx:concept:人工智能", "人工智能", BoardKind::Concept),
                ],
                other => panic!("unexpected TEST_CODE identity {other}"),
            };
            Ok(membership_batch(
                &format!("TEST_CODE_batch_{code}"),
                records,
            ))
        })
        .unwrap();

        assert_eq!(
            index["机器人"],
            vec!["TEST_CODE_000001", "TEST_CODE_000002"]
        );
        assert_eq!(index["人工智能"], vec!["TEST_CODE_000002"]);
        assert!(!index.contains_key("工业"));
        assert!(!index.contains_key("深圳"));
    }

    #[test]
    fn br188_concept_index_accepts_complete_verified_empty_and_rejects_partial_failure() {
        let codes = std::collections::HashSet::from(["TEST_CODE_000001".to_owned()]);
        let empty = build_concept_index_from_memberships(&codes, None, |_| {
            Ok(crate::data_gateway::GatewayBatch::VerifiedEmpty(
                crate::data_gateway::BatchEvidence {
                    provider: crate::market_domain::ProviderId::Tdx,
                    source: "TEST_CODE_tdx-block-files".to_owned(),
                    source_at: None,
                    observed_at: "1785290400.000000000".to_owned(),
                    batch_id: "TEST_CODE_empty_memberships".to_owned(),
                },
            ))
        })
        .unwrap();
        assert!(empty.is_empty());

        let codes = std::collections::HashSet::from([
            "TEST_CODE_000001".to_owned(),
            "TEST_CODE_000002".to_owned(),
        ]);
        let error = build_concept_index_from_memberships(&codes, None, |code| {
            if code == "TEST_CODE_000002" {
                return Err("TEST_CODE provider unavailable".to_owned());
            }
            Ok(membership_batch(
                "TEST_CODE_first",
                vec![membership(
                    code,
                    "tdx:concept:机器人",
                    "机器人",
                    crate::data_gateway::BoardKind::Concept,
                )],
            ))
        })
        .unwrap_err();
        assert!(error.contains("provider unavailable"));
    }

    #[test]
    fn br188_concept_index_rejects_mismatched_returned_instrument() {
        let codes = std::collections::HashSet::from(["TEST_CODE_000001".to_owned()]);
        let error = build_concept_index_from_memberships(&codes, None, |_| {
            Ok(membership_batch(
                "TEST_CODE_mismatch",
                vec![membership(
                    "TEST_CODE_000002",
                    "tdx:concept:机器人",
                    "机器人",
                    crate::data_gateway::BoardKind::Concept,
                )],
            ))
        })
        .unwrap_err();
        assert!(error.contains("身份不一致"));
    }

    #[test]
    fn br188_concept_index_rejects_batch_that_returns_after_deadline() {
        let codes = std::collections::HashSet::from(["TEST_CODE_000001".to_owned()]);
        let deadline = Some(std::time::Instant::now() + std::time::Duration::from_millis(5));
        let error = build_concept_index_from_memberships(&codes, deadline, |code| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            Ok(membership_batch(
                "TEST_CODE_late",
                vec![membership(
                    code,
                    "tdx:concept:机器人",
                    "机器人",
                    crate::data_gateway::BoardKind::Concept,
                )],
            ))
        })
        .unwrap_err();
        assert!(error.contains("batch deadline"), "{error}");
        assert!(error.contains("1/1"), "{error}");
    }

    #[test]
    fn br188_concept_index_batch_deadline_blocks_fetch_when_expired() {
        let codes = std::collections::HashSet::from([
            "TEST_CODE_000001".to_owned(),
            "TEST_CODE_000002".to_owned(),
        ]);
        let mut fetched = 0usize;
        let expired = std::time::Instant::now() - std::time::Duration::from_millis(1);
        let error = build_concept_index_from_memberships(&codes, Some(expired), |code| {
            fetched += 1;
            Ok(membership_batch(
                "TEST_CODE_deadline",
                vec![membership(
                    code,
                    "tdx:concept:机器人",
                    "机器人",
                    crate::data_gateway::BoardKind::Concept,
                )],
            ))
        })
        .unwrap_err();
        assert!(error.contains("batch deadline"), "{error}");
        assert!(error.contains("0/2"), "{error}");
        assert_eq!(
            fetched, 0,
            "deadline must be checked before the first fetch"
        );
    }

    #[test]
    fn br188_concept_index_batch_deadline_stops_after_partial_progress() {
        let codes = std::collections::HashSet::from([
            "TEST_CODE_000001".to_owned(),
            "TEST_CODE_000002".to_owned(),
        ]);
        let mut fetched = 0usize;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(30);
        let error = build_concept_index_from_memberships(&codes, Some(deadline), |code| {
            fetched += 1;
            std::thread::sleep(std::time::Duration::from_millis(40));
            Ok(membership_batch(
                "TEST_CODE_deadline",
                vec![membership(
                    code,
                    "tdx:concept:机器人",
                    "机器人",
                    crate::data_gateway::BoardKind::Concept,
                )],
            ))
        })
        .unwrap_err();
        assert!(error.contains("batch deadline"), "{error}");
        assert!(error.contains("1/2"), "{error}");
        assert_eq!(fetched, 1);
    }

    #[test]
    fn test_news_type_decay() {
        assert!((NewsType::Flash.decay_lambda() - 0.05).abs() < 0.01);
        assert!((NewsType::Policy.decay_lambda() - 0.0).abs() < 0.01); // 开盘前不衰减
        assert!((NewsType::Announcement.decay_lambda() - 0.0).abs() < 0.01);
        assert!((NewsType::Policy.post_open_lambda() - 0.01).abs() < 0.01); // 开盘后恢复
    }

    #[test]
    fn test_should_run_detects_session() {
        let _ = NewsMonitor::should_run(); // 不应 panic
    }

    #[test]
    fn test_should_run_at_uses_configured_window() {
        assert!(!NewsMonitor::should_run_at(7));
        assert!(NewsMonitor::should_run_at(8));
        assert!(NewsMonitor::should_run_at(21));
        assert!(!NewsMonitor::should_run_at(22));
    }

    #[test]
    fn test_process_flash_with_hit() {
        let mut nm = NewsMonitor::new();
        nm.linker.register_position("TEST_CODE_000547", "航天发展");
        let event = nm.process_flash("航天发展获大额订单", "金十", 4);
        assert!(event.is_some());
        assert_eq!(event.unwrap().level, AlertLevel::Emergency); // 重要+命中持仓=紧急
    }

    #[test]
    fn test_process_flash_no_hit_low_importance() {
        let mut nm = NewsMonitor::new();
        let event = nm.process_flash("普通行业新闻", "金十", 1);
        assert!(event.is_none()); // 不重要且未命中 → 静默
    }

    #[test]
    fn test_dedup_blocks_duplicate() {
        let mut nm = NewsMonitor::new();
        nm.linker.register_position("TEST_CODE_000547", "航天发展");
        let first = nm.process_flash("航天发展中标大单", "金十", 4);
        let second = nm.process_flash("航天发展中标大单", "见闻", 3);
        assert!(first.is_some());
        assert!(second.is_none()); // 去重
    }

    #[test]
    fn test_active_search_not_counted() {
        let mut nm = NewsMonitor::new();
        nm.mark_active_search(5);
        assert_eq!(nm.active_count_today, 5);
        assert_eq!(nm.passive_count_today, 0);
    }

    #[test]
    fn test_parse_company_from_colon_title() {
        assert_eq!(
            parse_company_from_title("达实智能:关于控股股东及实际控制人股份解除质押的公告"),
            "达实智能"
        );
    }

    #[test]
    fn test_parse_company_from_guanyu_title() {
        assert_eq!(
            parse_company_from_title("航天发展关于收到中标通知书的公告"),
            "航天发展"
        );
    }

    #[test]
    fn test_parse_company_empty() {
        assert_eq!(parse_company_from_title("关于召开股东大会的通知"), "");
    }

    #[test]
    fn test_strip_company_colon_prefix() {
        assert_eq!(
            strip_company_prefix("达实智能:关于股东股份解除质押的公告", "达实智能"),
            "关于股东股份解除质押的公告"
        );
    }

    #[test]
    fn test_strip_company_guanyu_prefix() {
        assert_eq!(
            strip_company_prefix("航天发展关于收到中标通知书的公告", "航天发展"),
            "关于收到中标通知书的公告"
        );
    }

    #[test]
    fn test_strip_company_no_match() {
        assert_eq!(
            strip_company_prefix("关于召开股东大会的通知", "某公司"),
            "关于召开股东大会的通知"
        );
    }

    #[test]
    fn test_process_ann_with_empty_code_name_parses_title() {
        crate::database::DatabaseManager::init(None).expect("shared test database init");
        let mut nm = NewsMonitor::new();
        nm.linker.register_position("TEST_CODE_002421", "达实智能"); // L1过滤需要
                                                                     // 模拟API返回空code/name，但标题含公司名
        let ann = announcement::Announcement {
            code: String::new(),
            name: String::new(),
            title: "达实智能:关于股东股份解除质押的公告".into(),
            date: "2026-06-14".into(),
            summary: "编辑摘要内容".into(),
            content: String::new(), // 正文为空，回退到summary
            level: announcement::AnnLevel::Important,
            reason: "标题含'质押'".into(),
            external_id: None,
            url: None,
        };
        let events = nm.process_announcements(&[ann], &std::collections::HashMap::new());
        assert_eq!(events.len(), 1);
        let e = &events[0];
        // name从标题解析
        assert_eq!(e.name, "达实智能");
        // news_summary回退到API摘要
        assert!(e.detail.news_summary.as_ref().unwrap().contains("编辑摘要"));
    }

    #[test]
    fn test_unrelated_stock_filtered_out() {
        crate::database::DatabaseManager::init(None).expect("shared test database init");
        let mut nm = NewsMonitor::new();
        // 科森科技不在持仓/自选 → L1过滤
        let ann = announcement::Announcement {
            code: "TEST_CODE_603626".into(),
            name: "科森科技".into(),
            title: "科森科技:关于控股股东部分股份质押的公告".into(),
            date: "2026-06-15".into(),
            summary: String::new(),
            content: String::new(),
            level: announcement::AnnLevel::Important,
            reason: "标题含'质押'".into(),
            external_id: None,
            url: None,
        };
        let events = nm.process_announcements(&[ann], &std::collections::HashMap::new());
        assert!(events.is_empty()); // L1过滤器拦截
    }

    #[test]
    fn br138_local_only_announcement_never_becomes_news_monitor_event() {
        let mut nm = NewsMonitor::new();
        nm.linker
            .register_position("TEST_CODE_000001", "TEST_CODE_本地证据公司");
        let ann = announcement::Announcement {
            code: "TEST_CODE_000001".into(),
            name: "TEST_CODE_本地证据公司".into(),
            title: "关于注销部分回购股份并减少注册资本通知债权人的公告".into(),
            date: "2026-07-21".into(),
            summary: String::new(),
            content: String::new(),
            level: announcement::AnnLevel::Skip,
            reason: "BR-138 lifecycle-only local evidence".into(),
            external_id: Some("TEST_CODE_LOCAL_ONLY".into()),
            url: Some("https://example.invalid/TEST_CODE_LOCAL_ONLY".into()),
        };

        assert!(nm
            .process_announcements(&[ann], &std::collections::HashMap::new())
            .is_empty());
    }
}
