//! 票的生命周期 (2026-10-17): 把"一只票"变成系统的一等公民.
//!
//! 背景: 系统有 60+ 种 push_kind, 每种都是"某模块算完推一条"的孤立信号,
//! 没有"以票为主键"的聚合层. 于是"盘中跟踪 / 次日决策 / 盈亏复盘"三件事
//! 都无法回答同一个问题 —— 这只票的完整历史是什么.
//!
//! 本模块只做"数据层": 两张表 + 读写 API, **不改任何现有推送链路**.
//! 现有推送照常走 v14_adapter / durable_delivery; 本表只做旁路记录与聚合.
//!
//! 设计要点:
//! - `stage` 用 TEXT **不加 CHECK 约束** —— 枚举必然演进(尤其"加仓/减仓"是
//!   独立 stage 还是同一 stage 的两个事件), 硬约束会让每次调整都要迁移表.
//!   语义由 [`STAGES`] 常量 + 应用层校验保证, 表结构保持可演进.
//! - `ticket_event` 只存"指针 + 摘要", 不重复存 payload: 明细仍在
//!   `advice_outcome_tracking` / `delivery_decisions` 里, 这里只做聚合索引.
//! - 与 `candidate_panel` 的分工: 候选台 = **当日筛选结果**(每天重算);
//!   ticket = **被系统持续跟踪的票**(跨交易日, 有生命周期). 同一只票可以
//!   在 ticket 里待一周, 而候选台只认当天.

use diesel::prelude::*;
use diesel::sql_types::{BigInt, Nullable, Text};

/// 已知的 stage 取值（**文档性常量，不是表约束**）。
///
/// 新增取值时只需此处加一项，无需迁移表结构。
pub const STAGES: &[&str] = &[
    "observing",      // 在观察池里，尚未提出建仓
    "entry_proposed", // 已给出建仓建议（含价格），等待执行
    "holding",        // 已建仓/已持有
    "adding",         // 加仓进行中
    "reducing",       // 减仓进行中
    "exited",         // 已清仓
    "unknown",        // 状态不可判定（例如数据缺失），不得折叠成其它值
];

/// 建表 (幂等). 由 `init_with_scope` 调用.
pub fn create_schema(conn: &mut SqliteConnection) -> Result<(), diesel::result::Error> {
    diesel::sql_query(
        "CREATE TABLE IF NOT EXISTS ticket_lifecycle (\
         id INTEGER PRIMARY KEY AUTOINCREMENT,\
         code TEXT NOT NULL,\
         open_date DATE NOT NULL,\
         close_date DATE,\
         stage TEXT NOT NULL,\
         source TEXT NOT NULL,\
         note TEXT,\
         created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,\
         updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP)",
    )
    .execute(conn)?;
    // 同一只票同一天只开一条 ticket（重跑盘前任务时幂等）。
    diesel::sql_query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_ticket_lifecycle_code_open \
         ON ticket_lifecycle(code, open_date)",
    )
    .execute(conn)
    .ok();
    diesel::sql_query(
        "CREATE INDEX IF NOT EXISTS idx_ticket_lifecycle_code ON ticket_lifecycle(code)",
    )
    .execute(conn)
    .ok();
    // 查"当前活跃票"的主用索引。
    diesel::sql_query(
        "CREATE INDEX IF NOT EXISTS idx_ticket_lifecycle_active \
         ON ticket_lifecycle(stage, close_date)",
    )
    .execute(conn)
    .ok();

    diesel::sql_query(
        "CREATE TABLE IF NOT EXISTS ticket_event (\
         id INTEGER PRIMARY KEY AUTOINCREMENT,\
         ticket_id INTEGER NOT NULL,\
         event_at TIMESTAMP NOT NULL,\
         event_kind TEXT NOT NULL,\
         push_kind TEXT,\
         occurrence_identity TEXT,\
         summary TEXT,\
         created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP)",
    )
    .execute(conn)?;
    diesel::sql_query(
        "CREATE INDEX IF NOT EXISTS idx_ticket_event_ticket ON ticket_event(ticket_id, event_at)",
    )
    .execute(conn)
    .ok();
    // 事件 ↔ 推送记录的双向对位（advice_outcome_tracking 用同一列）。
    diesel::sql_query(
        "CREATE INDEX IF NOT EXISTS idx_ticket_event_occurrence \
         ON ticket_event(occurrence_identity)",
    )
    .execute(conn)
    .ok();
    // 2026-11-28 D10：同一 occurrence_identity 只允许一条事件。
    // 部分索引排除 NULL，保留没有 occurrence 的普通事件；写入侧用 INSERT OR IGNORE。
    // 旧库/旧备份恢复时先按 (ticket_id,event_kind,occurrence_identity) 去重（保留最新 id），
    // 再建索引；创建失败不再被 .ok() 吞掉，直接让启动 fail-closed。
    diesel::sql_query(
        "DELETE FROM ticket_event \
         WHERE occurrence_identity IS NOT NULL \
           AND id NOT IN ( \
               SELECT MAX(id) FROM ticket_event \
                WHERE occurrence_identity IS NOT NULL \
                GROUP BY ticket_id, event_kind, occurrence_identity \
           )",
    )
    .execute(conn)?;
    diesel::sql_query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_ticket_event_occurrence_unique \
         ON ticket_event(ticket_id, event_kind, occurrence_identity) \
         WHERE occurrence_identity IS NOT NULL",
    )
    .execute(conn)?;

    // 2026-10-27: 决策上下文与提案投影。只新增表，不改 ticket_lifecycle /
    // ticket_event 既有列；沿用 create_schema 的幂等建表，避免 schema 版本分叉。
    diesel::sql_query(
        "CREATE TABLE IF NOT EXISTS ticket_decision (\
         decision_id TEXT PRIMARY KEY,\
         ticket_id INTEGER NOT NULL,\
         code TEXT NOT NULL,\
         as_of DATE NOT NULL,\
         source TEXT NOT NULL,\
         regime TEXT NOT NULL,\
         entry_mode TEXT NOT NULL,\
         price_low REAL,\
         price_high REAL,\
         trigger_level REAL,\
         abandon REAL,\
         proposal_status TEXT NOT NULL,\
         valid_from TIMESTAMP,\
         valid_until TIMESTAMP,\
         source_health TEXT NOT NULL,\
         evidence_grade TEXT NOT NULL,\
         context_json TEXT NOT NULL,\
         rule_version TEXT NOT NULL,\
         supersedes TEXT,\
         target_price REAL,\
         trail_pct REAL,\
         exit_rule TEXT,\
         expected_r REAL,\
         qty INTEGER,\
         output_kind TEXT NOT NULL DEFAULT 'reference',\
         sizing_model_version TEXT,\
         context_schema_version INTEGER NOT NULL DEFAULT 1,\
         config_hash TEXT,\
         created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,\
         updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP)",
    )
    .execute(conn)?;
    // 旧库/旧备份恢复：CREATE TABLE IF NOT EXISTS 不会补列，必须显式 ALTER。
    #[derive(QueryableByName)]
    struct ColumnRow {
        #[diesel(sql_type = Text)]
        name: String,
    }
    let columns: Vec<ColumnRow> =
        diesel::sql_query("PRAGMA table_info(ticket_decision)").load(conn)?;
    for (name, ddl) in [
        (
            "target_price",
            "ALTER TABLE ticket_decision ADD COLUMN target_price REAL",
        ),
        (
            "trail_pct",
            "ALTER TABLE ticket_decision ADD COLUMN trail_pct REAL",
        ),
        (
            "exit_rule",
            "ALTER TABLE ticket_decision ADD COLUMN exit_rule TEXT",
        ),
        (
            "expected_r",
            "ALTER TABLE ticket_decision ADD COLUMN expected_r REAL",
        ),
        (
            "qty",
            "ALTER TABLE ticket_decision ADD COLUMN qty INTEGER",
        ),
        (
            "output_kind",
            "ALTER TABLE ticket_decision ADD COLUMN output_kind TEXT NOT NULL DEFAULT 'reference'",
        ),
        (
            "sizing_model_version",
            "ALTER TABLE ticket_decision ADD COLUMN sizing_model_version TEXT",
        ),
        (
            "context_schema_version",
            "ALTER TABLE ticket_decision ADD COLUMN context_schema_version INTEGER NOT NULL DEFAULT 1",
        ),
        (
            "config_hash",
            "ALTER TABLE ticket_decision ADD COLUMN config_hash TEXT",
        ),
    ] {
        if !columns.iter().any(|column| column.name == name) {
            diesel::sql_query(ddl).execute(conn)?;
        }
    }
    diesel::sql_query("CREATE TRIGGER IF NOT EXISTS decision_context_immutable
        BEFORE UPDATE OF context_json ON ticket_decision WHEN OLD.context_json IS NOT NEW.context_json
        BEGIN SELECT RAISE(ABORT,'context_json immutable'); END").execute(conn)?;
    diesel::sql_query(
        "CREATE INDEX IF NOT EXISTS idx_ticket_decision_ticket \
         ON ticket_decision(ticket_id, as_of)",
    )
    .execute(conn)
    .ok();
    diesel::sql_query(
        "CREATE INDEX IF NOT EXISTS idx_ticket_decision_status \
         ON ticket_decision(code, proposal_status)",
    )
    .execute(conn)
    .ok();

    // 2026-11-11：统一状态投影。ticket_event 是追加事实，ticket_decision 是
    // 单次决策上下文，ticket_lifecycle.stage 只是粗粒度展示。这里不新增列，
    // 用一个只读视图把三者对齐；消费者逐步改读视图，双读期只观察差异。
    diesel::sql_query(
        "CREATE VIEW IF NOT EXISTS ticket_state_v1 AS \
         SELECT base.*, \
                CASE WHEN base.proposal_status IS NOT NULL \
                          AND base.decision_status IS NOT NULL \
                          AND base.proposal_status <> base.decision_status \
                     THEN 1 ELSE 0 END AS status_conflict, \
                CAST(julianday('now') - julianday(COALESCE(base.latest_event_at, base.open_date)) AS INTEGER) AS stale_days \
         FROM ( \
             SELECT t.id AS ticket_id, t.code, t.open_date, t.close_date, t.stage, t.source, \
                    (SELECT e.event_kind FROM ticket_event e \
                     WHERE e.ticket_id = t.id \
                       AND e.event_kind IN ('entry_proposed','entry_triggered', \
                                           'entry_invalidated','entry_expired','entry_superseded') \
                     ORDER BY e.event_at DESC, e.id DESC LIMIT 1) AS latest_event_kind, \
                    (SELECT e.event_at FROM ticket_event e \
                     WHERE e.ticket_id = t.id \
                       AND e.event_kind IN ('entry_proposed','entry_triggered', \
                                           'entry_invalidated','entry_expired','entry_superseded') \
                     ORDER BY e.event_at DESC, e.id DESC LIMIT 1) AS latest_event_at, \
                    (SELECT CASE e.event_kind \
                                WHEN 'entry_proposed' THEN 'open' \
                                WHEN 'entry_triggered' THEN 'triggered' \
                                WHEN 'entry_invalidated' THEN 'invalidated' \
                                WHEN 'entry_expired' THEN 'expired' \
                                WHEN 'entry_superseded' THEN 'superseded' \
                            END \
                     FROM ticket_event e \
                     WHERE e.ticket_id = t.id \
                       AND e.event_kind IN ('entry_proposed','entry_triggered', \
                                           'entry_invalidated','entry_expired','entry_superseded') \
                     ORDER BY e.event_at DESC, e.id DESC LIMIT 1) AS proposal_status, \
                    (SELECT d.decision_id FROM ticket_decision d \
                     WHERE d.ticket_id = t.id \
                     ORDER BY d.as_of DESC, d.created_at DESC, d.decision_id DESC LIMIT 1) AS decision_id, \
                    (SELECT d.proposal_status FROM ticket_decision d \
                     WHERE d.ticket_id = t.id \
                     ORDER BY d.as_of DESC, d.created_at DESC, d.decision_id DESC LIMIT 1) AS decision_status, \
                    (SELECT d.as_of FROM ticket_decision d \
                     WHERE d.ticket_id = t.id \
                     ORDER BY d.as_of DESC, d.created_at DESC, d.decision_id DESC LIMIT 1) AS decision_as_of \
             FROM ticket_lifecycle t \
         ) AS base",
    )
    .execute(conn)
    .ok();
    Ok(())
}

/// 一条 ticket（一个生命周期）。
#[derive(Debug, Clone)]
pub struct Ticket {
    pub id: i64,
    pub code: String,
    pub open_date: String,
    pub close_date: Option<String>,
    pub stage: String,
    pub source: String,
    pub note: Option<String>,
}

/// 一条事件。
#[derive(Debug, Clone)]
pub struct TicketEvent {
    pub event_at: String,
    pub event_kind: String,
    pub push_kind: Option<String>,
    pub occurrence_identity: Option<String>,
    pub summary: Option<String>,
}

/// 开一条 ticket；已存在 (code, open_date) 时返回既有 id，不重复插入。
pub fn open_ticket(
    conn: &mut SqliteConnection,
    code: &str,
    open_date: &str,
    stage: &str,
    source: &str,
    note: Option<&str>,
) -> Result<i64, String> {
    if !STAGES.contains(&stage) || stage == "exited" {
        return Err(format!("invalid active ticket stage: {stage}"));
    }
    conn.transaction::<_, Box<dyn std::error::Error>, _>(|conn| {
        // 2026-10-22: 同 code 活跃票防护。
        //
        // 同一只票已有活跃 ticket（observing / entry_proposed / holding）时不再新开：
        // 跨日重复入选（如 P01 连推两日）会造出孤儿票——find_active_ticket 只取最新
        // 一张，淘汰扫描按 code 走也永远命中新票，旧的 entry_proposed 票逃逸 10 天 /
        // 15% 两条规则永远关不掉，明日计划还会同票列两行。
        if let Some(existing) = find_active_ticket(conn, code)? {
            // 记录一次「重复入选」事件，让选股信号在票的历史里可见（同日幂等）。
            let summary = format!("重复入选（已有 ticket#{}）", existing.id);
            let already =
                event_exists_same_day(conn, existing.id, "catalyst", open_date, &summary)?;
            if !already {
                append_event(
                    conn,
                    existing.id,
                    open_date,
                    "catalyst",
                    None,
                    None,
                    Some(&summary),
                )?;
            }
            return Ok(existing.id);
        }

        diesel::sql_query(
            "INSERT OR IGNORE INTO ticket_lifecycle (code, open_date, stage, source, note) \
         VALUES (?, ?, ?, ?, ?)",
        )
        .bind::<Text, _>(code)
        .bind::<Text, _>(open_date)
        .bind::<Text, _>(stage)
        .bind::<Text, _>(source)
        .bind::<Nullable<Text>, _>(note)
        .execute(conn)
        .map_err(|e| format!("ticket open failed ({code} {open_date}): {e}"))?;

        #[derive(QueryableByName)]
        struct Id {
            #[diesel(sql_type = BigInt)]
            id: i64,
        }
        let ticket_id = diesel::sql_query(
            "SELECT id FROM ticket_lifecycle WHERE code = ? AND open_date = ? LIMIT 1",
        )
        .bind::<Text, _>(code)
        .bind::<Text, _>(open_date)
        .get_result::<Id>(conn)
        .map(|row| row.id)
        .map_err(|e| format!("ticket id lookup failed ({code} {open_date}): {e}"))?;

        // 2.2（2026-10-24）：开票即把「为什么开这张票」写进事件流（kind='thesis'）。
        // note 里已经是板块/催化/来源的可读摘要；截断到 160 字符避免把整段 note 复制一遍。
        if let Some(text) = note.map(str::trim).filter(|text| !text.is_empty()) {
            let summary: String = text.chars().take(160).collect();
            let already = event_exists_same_day(conn, ticket_id, "thesis", open_date, &summary)?;
            if !already {
                append_event(
                    conn,
                    ticket_id,
                    open_date,
                    "thesis",
                    None,
                    None,
                    Some(&summary),
                )?;
            }
        }
        Ok(ticket_id)
    })
    .map_err(|e| e.to_string())
}

/// 0.17（2026-10-24）：逻辑档案最小版。
///
/// 只记三样：一句话逻辑 / 证伪条件 / 兑现节点。写 `kind='logic'` 事件，
/// 同日同摘要幂等。**不做强度打分**——没有同类事件的历史分布做校准，打出来的分只是自我说服。
pub fn record_logic(
    conn: &mut SqliteConnection,
    code: &str,
    as_of: &str,
    logic: &str,
    falsify: &str,
    due: Option<&str>,
) -> Result<i64, String> {
    let Some(ticket) = find_active_ticket(conn, code)? else {
        return Err(format!("{code} 没有活跃 ticket，先开票再记逻辑"));
    };
    let summary = match due.map(str::trim).filter(|value| !value.is_empty()) {
        Some(due) => format!(
            "逻辑：{}｜证伪：{}｜兑现：{}",
            logic.trim(),
            falsify.trim(),
            due
        ),
        None => format!("逻辑：{}｜证伪：{}", logic.trim(), falsify.trim()),
    };
    let summary: String = summary.chars().take(200).collect();
    if !event_exists_same_day(conn, ticket.id, "logic", as_of, &summary).unwrap_or(false) {
        append_event(conn, ticket.id, as_of, "logic", None, None, Some(&summary))?;
    }
    Ok(ticket.id)
}

/// 2.2（2026-10-24）：理由失效。
///
/// 只由明日计划的 C 规则触发（「所属板块全部退出当日 top10」），不新增第三条判据；
/// **只写事件、不改 stage** —— 出池仍归 `ticket_eviction`，避免两处同时改状态。
/// 同票同日的失效只记一次；返回 true 表示本次真的写入了。
pub fn mark_thesis_invalidated(
    conn: &mut SqliteConnection,
    code: &str,
    as_of: &str,
    boards: &[String],
) -> Result<bool, String> {
    let Some(ticket) = find_active_ticket(conn, code)? else {
        return Ok(false);
    };
    let names = boards.iter().take(3).cloned().collect::<Vec<_>>().join("/");
    let summary = format!("理由失效：所属板块 {names} 全部退出今日 top10（C 规则）");
    if event_exists_same_day(conn, ticket.id, "thesis_invalidated", as_of, &summary)
        .unwrap_or(false)
    {
        return Ok(false);
    }
    append_event(
        conn,
        ticket.id,
        as_of,
        "thesis_invalidated",
        None,
        None,
        Some(&summary),
    )?;
    Ok(true)
}

/// 更新 stage（只在 ticket 仍活跃时生效）。
pub fn set_stage(
    conn: &mut SqliteConnection,
    ticket_id: i64,
    stage: &str,
) -> Result<usize, String> {
    if !STAGES.contains(&stage) || stage == "exited" {
        return Err(format!("invalid active ticket stage: {stage}"));
    }
    // 比较与更新放在同一条 SQL，避免延迟的提案回收覆盖持仓同步。
    diesel::sql_query(
        "UPDATE ticket_lifecycle SET stage = ?1, updated_at = CURRENT_TIMESTAMP
         WHERE id = ?2 AND close_date IS NULL AND (
           stage = ?1 OR ?1 IN ('holding','unknown') OR
           (stage IN ('observing','entry_proposed') AND ?1 IN ('observing','entry_proposed')) OR
           (stage IN ('holding','adding','reducing') AND ?1 IN ('adding','reducing'))
         )",
    )
    .bind::<Text, _>(stage)
    .bind::<BigInt, _>(ticket_id)
    .execute(conn)
    .map_err(|e| format!("ticket stage update failed (id={ticket_id}): {e}"))
}

/// 关闭 ticket（写 close_date + 终态 stage）。
pub fn close_ticket(
    conn: &mut SqliteConnection,
    ticket_id: i64,
    close_date: &str,
    stage: &str,
) -> Result<usize, String> {
    if stage != "exited" {
        return Err(format!("invalid closed ticket stage: {stage}"));
    }
    diesel::sql_query(
        "UPDATE ticket_lifecycle SET stage = ?, close_date = ?, updated_at = CURRENT_TIMESTAMP \
         WHERE id = ? AND close_date IS NULL",
    )
    .bind::<Text, _>(stage)
    .bind::<Text, _>(close_date)
    .bind::<BigInt, _>(ticket_id)
    .execute(conn)
    .map_err(|e| format!("ticket close failed (id={ticket_id}): {e}"))
}

/// 只处理读取时的那张活跃票。并发推进后丢弃过期结果，事件失败则回滚状态。
pub(crate) fn transition_with_event(
    conn: &mut SqliteConnection,
    ticket: &Ticket,
    as_of: &str,
    next: &str,
    kind: &str,
    summary: &str,
) -> Result<bool, String> {
    conn.transaction::<_, Box<dyn std::error::Error>, _>(|conn| {
        let active = find_active_ticket(conn, &ticket.code)?;
        if !active.is_some_and(|t| t.id == ticket.id && t.stage == ticket.stage) {
            return Ok(false);
        }
        let changed = if next == "exited" {
            close_ticket(conn, ticket.id, as_of, next)?
        } else {
            set_stage(conn, ticket.id, next)?
        };
        if changed != 1 {
            return Ok(false);
        }
        append_event(conn, ticket.id, as_of, kind, None, None, Some(summary))?;
        Ok(true)
    })
    .map_err(|e| e.to_string())
}

/// 追一条事件。`summary` 是一句话摘要，**不要存推送全文**。
#[allow(clippy::too_many_arguments)]
pub fn append_event(
    conn: &mut SqliteConnection,
    ticket_id: i64,
    event_at: &str,
    event_kind: &str,
    push_kind: Option<&str>,
    occurrence_identity: Option<&str>,
    summary: Option<&str>,
) -> Result<(), String> {
    // occurrence_identity 非空时由部分唯一索引兜底；重复事件（重算/重试）幂等忽略，
    // 需要更新同一 occurrence 的内容走 replace_event_by_occurrence。
    diesel::sql_query(
        "INSERT OR IGNORE INTO ticket_event \
         (ticket_id, event_at, event_kind, push_kind, occurrence_identity, summary) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind::<BigInt, _>(ticket_id)
    .bind::<Text, _>(event_at)
    .bind::<Text, _>(event_kind)
    .bind::<Nullable<Text>, _>(push_kind)
    .bind::<Nullable<Text>, _>(occurrence_identity)
    .bind::<Nullable<Text>, _>(summary)
    .execute(conn)
    .map_err(|e| format!("ticket event insert failed (ticket={ticket_id}): {e}"))?;
    Ok(())
}

/// 按 occurrence_identity 替换事件（同一证据包被重算时更新，不追加重复行）。
pub fn replace_event_by_occurrence(
    conn: &mut SqliteConnection,
    ticket_id: i64,
    event_at: &str,
    event_kind: &str,
    occurrence_identity: &str,
    summary: Option<&str>,
) -> Result<(), String> {
    let updated = diesel::sql_query(
        "UPDATE ticket_event SET ticket_id = ?, event_at = ?, summary = ? \
         WHERE event_kind = ? AND occurrence_identity = ?",
    )
    .bind::<BigInt, _>(ticket_id)
    .bind::<Text, _>(event_at)
    .bind::<Nullable<Text>, _>(summary)
    .bind::<Text, _>(event_kind)
    .bind::<Text, _>(occurrence_identity)
    .execute(conn)
    .map_err(|e| format!("ticket event replace failed (ticket={ticket_id}): {e}"))?;
    if updated == 0 {
        append_event(
            conn,
            ticket_id,
            event_at,
            event_kind,
            None,
            Some(occurrence_identity),
            summary,
        )?;
    }
    Ok(())
}

/// 同日同票同摘要的事件是否已存在（幂等判重，2026-10-22）。
///
/// 用于持仓差量识别：同一份快照被重复比对时（重启补跑、多轮扫描），
/// 同一笔「新建仓 500 股」不会重复写多条事件。
pub fn event_exists_same_day(
    conn: &mut SqliteConnection,
    ticket_id: i64,
    event_kind: &str,
    event_at: &str,
    summary: &str,
) -> Result<bool, String> {
    #[derive(QueryableByName)]
    struct CountRow {
        #[diesel(sql_type = BigInt)]
        n: i64,
    }
    let row: CountRow = diesel::sql_query(
        "SELECT COUNT(*) AS n FROM ticket_event \
          WHERE ticket_id = ? AND event_kind = ? AND date(event_at) = date(?) AND summary = ?",
    )
    .bind::<BigInt, _>(ticket_id)
    .bind::<Text, _>(event_kind)
    .bind::<Text, _>(event_at)
    .bind::<Text, _>(summary)
    .get_result(conn)
    .map_err(|e| format!("ticket event dedup query failed (ticket={ticket_id}): {e}"))?;
    Ok(row.n > 0)
}

/// 取该票当前活跃的 ticket（close_date IS NULL）；没有则 None。
pub fn find_active_ticket(
    conn: &mut SqliteConnection,
    code: &str,
) -> Result<Option<Ticket>, String> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = BigInt)]
        id: i64,
        #[diesel(sql_type = Text)]
        code: String,
        #[diesel(sql_type = Text)]
        open_date: String,
        #[diesel(sql_type = Nullable<Text>)]
        close_date: Option<String>,
        #[diesel(sql_type = Text)]
        stage: String,
        #[diesel(sql_type = Text)]
        source: String,
        #[diesel(sql_type = Nullable<Text>)]
        note: Option<String>,
    }
    let row = diesel::sql_query(
        "SELECT id, code, open_date, close_date, stage, source, note \
         FROM ticket_lifecycle WHERE code = ? AND close_date IS NULL \
         ORDER BY open_date DESC, id DESC LIMIT 1",
    )
    .bind::<Text, _>(code)
    .get_result::<Row>(conn)
    .optional()
    .map_err(|e| format!("ticket lookup failed ({code}): {e}"))?;
    Ok(row.map(|r| Ticket {
        id: r.id,
        code: r.code,
        open_date: r.open_date,
        close_date: r.close_date,
        stage: r.stage,
        source: r.source,
        note: r.note,
    }))
}

/// 取该票的全部生命周期（含已关闭），按 open_date 升序。
pub fn load_tickets(conn: &mut SqliteConnection, code: &str) -> Result<Vec<Ticket>, String> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = BigInt)]
        id: i64,
        #[diesel(sql_type = Text)]
        code: String,
        #[diesel(sql_type = Text)]
        open_date: String,
        #[diesel(sql_type = Nullable<Text>)]
        close_date: Option<String>,
        #[diesel(sql_type = Text)]
        stage: String,
        #[diesel(sql_type = Text)]
        source: String,
        #[diesel(sql_type = Nullable<Text>)]
        note: Option<String>,
    }
    let rows: Vec<Row> = diesel::sql_query(
        "SELECT id, code, open_date, close_date, stage, source, note \
         FROM ticket_lifecycle WHERE code = ? ORDER BY open_date ASC, id ASC",
    )
    .bind::<Text, _>(code)
    .load(conn)
    .map_err(|e| format!("tickets load failed ({code}): {e}"))?;
    Ok(rows
        .into_iter()
        .map(|r| Ticket {
            id: r.id,
            code: r.code,
            open_date: r.open_date,
            close_date: r.close_date,
            stage: r.stage,
            source: r.source,
            note: r.note,
        })
        .collect())
}

/// 取某个 ticket 的事件时间轴。
pub fn load_events(
    conn: &mut SqliteConnection,
    ticket_id: i64,
) -> Result<Vec<TicketEvent>, String> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        event_at: String,
        #[diesel(sql_type = Text)]
        event_kind: String,
        #[diesel(sql_type = Nullable<Text>)]
        push_kind: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        occurrence_identity: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        summary: Option<String>,
    }
    let rows: Vec<Row> = diesel::sql_query(
        "SELECT event_at, event_kind, push_kind, occurrence_identity, summary \
         FROM ticket_event WHERE ticket_id = ? ORDER BY event_at ASC, id ASC",
    )
    .bind::<BigInt, _>(ticket_id)
    .load(conn)
    .map_err(|e| format!("ticket events load failed (ticket={ticket_id}): {e}"))?;
    Ok(rows
        .into_iter()
        .map(|r| TicketEvent {
            event_at: r.event_at,
            event_kind: r.event_kind,
            push_kind: r.push_kind,
            occurrence_identity: r.occurrence_identity,
            summary: r.summary,
        })
        .collect())
}

/// 当前活跃的票数（运维速查）。
pub fn count_active(conn: &mut SqliteConnection) -> Result<i64, String> {
    #[derive(QueryableByName)]
    struct Count {
        #[diesel(sql_type = BigInt)]
        n: i64,
    }
    diesel::sql_query("SELECT COUNT(*) AS n FROM ticket_lifecycle WHERE close_date IS NULL")
        .get_result::<Count>(conn)
        .map(|row| row.n)
        .map_err(|e| format!("ticket count failed: {e}"))
}

/// `ticket_state_v1` 的一行：事件事实、决策投影、粗粒度 stage 的同屏视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketState {
    pub ticket_id: i64,
    pub code: String,
    pub open_date: String,
    pub close_date: Option<String>,
    pub stage: String,
    pub source: String,
    pub latest_event_kind: Option<String>,
    pub latest_event_at: Option<String>,
    pub proposal_status: Option<String>,
    pub decision_id: Option<String>,
    pub decision_status: Option<String>,
    pub decision_as_of: Option<String>,
    pub status_conflict: bool,
    pub stale_days: Option<i64>,
}

#[derive(QueryableByName)]
struct TicketStateRow {
    #[diesel(sql_type = BigInt)]
    ticket_id: i64,
    #[diesel(sql_type = Text)]
    code: String,
    #[diesel(sql_type = Text)]
    open_date: String,
    #[diesel(sql_type = Nullable<Text>)]
    close_date: Option<String>,
    #[diesel(sql_type = Text)]
    stage: String,
    #[diesel(sql_type = Text)]
    source: String,
    #[diesel(sql_type = Nullable<Text>)]
    latest_event_kind: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    latest_event_at: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    proposal_status: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    decision_id: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    decision_status: Option<String>,
    #[diesel(sql_type = Nullable<Text>)]
    decision_as_of: Option<String>,
    #[diesel(sql_type = BigInt)]
    status_conflict: i64,
    #[diesel(sql_type = Nullable<BigInt>)]
    stale_days: Option<i64>,
}

impl From<TicketStateRow> for TicketState {
    fn from(row: TicketStateRow) -> Self {
        Self {
            ticket_id: row.ticket_id,
            code: row.code,
            open_date: row.open_date,
            close_date: row.close_date,
            stage: row.stage,
            source: row.source,
            latest_event_kind: row.latest_event_kind,
            latest_event_at: row.latest_event_at,
            proposal_status: row.proposal_status,
            decision_id: row.decision_id,
            decision_status: row.decision_status,
            decision_as_of: row.decision_as_of,
            status_conflict: row.status_conflict != 0,
            stale_days: row.stale_days,
        }
    }
}

/// 读一张票的统一状态投影；不存在返回 `None`。
pub fn ticket_state(
    conn: &mut SqliteConnection,
    ticket_id: i64,
) -> Result<Option<TicketState>, String> {
    let row: Option<TicketStateRow> = diesel::sql_query(
        "SELECT ticket_id, code, open_date, close_date, stage, source, \
                latest_event_kind, latest_event_at, proposal_status, \
                decision_id, decision_status, decision_as_of, \
                status_conflict, stale_days \
         FROM ticket_state_v1 WHERE ticket_id = ?1",
    )
    .bind::<BigInt, _>(ticket_id)
    .get_result(conn)
    .optional()
    .map_err(|error| format!("ticket_state_v1 查询失败: {error}"))?;
    Ok(row.map(Into::into))
}

/// 所有未关闭票的统一投影，按 stale_days 倒序；供对账与巡检使用。
pub fn active_ticket_states(conn: &mut SqliteConnection) -> Result<Vec<TicketState>, String> {
    diesel::sql_query(
        "SELECT ticket_id, code, open_date, close_date, stage, source, \
                latest_event_kind, latest_event_at, proposal_status, \
                decision_id, decision_status, decision_as_of, \
                status_conflict, stale_days \
         FROM ticket_state_v1 WHERE close_date IS NULL \
         ORDER BY stale_days DESC, ticket_id ASC",
    )
    .load::<TicketStateRow>(conn)
    .map(|rows| rows.into_iter().map(Into::into).collect())
    .map_err(|error| format!("ticket_state_v1 活跃票查询失败: {error}"))
}

/// 双读期一个消费者的投影摘要：按 `proposal_status` 分母，不改调用方行为。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ConsumerStateSummary {
    pub rows: usize,
    pub open: usize,
    pub terminal: usize,
    pub none: usize,
    pub stale5: usize,
    /// `proposal_status='open'` 的代码样本（最多 8 个），供日志对位。
    pub open_codes: Vec<String>,
}

impl ConsumerStateSummary {
    pub fn sample_open(&self) -> String {
        self.open_codes.join(",")
    }
}

/// 双读：把一个消费者当前仍按 `stage` 取的行，投影到 `ticket_state_v1` 上计数。
///
/// 只读、不改变任何调用方的候选集合；视图缺失时返回 Err，由调用方降级为告警。
/// `stages` 来自各消费者自己的常量谓词，不含外部输入。
pub fn consumer_state_dual_read(
    conn: &mut SqliteConnection,
    stages: &[&str],
) -> Result<ConsumerStateSummary, String> {
    let states = active_ticket_states(conn)?;
    let mut summary = ConsumerStateSummary::default();
    for state in states
        .iter()
        .filter(|state| stages.contains(&state.stage.as_str()))
    {
        summary.rows += 1;
        match state.proposal_status.as_deref() {
            Some("open") => {
                summary.open += 1;
                if summary.open_codes.len() < 8 {
                    summary.open_codes.push(state.code.clone());
                }
            }
            Some(_) => summary.terminal += 1,
            None => summary.none += 1,
        }
        if state.stale_days.unwrap_or(0) >= 5 {
            summary.stale5 += 1;
        }
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use diesel::connection::SimpleConnection;

    fn connection() -> SqliteConnection {
        let mut conn = SqliteConnection::establish(":memory:").expect("in-memory sqlite");
        conn.batch_execute(
            "CREATE TABLE ticket_lifecycle (\
               id INTEGER PRIMARY KEY AUTOINCREMENT, code TEXT NOT NULL, open_date DATE NOT NULL, \
               close_date DATE, stage TEXT NOT NULL, source TEXT NOT NULL, note TEXT, \
               created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP, \
               updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP);\
             CREATE UNIQUE INDEX idx_ticket_lifecycle_code_open ON ticket_lifecycle(code, open_date);\
             CREATE TABLE ticket_event (\
               id INTEGER PRIMARY KEY AUTOINCREMENT, ticket_id INTEGER NOT NULL, \
               event_at TIMESTAMP NOT NULL, event_kind TEXT NOT NULL, push_kind TEXT, \
               occurrence_identity TEXT, summary TEXT, \
               created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP);",
        )
        .expect("ticket schema");
        conn
    }

    fn scalar(conn: &mut SqliteConnection, sql: &str) -> i64 {
        #[derive(QueryableByName)]
        struct N {
            #[diesel(sql_type = BigInt)]
            n: i64,
        }
        diesel::sql_query(sql)
            .get_result::<N>(conn)
            .expect("count query")
            .n
    }

    /// B.1 回归（2026-10-22）：跨日重复入选不再产生第二张活跃票，
    /// 重复信号本身记入事件流（同日幂等），票关闭后才允许开新票。
    #[test]
    fn open_ticket_reuses_active_ticket_and_records_repeat_selection() {
        let mut conn = connection();
        let first = open_ticket(
            &mut conn,
            "603278",
            "2026-10-19",
            "observing",
            "board_rotation",
            None,
        )
        .expect("first open");
        let repeated = open_ticket(
            &mut conn,
            "603278",
            "2026-10-22",
            "observing",
            "board_rotation",
            None,
        )
        .expect("repeat open");
        assert_eq!(repeated, first, "同 code 应复用既有活跃票");
        assert_eq!(
            scalar(&mut conn, "SELECT COUNT(*) AS n FROM ticket_lifecycle"),
            1
        );
        assert_eq!(
            scalar(
                &mut conn,
                "SELECT COUNT(*) AS n FROM ticket_event WHERE event_kind = 'catalyst'"
            ),
            1,
            "重复入选应记一条 catalyst 事件"
        );

        let same_day = open_ticket(
            &mut conn,
            "603278",
            "2026-10-22",
            "observing",
            "board_rotation",
            None,
        )
        .expect("same day open");
        assert_eq!(same_day, first);
        assert_eq!(
            scalar(
                &mut conn,
                "SELECT COUNT(*) AS n FROM ticket_event WHERE event_kind = 'catalyst'"
            ),
            1,
            "同日重复入选不重复写事件"
        );

        close_ticket(&mut conn, first, "2026-10-23", "exited").expect("close");
        let reopened = open_ticket(
            &mut conn,
            "603278",
            "2026-10-26",
            "observing",
            "board_rotation",
            None,
        )
        .expect("reopen");
        assert_ne!(reopened, first, "关闭后应开新票");
        assert_eq!(
            scalar(&mut conn, "SELECT COUNT(*) AS n FROM ticket_lifecycle"),
            2
        );
    }

    #[test]
    fn ticket_state_view_exposes_event_decision_conflict() {
        let mut conn = SqliteConnection::establish(":memory:").expect("in-memory sqlite");
        create_schema(&mut conn).expect("schema");
        let ticket_id = open_ticket(
            &mut conn,
            "601188",
            "2026-11-10",
            "entry_proposed",
            "p01_preopen",
            None,
        )
        .expect("open");
        append_event(
            &mut conn,
            ticket_id,
            "2026-11-10T09:25:00+08:00",
            "entry_proposed",
            Some("AuctionPrice"),
            None,
            Some("提案"),
        )
        .expect("proposal event");
        append_event(
            &mut conn,
            ticket_id,
            "2026-11-10T15:00:00+08:00",
            "entry_invalidated",
            None,
            None,
            Some("未成交"),
        )
        .expect("invalidate event");
        diesel::sql_query(
            "INSERT INTO ticket_decision \
             (decision_id, ticket_id, code, as_of, source, regime, entry_mode, \
              proposal_status, source_health, evidence_grade, context_json, rule_version) \
             VALUES ('d1', ?, '601188', '2026-11-10', 'p01_preopen', 'Emotion', \
                     'AuctionReference', 'open', 'Available', 'L1', '{}', 'v1')",
        )
        .bind::<BigInt, _>(ticket_id)
        .execute(&mut conn)
        .expect("decision");

        let state = ticket_state(&mut conn, ticket_id)
            .expect("state query")
            .expect("state row");
        assert_eq!(state.stage, "entry_proposed");
        assert_eq!(state.proposal_status.as_deref(), Some("invalidated"));
        assert_eq!(state.decision_status.as_deref(), Some("open"));
        assert!(state.status_conflict, "事件与 decision 状态应暴露冲突");
        assert_eq!(
            state.latest_event_kind.as_deref(),
            Some("entry_invalidated")
        );
        assert_eq!(active_ticket_states(&mut conn).expect("active").len(), 1);
    }

    #[test]
    fn append_event_is_idempotent_per_occurrence_identity() {
        let mut conn = SqliteConnection::establish(":memory:").expect("in-memory sqlite");
        create_schema(&mut conn).expect("schema");
        let ticket_id = open_ticket(
            &mut conn,
            "600703",
            "2026-11-17",
            "entry_proposed",
            "p01_preopen",
            None,
        )
        .expect("open");

        append_event(
            &mut conn,
            ticket_id,
            "2026-11-17T14:12:43+08:00",
            "evidence_bundle",
            None,
            Some("evidence:2026-11-17:600703:19"),
            Some("v1"),
        )
        .expect("first evidence");
        append_event(
            &mut conn,
            ticket_id,
            "2026-11-17T14:45:45+08:00",
            "evidence_bundle",
            None,
            Some("evidence:2026-11-17:600703:19"),
            Some("v2"),
        )
        .expect("duplicate evidence");
        assert_eq!(
            scalar(
                &mut conn,
                "SELECT COUNT(*) AS n FROM ticket_event WHERE event_kind = 'evidence_bundle'"
            ),
            1,
            "同一 occurrence_identity 只能有一条事件"
        );

        append_event(
            &mut conn,
            ticket_id,
            "2026-11-17T09:30:00+08:00",
            "push_delivered",
            None,
            None,
            Some("a"),
        )
        .expect("first null occurrence");
        append_event(
            &mut conn,
            ticket_id,
            "2026-11-17T09:31:00+08:00",
            "push_delivered",
            None,
            None,
            Some("b"),
        )
        .expect("second null occurrence");
        assert_eq!(
            scalar(
                &mut conn,
                "SELECT COUNT(*) AS n FROM ticket_event WHERE event_kind = 'push_delivered'"
            ),
            2,
            "NULL occurrence_identity 不受部分唯一索引限制"
        );
    }

    #[test]
    fn create_schema_backfills_old_ticket_decision_and_dedupes_events() {
        let mut conn = SqliteConnection::establish(":memory:").expect("in-memory sqlite");
        // 模拟迁移前旧库：无四列、无 occurrence 唯一索引、已有重复事件。
        diesel::sql_query(
            "CREATE TABLE ticket_decision (\
             decision_id TEXT PRIMARY KEY, ticket_id INTEGER NOT NULL, code TEXT NOT NULL, \
             as_of DATE NOT NULL, source TEXT NOT NULL, regime TEXT NOT NULL, \
             entry_mode TEXT NOT NULL, price_low REAL, price_high REAL, trigger_level REAL, \
             abandon REAL, proposal_status TEXT NOT NULL, valid_from TIMESTAMP, \
             valid_until TIMESTAMP, source_health TEXT NOT NULL, evidence_grade TEXT NOT NULL, \
             context_json TEXT NOT NULL, rule_version TEXT NOT NULL, supersedes TEXT, \
             created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP, \
             updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP)",
        )
        .execute(&mut conn)
        .expect("old decision table");
        diesel::sql_query(
            "CREATE TABLE ticket_event (\
             id INTEGER PRIMARY KEY AUTOINCREMENT, ticket_id INTEGER NOT NULL, \
             event_at TIMESTAMP NOT NULL, event_kind TEXT NOT NULL, push_kind TEXT, \
             occurrence_identity TEXT, summary TEXT, \
             created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP)",
        )
        .execute(&mut conn)
        .expect("old event table");
        for summary in ["v1", "v2"] {
            diesel::sql_query(
                "INSERT INTO ticket_event \
                 (ticket_id, event_at, event_kind, occurrence_identity, summary) \
                 VALUES (1, '2026-11-28T10:00:00+08:00', 'evidence_bundle', 'evidence:x', ?1)",
            )
            .bind::<Text, _>(summary)
            .execute(&mut conn)
            .expect("duplicate event");
        }

        create_schema(&mut conn).expect("upgrade schema");

        assert_eq!(
            scalar(
                &mut conn,
                "SELECT COUNT(*) AS n FROM pragma_table_info('ticket_decision') \
                 WHERE name IN ('target_price','trail_pct','exit_rule','expected_r')"
            ),
            4,
            "旧表必须补齐四列"
        );
        assert_eq!(
            scalar(
                &mut conn,
                "SELECT COUNT(*) AS n FROM ticket_event WHERE occurrence_identity='evidence:x'"
            ),
            1,
            "升级时必须保留最新一条 occurrence 事件"
        );
        assert_eq!(
            scalar(
                &mut conn,
                "SELECT COUNT(*) AS n FROM sqlite_master \
                 WHERE type='index' AND name='idx_ticket_event_occurrence_unique'"
            ),
            1,
            "升级后唯一索引必须存在"
        );
    }

    #[test]
    fn stale_eviction_and_failed_events_cannot_close_holdings() {
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        create_schema(&mut conn).unwrap();
        let id = open_ticket(&mut conn, "A", "2026-12-10", "observing", "test", None).unwrap();
        let old = find_active_ticket(&mut conn, "A").unwrap().unwrap();
        set_stage(&mut conn, id, "holding").unwrap();
        assert!(!transition_with_event(
            &mut conn,
            &old,
            "2026-12-11",
            "exited",
            "evicted",
            "stale"
        )
        .unwrap());
        let current = find_active_ticket(&mut conn, "A").unwrap().unwrap();
        diesel::sql_query("CREATE TRIGGER fail_event BEFORE INSERT ON ticket_event BEGIN SELECT RAISE(ABORT,'fail'); END").execute(&mut conn).unwrap();
        assert!(transition_with_event(
            &mut conn,
            &current,
            "2026-12-11",
            "exited",
            "exited",
            "test"
        )
        .is_err());
        assert_eq!(
            find_active_ticket(&mut conn, "A").unwrap().unwrap().stage,
            "holding"
        );
    }

    #[test]
    fn stale_proposal_cannot_reopen_a_holding_or_closed_ticket() {
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        create_schema(&mut conn).unwrap();
        let id = open_ticket(&mut conn, "000005", "2026-11-13", "observing", "test", None).unwrap();
        assert_eq!(set_stage(&mut conn, id, "holding").unwrap(), 1);
        assert_eq!(set_stage(&mut conn, id, "observing").unwrap(), 0);
        assert_eq!(set_stage(&mut conn, id, "entry_proposed").unwrap(), 0);
        assert!(set_stage(&mut conn, id, "exited").is_err());
        assert!(close_ticket(&mut conn, id, "2026-11-14", "holding").is_err());
        assert_eq!(
            close_ticket(&mut conn, id, "2026-11-14", "exited").unwrap(),
            1
        );
        assert_eq!(set_stage(&mut conn, id, "holding").unwrap(), 0);
        assert!(open_ticket(&mut conn, "000005", "2026-11-15", "bogus", "test", None).is_err());
    }

    #[test]
    fn consumer_state_dual_read_counts_proposal_states() {
        let mut conn = SqliteConnection::establish(":memory:").expect("in-memory sqlite");
        create_schema(&mut conn).expect("schema");
        #[derive(QueryableByName)]
        struct Today {
            #[diesel(sql_type=Text)]
            day: String,
        }
        let day = diesel::sql_query("SELECT date('now') AS day")
            .get_result::<Today>(&mut conn)
            .unwrap()
            .day;
        let open = open_ticket(&mut conn, "000001", &day, "entry_proposed", "test", None)
            .expect("open ticket");
        append_event(
            &mut conn,
            open,
            &format!("{day}T09:25:00+08:00"),
            "entry_proposed",
            None,
            None,
            None,
        )
        .expect("proposal event");
        let triggered = open_ticket(&mut conn, "000002", &day, "entry_proposed", "test", None)
            .expect("triggered ticket");
        append_event(
            &mut conn,
            triggered,
            &format!("{day}T10:00:00+08:00"),
            "entry_triggered",
            None,
            None,
            None,
        )
        .expect("trigger event");
        // observing 且没有提案事件：计入 none，样本不混进 open。
        open_ticket(&mut conn, "000003", &day, "observing", "test", None)
            .expect("observing ticket");
        // 已关闭的票不是活跃票，任何分母都不应包含它。
        let closed = open_ticket(&mut conn, "000004", &day, "entry_proposed", "test", None)
            .expect("closed ticket");
        close_ticket(&mut conn, closed, &day, "exited").expect("close ticket");

        let summary = consumer_state_dual_read(&mut conn, &["entry_proposed", "observing"])
            .expect("dual read");
        assert_eq!(summary.rows, 3);
        assert_eq!(summary.open, 1);
        assert_eq!(summary.terminal, 1);
        assert_eq!(summary.none, 1);
        assert_eq!(summary.open_codes, vec!["000001".to_string()]);
        assert_eq!(summary.stale5, 0);
        diesel::sql_query(
            "UPDATE ticket_lifecycle SET open_date=date('now','-6 days') WHERE code='000003'",
        )
        .execute(&mut conn)
        .unwrap();
        assert_eq!(
            consumer_state_dual_read(&mut conn, &["observing"])
                .unwrap()
                .stale5,
            1
        );
    }
}
