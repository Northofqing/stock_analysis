//! v16.3 Commit 3 — 盘中监控 + 盘后整盘扫描 (R4 + R5 业务核心).
//! Registered business rules: BR-098, BR-126, BR-134.
//!
//! 业务流:
//!   1. intraday_monitor.tick() 每 30s 跑一次
//!      - 扫 pushed_stocks (consumed_at IS NULL, push_time < now, 1h 内)
//!      - 4 步过滤: (a) metric_json 早盘量能 (b) 时间窗 (c) VirtualReason 命中 (d) 综合分 ≥ 6.0
//!      - 命中 → PaperLedger 锁内风控/成交 → 标记 consumed
//!   2. evening_review() 15:30 跑一次 (R5)
//!      - 整盘扫全天未消费推送 + Momentum 整合
//!      - 命中 → 同一 PaperLedger owner → 标记 consumed (outcome = "Momentum")
//!
//! 8 Source trait 推迟到 v16.4; Commit 3 直接用 v16.2 现有函数调
//! (按 plan review 修复: signal_sources 改 None, 4 步过滤用 v16.2 6 函数直接调)

use crate::database::DatabaseManager;
use crate::monitor::{buy_zone, position_sizing, weekly_budget};
use crate::strategy::v16_4::{
    AuctionAnomalyStrategy, BreakoutStrategy, LLMSelectStrategy, MainNetInflowStrategy,
    MomentumStrategy, NewsCatalystStrategy, SectorLeaderStrategy, Strategy, StrategyInput,
    StrategyOutput, VolumeSurgeStrategy,
};
use crate::trading::paper_ledger::AccountBinding;
use crate::trading::paper_ledger_runtime;
use crate::trading::paper_trade::{self, Direction, PaperRiskContext, PaperSignal};
use chrono::{DateTime, Duration, Local, NaiveDate};
use diesel::prelude::*;

/// 4 步过滤阈值常量
const PUSH_AGE_MAX_HOURS: i64 = 1;
const DECISION_SCORE_THRESHOLD: f64 = 6.0;
const VOLUME_SURGE_THRESHOLD: f64 = 5.0;
const MAX_CANDIDATES: i64 = 50;
/// 盘后整盘扫候选上限 (review fix: 消除魔数, 与 MAX_CANDIDATES 区分)
const MAX_EVENING_CANDIDATES: i64 = 100;
const PUSHED_STOCK_BUY_PLAN_PREFIX: &str = "pushed-stock-buy-v1:";

/// 综合分评分
#[derive(Debug, Clone, PartialEq)]
pub struct Signal {
    pub source: &'static str,
    pub code: String,
    pub score: f64,
}

#[derive(diesel::QueryableByName, Debug, Clone)]
struct Candidate {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    id: i32,
    #[diesel(sql_type = diesel::sql_types::Text)]
    push_time: String,
    #[diesel(sql_type = diesel::sql_types::Text)]
    push_kind: String,
    #[diesel(sql_type = diesel::sql_types::Text)]
    code: String,
    #[diesel(sql_type = diesel::sql_types::Text)]
    name: String,
    #[diesel(sql_type = diesel::sql_types::Double)]
    push_price: f64,
    #[diesel(sql_type = diesel::sql_types::Text)]
    metric_json: String,
}

impl Candidate {
    fn buy_plan_id(&self) -> String {
        // The row ID survives a process restart and is shared by intraday and evening scans.
        format!("{PUSHED_STOCK_BUY_PLAN_PREFIX}{}", self.id)
    }

    fn push_time_parsed(&self) -> Result<DateTime<Local>, String> {
        // 字符串无时区, 用 NaiveDateTime 解析 + assume_local (避免 UTC→+08:00 偏移 8h)
        chrono::NaiveDateTime::parse_from_str(&self.push_time, "%Y-%m-%d %H:%M:%S%.3f")
            .or_else(|_| {
                chrono::NaiveDateTime::parse_from_str(&self.push_time, "%Y-%m-%d %H:%M:%S")
            })
            .map_err(|error| format!("{} push_time 解析失败: {error}", self.code))?
            .and_local_timezone(Local)
            .single()
            .ok_or_else(|| format!("{} push_time 本地时区不唯一: {}", self.code, self.push_time))
    }

    fn push_kind_label(&self) -> &'static str {
        match self.push_kind.as_str() {
            "D-01" => "NewsCatalyst",
            "盘后资金" => "MainNetInflow",
            "I-01" => "SectorLeader",
            "I-03" => "Breakout",
            "P-02" => "VolumeSurge",
            "AuctionAnomaly" => "AuctionAnomaly",
            "LLMSelect" => "LLMSelect",
            "Momentum" => "Momentum",
            _ => "Unknown",
        }
    }
}

/// intraday_monitor 主入口
pub struct IntradayMonitor;

/// 2026-11-19 operator 决策「逐个提醒」：虚拟买入成交后写入本进程队列，
/// 由 monitor 主循环取走做 counted 推送（本模块保持同步，不直接 await）。
#[derive(Clone, Debug, PartialEq)]
pub struct PaperBuyNotice {
    pub name: String,
    pub code: String,
    pub quantity: i64,
    pub price: f64,
    pub reason: String,
}

static PAPER_BUY_NOTICES: std::sync::Mutex<Vec<PaperBuyNotice>> = std::sync::Mutex::new(Vec::new());

// inserted 也可能表示新写入的未成交、失效记录。重复执行仍消费候选，但不得重发成交。
fn new_fill_price(outcome: &paper_trade::PaperOutcome) -> Option<f64> {
    if !outcome.inserted || outcome.result.status != paper_trade::PaperTradeStatus::Filled {
        return None;
    }
    let price = outcome
        .result
        .fill_price
        .filter(|p| p.is_finite() && *p > 0.0);
    if price.is_none() {
        log::error!("[paper] 已成交回执缺少有效成交价，暂停该条提醒");
    }
    price
}

fn report_new_fill(signal: &PaperSignal, outcome: &paper_trade::PaperOutcome) -> bool {
    let Some(price) = new_fill_price(outcome) else {
        log::info!(
            "[paper] 无新增买入成交 code={} status={:?} inserted={}",
            signal.code,
            outcome.result.status,
            outcome.inserted
        );
        return false;
    };
    record_buy_notice(PaperBuyNotice {
        name: signal.name.clone(),
        code: signal.code.clone(),
        quantity: i64::from(signal.quantity),
        price,
        reason: signal.virtual_reason.clone(),
    });
    true
}

fn record_buy_notice(notice: PaperBuyNotice) {
    PAPER_BUY_NOTICES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(notice);
}

pub fn drain_buy_notices() -> Vec<PaperBuyNotice> {
    std::mem::take(
        &mut *PAPER_BUY_NOTICES
            .lock()
            .unwrap_or_else(|error| error.into_inner()),
    )
}

/// 旧推送独立计算仓位。有效期内已触发的可执行决策归 Ticket，拒单后也不绕路重买。
pub fn ticket_owns_buy(
    conn: &mut diesel::SqliteConnection,
    code: &str,
    date: &str,
) -> Result<bool, String> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type=diesel::sql_types::BigInt)]
        owned: i64,
    }
    diesel::sql_query(
        "SELECT EXISTS(
        SELECT 1 FROM ticket_decision WHERE code=?1 AND proposal_status='triggered'
        AND output_kind='executable' AND as_of<=?2 AND valid_until>=?2
        UNION ALL
        SELECT 1 FROM ticket_paper_intent WHERE code=?1 AND
          (status='submitted' OR (status='pending' AND (valid_until IS NULL OR valid_until>=?2)))
    ) AS owned",
    )
    .bind::<diesel::sql_types::Text, _>(code)
    .bind::<diesel::sql_types::Text, _>(date)
    .get_result::<Row>(conn)
    .map(|r| r.owned != 0)
    .map_err(|e| e.to_string())
}

fn paper_quantity_for_decision(
    conn: &mut diesel::SqliteConnection,
    code: &str,
    business_date: &str,
    quote_price: f64,
) -> Result<u32, String> {
    if ticket_owns_buy(conn, code, business_date)? {
        return Err(format!("{code} 已由 ticket 决策接管"));
    }
    let zone = buy_zone::compute(conn, code, business_date)?
        .ok_or_else(|| format!("{code} 缺少日线买点，无法按风险预算计算 qty"))?;
    let advice = position_sizing::advise(code, &zone);
    if advice.suggested_pct <= 0.0 {
        return Err(format!("{code} 仓位建议为 0: {}", advice.basis));
    }
    let total_assets = weekly_budget::total_assets(conn, business_date)?
        .ok_or_else(|| format!("{code} 缺少账户总资产，无法按风险预算计算 qty"))?;
    // 票级建议上限与 paper 账户单票硬线取小；再留 5% 仓位余量，避免报价/费用
    // 让实际成交刚好越过 10% 硬线。只做一次统一 sizing。
    let cap_pct = advice
        .max_pct
        .min(*crate::trading::risk_adapter::MAX_POSITION_PCT / 100.0)
        * 0.95;
    let plan =
        position_sizing::plan_shares(total_assets, quote_price, advice.suggested_pct, cap_pct);
    if plan.shares == 0 {
        return Err(format!(
            "{code} 预算 {:.2} 元不足一手（price={:.3}, cap={:.0}%）",
            plan.budget,
            quote_price,
            cap_pct * 100.0
        ));
    }
    Ok(plan.shares)
}

/// BR-134: the execution quote is the single source for paper limit flags.
/// Callers must not clear these flags after obtaining a complete quote.
fn paper_limit_flags(quote: &crate::broker::ExecutionQuote) -> (bool, bool) {
    (
        quote.price >= quote.limit_up_price,
        quote.price <= quote.limit_down_price,
    )
}

/// A previous scan may have committed paper_trades and crashed before consuming
/// the source push. Reconcile from that durable fact even after the one-hour
/// decision window expires; no quote or account snapshot is needed to do so.
fn reconcile_persisted_candidate_buys(
    conn: &mut diesel::sqlite::SqliteConnection,
    now: &DateTime<Local>,
    binding: &AccountBinding,
) -> Result<usize, String> {
    let prefix = format!("paper:{}:{PUSHED_STOCK_BUY_PLAN_PREFIX}", binding.epoch_id);
    // 从账户终态事件按主键回查，不再为每条历史推送做两次关联查询。
    // CAST 只用于定位，必须逐字核对 plan_id，排除前导零、尾缀或其他 epoch。
    let recovered = diesel::sql_query(
        "UPDATE pushed_stocks AS p
         SET consumed_at = ?1, consumed_by = 'paper_trade_recovery',
             outcome = t.virtual_reason
         FROM paper_ledger_event AS e
         JOIN paper_trades AS t ON t.id = e.paper_trade_id
         WHERE e.account_id = ?3 AND e.is_terminal = 1 AND t.direction = 'buy'
           AND p.id = CAST(substr(t.plan_id, length(?2) + 1) AS INTEGER)
           AND t.plan_id = ?2 || p.id AND t.code = p.code
           AND p.consumed_at IS NULL",
    )
    .bind::<diesel::sql_types::Text, _>(now.format("%Y-%m-%d %H:%M:%S%.3f").to_string())
    .bind::<diesel::sql_types::Text, _>(&prefix)
    .bind::<diesel::sql_types::Text, _>(&binding.account_id)
    .execute(conn)
    .map_err(|error| format!("reconcile persisted candidate buys: {error}"))?;
    if recovered > 0 {
        log::warn!(
            "[intraday_monitor] 从已落库模拟买入恢复 {} 条未消费候选",
            recovered
        );
    }
    Ok(recovered)
}

/// Reconcile a committed terminal with its source row without acquiring new
/// quotes or authorizing execution. Recovery remains available outside trading
/// sessions and while live account/data risk facts are incomplete.
pub fn recover_saved_candidate_buys() -> Result<usize, String> {
    if std::env::var_os(paper_ledger_runtime::BINDING_ENV).is_none() {
        return Ok(0);
    }
    let binding = paper_ledger_runtime::active_binding()?;
    let db = DatabaseManager::try_get().ok_or("DB not initialized")?;
    let mut conn = db.get_conn().map_err(|error| error.to_string())?;
    // A missing risk snapshot must not extend an intent past lunch or close.
    match super::ticket_paper_execution::expire_elapsed(&mut conn, chrono::Utc::now()) {
        Ok(n) if n > 0 => log::info!("[ticket-paper] expired pending={n}"),
        Ok(_) => {}
        Err(error) => log::warn!("[ticket-paper] pending expiry failed: {error}"),
    }
    reconcile_persisted_candidate_buys(&mut conn, &Local::now(), &binding)
}

impl IntradayMonitor {
    /// 每 30s 跑一次 (从 main_loop 调, 推送消费核心)
    ///
    /// 独立模拟账户：只接受已显式 seed/cutover 的 epoch，不刷新用户账户快照。
    pub fn tick(&self, risk_context: PaperRiskContext) -> Result<usize, String> {
        self.tick_at(risk_context, chrono::Utc::now())
    }

    fn tick_at(
        &self,
        risk_context: PaperRiskContext,
        now: DateTime<chrono::Utc>,
    ) -> Result<usize, String> {
        if !crate::trading::paper_sell::intraday_session_open_at(now) {
            return Ok(0);
        }
        let binding = paper_ledger_runtime::active_binding()?;
        let report = crate::decision::ticket_paper_execution::execute_pending_ticket_intents(
            &binding,
            risk_context,
            Local::now(),
        )?;
        if report.seen > 0 || report.expired > 0 || report.errors > 0 {
            log::info!(
                "[ticket-paper] seen={} filled={} not_filled={} rejected={} expired={} errors={}",
                report.seen,
                report.filled,
                report.not_filled,
                report.rejected,
                report.expired,
                report.errors
            );
        }
        let emitted = self.tick_with_executor(risk_context, &binding, |signal, quote| {
            paper_ledger_runtime::execute(
                &binding,
                signal,
                quote,
                &std::sync::atomic::AtomicBool::new(false),
            )
        })?;
        Ok(emitted + report.filled)
    }

    /// The seam replaces execution I/O, not the ledger's financial authority.
    fn tick_with_executor<F>(
        &self,
        risk_context: PaperRiskContext,
        binding: &AccountBinding,
        mut execute: F,
    ) -> Result<usize, String>
    where
        F: FnMut(
            &PaperSignal,
            &crate::broker::ExecutionQuote,
        ) -> Result<paper_trade::PaperOutcome, String>,
    {
        let now = Local::now();
        let cutoff = now - Duration::hours(PUSH_AGE_MAX_HOURS);
        let mut conn = DatabaseManager::get()
            .get_conn()
            .map_err(|e| format!("DB 连接失败: {}", e))?;
        reconcile_persisted_candidate_buys(&mut conn, &now, binding)?;

        // 1. 扫推送票池 (review fix Issue #4: 参数化绑定替代 format! 拼接)
        let candidates: Vec<Candidate> = diesel::sql_query(
            "SELECT id, push_time, push_kind, code, name, push_price, metric_json \
             FROM pushed_stocks \
             WHERE consumed_at IS NULL AND push_time < ? \
             AND push_time > ? \
             ORDER BY push_time DESC LIMIT ?",
        )
        .bind::<diesel::sql_types::Text, _>(now.format("%Y-%m-%d %H:%M:%S%.3f").to_string())
        .bind::<diesel::sql_types::Text, _>(cutoff.format("%Y-%m-%d %H:%M:%S%.3f").to_string())
        .bind::<diesel::sql_types::BigInt, _>(MAX_CANDIDATES)
        .load::<Candidate>(&mut conn)
        .map_err(|e| format!("query pushed_stocks: {}", e))?;

        let mut emitted = 0;
        let candidate_count = candidates.len();

        // 2. 4 步过滤
        for cand in candidates {
            let signal = match self.evaluate_candidate(&cand, now) {
                Ok(signal) => signal,
                Err(error) => {
                    log::error!(
                        "[intraday_monitor][BR-098] 拒绝坏候选 {}({}): {}",
                        cand.name,
                        cand.code,
                        error
                    );
                    continue;
                }
            };
            if let Some(signal) = signal {
                if signal.score < DECISION_SCORE_THRESHOLD {
                    log::debug!(
                        "[intraday_monitor] 跳过 {}({}): 综合分 {:.1} < 阈值 {:.1}",
                        cand.name,
                        cand.code,
                        signal.score,
                        DECISION_SCORE_THRESHOLD
                    );
                    continue;
                }

                // 3. risk_adapter 4 项检查 (复用 Commit 1)
                let execution_quote = match crate::broker::execution_quote(&cand.code) {
                    Ok(quote) => quote,
                    Err(error) => {
                        log::warn!(
                            "[intraday_monitor] 跳过 {}({}): 实时报价不可用: {}",
                            cand.name,
                            cand.code,
                            error
                        );
                        continue;
                    }
                };
                let (is_limit_up, is_limit_down) = paper_limit_flags(&execution_quote);
                let quantity = match paper_quantity_for_decision(
                    &mut conn,
                    &cand.code,
                    &now.format("%Y-%m-%d").to_string(),
                    execution_quote.price,
                ) {
                    Ok(quantity) => quantity,
                    Err(error) => {
                        log::warn!(
                            "[intraday_monitor] 跳过 {}({}): 仓位计算失败: {}",
                            cand.name,
                            cand.code,
                            error
                        );
                        continue;
                    }
                };
                let paper_signal = PaperSignal {
                    plan_id: cand.buy_plan_id(),
                    code: cand.code.clone(),
                    name: cand.name.clone(),
                    direction: Direction::Buy,
                    price: execution_quote.price,
                    quantity,
                    virtual_reason: signal.source.to_string(),
                    is_limit_up,
                    is_limit_down,
                    is_suspended: false,
                    limit_up_price: Some(execution_quote.limit_up_price),
                    limit_down_price: Some(execution_quote.limit_down_price),
                    secondary_confirmed: false,
                    quote_observed_at: execution_quote.observed_at,
                    risk_context,
                };
                match execute(&paper_signal, &execution_quote) {
                    Ok(outcome) => {
                        // 4. 标记 consumed (review fix Issue #4: 参数化绑定)
                        let strategy_outcome = signal.source;
                        diesel::sql_query(
                            "UPDATE pushed_stocks SET consumed_at = ?, consumed_by = 'intraday_monitor', outcome = ? \
                             WHERE id = ?",
                        )
                        .bind::<diesel::sql_types::Text, _>(now.format("%Y-%m-%d %H:%M:%S%.3f").to_string())
                        .bind::<diesel::sql_types::Text, _>(strategy_outcome)
                        .bind::<diesel::sql_types::Integer, _>(cand.id)
                        .execute(&mut conn)
                        .map_err(|e| format!("update consumed_at: {}", e))?;
                        if report_new_fill(&paper_signal, &outcome) {
                            emitted += 1;
                            log::info!(
                                "[intraday_monitor] 入候选 {}({}) source={} score={:.1} → 推 paper_trade",
                                cand.name, cand.code, signal.source, signal.score
                            );
                        }
                    }
                    Err(e) => {
                        log::warn!(
                            "[intraday_monitor] risk_adapter 拒 {}({}): {}",
                            cand.name,
                            cand.code,
                            e
                        );
                    }
                }
            }
        }

        if emitted > 0 {
            log::info!("[intraday_monitor] tick 完成: 消费 {} 条推送", emitted);
        } else {
            log::info!(
                "[intraday_monitor] tick: 扫到 {} 候选 (now={}, cutoff={})",
                candidate_count,
                now.format("%H:%M:%S"),
                cutoff.format("%H:%M:%S")
            );
        }
        Ok(emitted)
    }

    /// 4 步过滤: (a) metric_json (b) 时间窗 (c) VirtualReason 命中 (d) 计算综合分
    fn evaluate_candidate(
        &self,
        cand: &Candidate,
        now: DateTime<Local>,
    ) -> Result<Option<Signal>, String> {
        let push_time = cand.push_time_parsed()?;
        if now < push_time {
            return Err(format!(
                "push_time 位于未来: push_time={push_time} now={now}"
            ));
        }
        let push_age = now - push_time;
        if push_age > Duration::hours(PUSH_AGE_MAX_HOURS) {
            return Ok(None);
        }

        let label = cand.push_kind_label();
        let Some(output) = Self::score_candidate(cand)? else {
            return Ok(None);
        };

        Ok(Some(Signal {
            source: label,
            code: cand.code.clone(),
            score: output.score,
        }))
    }

    fn score_candidate(cand: &Candidate) -> Result<Option<StrategyOutput>, String> {
        let label = cand.push_kind_label();
        if label == "Unknown" {
            return Ok(None);
        }

        let metrics = crate::strategy::v16_4::_helpers::parse(
            &cand.metric_json,
            &cand.code,
            cand.push_price,
        )?;
        if (label == "VolumeSurge" || metrics.push_subkind.as_deref() == Some("AuctionVolume"))
            && metrics
                .vol_ratio
                .is_some_and(|value| value < VOLUME_SURGE_THRESHOLD)
        {
            return Ok(None);
        }
        let require_number = |value: Option<f64>, field: &str| {
            value.ok_or_else(|| format!("{} 缺少必需指标 {field}", cand.code))
        };
        match label {
            "VolumeSurge" | "AuctionAnomaly" => {
                require_number(metrics.vol_ratio, "vol_ratio")?;
            }
            "Breakout" | "Momentum" => {
                require_number(metrics.vol_ratio, "vol_ratio")?;
                require_number(metrics.price_chg_pct, "price_chg_pct")?;
            }
            "MainNetInflow" => {
                require_number(metrics.main_net_yi, "main_net_yi")?;
                require_number(metrics.price_chg_pct, "price_chg_pct")?;
            }
            "SectorLeader" => {
                require_number(metrics.price_chg_pct, "price_chg_pct")?;
                if metrics.sector.is_none() {
                    return Err(format!("{} 缺少必需指标 sector", cand.code));
                }
            }
            "LLMSelect" => {
                let value: serde_json::Value = serde_json::from_str(&cand.metric_json)
                    .map_err(|error| format!("{} metric_json 解析失败: {error}", cand.code))?;
                let confidence = value
                    .get("llm_confidence")
                    .and_then(serde_json::Value::as_f64)
                    .filter(|number| number.is_finite())
                    .ok_or_else(|| format!("{} 缺少有效 llm_confidence", cand.code))?;
                if !(0.0..=1.0).contains(&confidence) {
                    return Err(format!("{} llm_confidence 越界: {confidence}", cand.code));
                }
                value
                    .get("llm_verdict")
                    .and_then(serde_json::Value::as_str)
                    .filter(|text| !text.trim().is_empty())
                    .ok_or_else(|| format!("{} 缺少有效 llm_verdict", cand.code))?;
            }
            "NewsCatalyst" => {}
            _ => return Ok(None),
        }

        let input = StrategyInput {
            code: cand.code.clone(),
            push_price: cand.push_price,
            metric_json: cand.metric_json.clone(),
            push_kind: cand.push_kind.clone(),
            now: Local::now(),
        };
        let output = match label {
            "SectorLeader" => SectorLeaderStrategy.score(&input),
            "Breakout" => BreakoutStrategy.score(&input),
            "VolumeSurge" => VolumeSurgeStrategy.score(&input),
            "AuctionAnomaly" => AuctionAnomalyStrategy.score(&input),
            "MainNetInflow" => MainNetInflowStrategy.score(&input),
            "NewsCatalyst" => NewsCatalystStrategy.score(&input),
            "LLMSelect" => LLMSelectStrategy.score(&input),
            "Momentum" => MomentumStrategy.score(&input),
            _ => None,
        };
        Ok(output)
    }
}

/// review fix Issue #7: evening_review 当日防重入 (30s tick 在 15:30 分钟内会触发 2 次)
/// Fix review (MEDIUM): 失败路径 5 分钟 debounce, 避免 DB 锁时 30s tick × N 次失败
static EVENING_LAST_RUN: std::sync::Mutex<Option<NaiveDate>> = std::sync::Mutex::new(None);
static EVENING_LAST_FAIL: std::sync::Mutex<Option<chrono::DateTime<chrono::Utc>>> =
    std::sync::Mutex::new(None);

/// 盘后 15:30 整盘扫 (R5) — 复用 evaluate_candidate 评分, 跑 Momentum 整合
/// 与 tick 共用独立 paper epoch 和持久候选身份。
pub fn evening_review(today: NaiveDate, risk_context: PaperRiskContext) -> Result<usize, String> {
    let binding = paper_ledger_runtime::active_binding()?;
    evening_review_with_executor(today, risk_context, &binding, |signal, quote| {
        paper_ledger_runtime::execute(
            &binding,
            signal,
            quote,
            &std::sync::atomic::AtomicBool::new(false),
        )
    })
}

fn evening_review_with_executor<F>(
    today: NaiveDate,
    risk_context: PaperRiskContext,
    binding: &AccountBinding,
    mut execute: F,
) -> Result<usize, String>
where
    F: FnMut(
        &PaperSignal,
        &crate::broker::ExecutionQuote,
    ) -> Result<paper_trade::PaperOutcome, String>,
{
    {
        let last = EVENING_LAST_RUN.lock().unwrap_or_else(|e| e.into_inner());
        if *last == Some(today) {
            log::info!("[evening_review] {} 已跑过, 跳过 (当日防重入)", today);
            return Ok(0);
        }
    }
    {
        // Fix MEDIUM: 失败 5 分钟内不重试 (DB 锁时 30s tick 反复失败)
        let now = chrono::Utc::now();
        let last_fail = EVENING_LAST_FAIL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = *last_fail {
            if now - t < chrono::Duration::minutes(5) {
                log::warn!("[evening_review] 上次失败 5 分钟内, 跳过 (防重试风暴)");
                return Err("evening_review 失败 5 分钟 debounce 中".to_string());
            }
        }
    }
    let now = Local::now();
    let cutoff = today
        .and_hms_opt(15, 30, 0)
        .unwrap()
        .and_local_timezone(Local)
        .unwrap();
    let mut conn = DatabaseManager::get()
        .get_conn()
        .map_err(|e| format!("DB 连接失败: {}", e))?;
    reconcile_persisted_candidate_buys(&mut conn, &now, binding)?;

    // review fix Issue #4: 参数化绑定
    let candidates: Vec<Candidate> = diesel::sql_query(
        "SELECT id, push_time, push_kind, code, name, push_price, metric_json \
         FROM pushed_stocks \
         WHERE consumed_at IS NULL AND push_time <= ? \
         AND date(push_time) = ? \
         ORDER BY push_time DESC LIMIT ?",
    )
    .bind::<diesel::sql_types::Text, _>(cutoff.format("%Y-%m-%d %H:%M:%S").to_string())
    .bind::<diesel::sql_types::Text, _>(today.to_string())
    .bind::<diesel::sql_types::BigInt, _>(MAX_EVENING_CANDIDATES)
    .load::<Candidate>(&mut conn)
    .map_err(|e| format!("evening query: {}", e))?;

    let mut emitted = 0;

    for cand in candidates {
        // Fix 5: R5 收紧: 仅 Momentum + score ≥ 8, 不限 1h 时间窗 (全天整盘扫)
        if cand.push_kind != "Momentum" {
            continue;
        }
        let scored = match IntradayMonitor::score_candidate(&cand) {
            Ok(Some(scored)) => scored,
            Ok(None) => continue,
            Err(error) => {
                log::error!(
                    "[evening_review][BR-098] 拒绝坏候选 {}({}): {}",
                    cand.name,
                    cand.code,
                    error
                );
                continue;
            }
        };
        if scored.score < 8.0 {
            continue;
        }

        let execution_quote = match crate::broker::execution_quote(&cand.code) {
            Ok(quote) => quote,
            Err(error) => {
                log::warn!(
                    "[evening_review] 跳过 {}({}): 实时报价不可用: {}",
                    cand.name,
                    cand.code,
                    error
                );
                continue;
            }
        };
        let (is_limit_up, is_limit_down) = paper_limit_flags(&execution_quote);
        let quantity = match paper_quantity_for_decision(
            &mut conn,
            &cand.code,
            &today.to_string(),
            execution_quote.price,
        ) {
            Ok(quantity) => quantity,
            Err(error) => {
                log::warn!(
                    "[evening_review] 跳过 {}({}): 仓位计算失败: {}",
                    cand.name,
                    cand.code,
                    error
                );
                continue;
            }
        };
        let paper_signal = PaperSignal {
            plan_id: cand.buy_plan_id(),
            code: cand.code.clone(),
            name: cand.name.clone(),
            direction: Direction::Buy,
            price: execution_quote.price,
            quantity,
            virtual_reason: "Momentum".to_string(),
            is_limit_up,
            is_limit_down,
            is_suspended: false,
            limit_up_price: Some(execution_quote.limit_up_price),
            limit_down_price: Some(execution_quote.limit_down_price),
            secondary_confirmed: false,
            quote_observed_at: execution_quote.observed_at,
            risk_context,
        };
        match execute(&paper_signal, &execution_quote) {
            Ok(outcome) => {
                // review fix Issue #4: 参数化绑定
                diesel::sql_query(
                    "UPDATE pushed_stocks SET consumed_at = ?, consumed_by = 'evening_review', outcome = 'Momentum' \
                     WHERE id = ?",
                )
                .bind::<diesel::sql_types::Text, _>(now.format("%Y-%m-%d %H:%M:%S%.3f").to_string())
                .bind::<diesel::sql_types::Integer, _>(cand.id)
                .execute(&mut conn)
                .map_err(|e| format!("evening update: {}", e))?;
                if report_new_fill(&paper_signal, &outcome) {
                    emitted += 1;
                    log::info!(
                        "[evening_review] Momentum 命中 {}({}) → 推 paper_trade",
                        cand.name,
                        cand.code
                    );
                }
            }
            Err(e) => {
                log::warn!("[evening_review] 拒 {}({}): {}", cand.name, cand.code, e);
            }
        }
    }

    log::info!(
        "[evening_review] {} 盘后整盘: 消费 {} 条 Momentum 推送",
        today,
        emitted
    );
    // 成功跑完才记 date (失败可重试)
    *EVENING_LAST_RUN.lock().unwrap_or_else(|e| e.into_inner()) = Some(today);
    Ok(emitted)
}

// ============ Unit tests (≥ 5) ============

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paper_buy_notices_drain_once_per_notice() {
        drain_buy_notices();
        record_buy_notice(PaperBuyNotice {
            name: "TEST_CODE 测试股".into(),
            code: "TEST_CODE_600001".into(),
            quantity: 100,
            price: 10.5,
            reason: "VolumeSurge".into(),
        });
        let drained = drain_buy_notices();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].code, "TEST_CODE_600001");
        assert!(drain_buy_notices().is_empty(), "drain 必须是取走而不是复制");
    }

    #[test]
    fn paper_intraday_tick_skips_closed_sessions_before_ledger_activation() {
        for timestamp in [
            "2026-10-02T10:00:00+08:00",
            "2026-09-30T00:30:00+08:00",
            "2026-09-30T12:00:00+08:00",
            "2026-09-30T15:00:00+08:00",
        ] {
            let instant = DateTime::parse_from_rfc3339(timestamp)
                .unwrap()
                .with_timezone(&chrono::Utc);
            assert_eq!(IntradayMonitor.tick_at(test_risk_context(), instant), Ok(0));
        }
    }

    #[test]
    fn br134_paper_limit_flags_preserve_real_quote_boundaries() {
        let observed_at = chrono::Utc::now();
        let quote = |price| crate::broker::ExecutionQuote {
            price,
            limit_down_price: 9.0,
            limit_up_price: 11.0,
            observed_at,
        };
        assert_eq!(paper_limit_flags(&quote(10.0)), (false, false));
        assert_eq!(paper_limit_flags(&quote(11.0)), (true, false));
        assert_eq!(paper_limit_flags(&quote(9.0)), (false, true));
    }

    fn test_risk_context() -> PaperRiskContext {
        risk_context(
            crate::risk::action_gate::AccountMode::Normal,
            crate::monitor::data_mode::DataMode::Full,
        )
    }

    fn risk_context(
        account_mode: crate::risk::action_gate::AccountMode,
        data_mode: crate::monitor::data_mode::DataMode,
    ) -> PaperRiskContext {
        PaperRiskContext::new(account_mode, data_mode)
    }

    fn unique_code(label: &str) -> String {
        format!(
            "TEST_CODE_{label}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time")
                .as_nanos()
        )
    }

    struct IntradayDbGuard {
        push_ids: Vec<i64>,
        codes: Vec<String>,
        ledger_date: String,
    }

    impl Drop for IntradayDbGuard {
        fn drop(&mut self) {
            if let Ok(mut conn) = DatabaseManager::get().get_conn() {
                for id in &self.push_ids {
                    let _ = diesel::sql_query("DELETE FROM pushed_stocks WHERE id = ?")
                        .bind::<diesel::sql_types::BigInt, _>(*id)
                        .execute(&mut conn);
                }
                for code in &self.codes {
                    let _ = diesel::sql_query("DELETE FROM paper_trades WHERE code = ?")
                        .bind::<diesel::sql_types::Text, _>(code)
                        .execute(&mut conn);
                    let _ = diesel::sql_query("DELETE FROM stock_daily WHERE code = ?")
                        .bind::<diesel::sql_types::Text, _>(code)
                        .execute(&mut conn);
                }
                let _ = diesel::sql_query("DELETE FROM ledger WHERE date = ?")
                    .bind::<diesel::sql_types::Text, _>(&self.ledger_date)
                    .execute(&mut conn);
            }
        }
    }

    fn prepare_execution_account() -> IntradayDbGuard {
        DatabaseManager::init(None).expect("test database init");
        crate::broker::ensure_test_quote_provider();
        let ledger_date = Local::now().date_naive().to_string();
        let mut conn = DatabaseManager::get()
            .get_conn()
            .expect("test database connection");
        diesel::sql_query(
            "INSERT INTO ledger (date, total_value, cash, market_value, daily_pnl, created_at)
             VALUES (?, 100000.0, 100000.0, 0.0, 0.0, CURRENT_TIMESTAMP)
             ON CONFLICT(date) DO UPDATE SET
                 total_value = excluded.total_value,
                 cash = excluded.cash,
                 market_value = excluded.market_value,
                 daily_pnl = excluded.daily_pnl,
                 created_at = CURRENT_TIMESTAMP",
        )
        .bind::<diesel::sql_types::Text, _>(&ledger_date)
        .execute(&mut conn)
        .expect("prepare same-day test ledger");

        // Keep old real-account fixtures present to prove that the paper owner
        // does not use them as financial authority or reset its running cash.
        diesel::sql_query(
            "INSERT INTO user_account_summary \
                (effective_at, total_assets, securities_market_value, available_cash, \
                 position_ratio_pct, daily_pnl, source) \
             VALUES (?, 100000.0, 0.0, 100000.0, 0.0, 0.0, 'test-fixture') \
             ON CONFLICT DO NOTHING",
        )
        .bind::<diesel::sql_types::Text, _>(&format!(
            "{}T15:46:00+08:00",
            chrono::Local::now().date_naive()
        ))
        .execute(&mut conn)
        .expect("prepare test account summary");
        use crate::portfolio::user_position_snapshot::{
            UserPositionItemInput, UserPositionSnapshotInput,
        };
        let effective = chrono::Local::now();
        let input = UserPositionSnapshotInput {
            snapshot_id: unique_code("SNAPSHOT"),
            effective_at: effective
                .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap()),
            confirmed_at: effective
                .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap()),
            source: "test-fixture".to_string(),
            confirm_empty: false,
            evidence_sha256: "TEST_CODE_EVIDENCE".to_string(),
            items: vec![UserPositionItemInput {
                code: unique_code("HOLD"),
                name: "测试持仓".to_string(),
                quantity: 100,
                cost_price: 10.0,
            }],
        };
        crate::database::user_position_snapshot::save_user_position_snapshot(&input)
            .expect("prepare confirmed position snapshot");

        IntradayDbGuard {
            push_ids: Vec::new(),
            codes: Vec::new(),
            ledger_date,
        }
    }

    /// 给 paper sizing 的 `buy_zone::compute` 准备 25 根确定性日线；测试代码没有
    /// 生产日线时，新的风险预算路径会按 fail-closed 拒绝买入。
    fn seed_sizing_history(code: &str, as_of: &str, price: f64) {
        let date = NaiveDate::parse_from_str(as_of, "%Y-%m-%d").expect("valid sizing date");
        let mut conn = DatabaseManager::get()
            .get_conn()
            .expect("test database connection");
        // The global unit-test schema intentionally omits the optional fact
        // snapshot; buy_zone still requires the relation to exist.
        diesel::sql_query(
            "CREATE TABLE IF NOT EXISTS trading_fact_snapshot \
             (code TEXT NOT NULL, trade_date TEXT NOT NULL, limit_up REAL, limit_down REAL, \
              PRIMARY KEY (code, trade_date))",
        )
        .execute(&mut conn)
        .expect("create sizing fact snapshot");
        for offset in (0..25).rev() {
            let day = (date - Duration::days(offset)).to_string();
            diesel::sql_query(
                "INSERT OR REPLACE INTO stock_daily \
                    (code, date, open, high, low, close, volume, amount, pct_chg, \
                     ma5, ma10, ma20, volume_ratio, data_source) \
                 VALUES (?, ?, ?, ?, ?, ?, 100000, 1000000, 0, ?, ?, ?, 1.0, 'test_fixture')",
            )
            .bind::<diesel::sql_types::Text, _>(code)
            .bind::<diesel::sql_types::Text, _>(day)
            .bind::<diesel::sql_types::Double, _>(price)
            .bind::<diesel::sql_types::Double, _>(price * 1.02)
            .bind::<diesel::sql_types::Double, _>(price * 0.98)
            .bind::<diesel::sql_types::Double, _>(price)
            .bind::<diesel::sql_types::Double, _>(price * 1.02)
            .bind::<diesel::sql_types::Double, _>(price)
            .bind::<diesel::sql_types::Double, _>(price * 0.98)
            .execute(&mut conn)
            .expect("seed sizing daily history");
        }
    }

    #[test]
    fn recovery_requires_an_exact_terminal_buy_and_is_idempotent() {
        use diesel::connection::SimpleConnection;
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        conn.batch_execute(
            "CREATE TABLE pushed_stocks(id INTEGER PRIMARY KEY, code TEXT, consumed_at, consumed_by, outcome);
             CREATE TABLE paper_trades(id INTEGER PRIMARY KEY, plan_id TEXT UNIQUE, code TEXT, direction, virtual_reason);
             CREATE TABLE paper_ledger_event(account_id, paper_trade_id INTEGER UNIQUE, is_terminal);
             WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<9)
             INSERT INTO pushed_stocks(id,code) SELECT i,'ABC' FROM ids;
             UPDATE pushed_stocks SET consumed_at='prior', outcome='keep' WHERE id=9;
             INSERT INTO paper_trades SELECT id,
                 'paper:' || CASE id WHEN 2 THEN 'old' ELSE 'epoch' END || ':pushed-stock-buy-v1:' ||
                 CASE id WHEN 3 THEN '03' WHEN 4 THEN '4extra' ELSE id END,
                 CASE id WHEN 5 THEN 'XYZ' ELSE code END,
                 CASE id WHEN 6 THEN 'sell' ELSE 'buy' END, 'reason-' || id
                 FROM pushed_stocks;
             INSERT INTO paper_ledger_event SELECT CASE id WHEN 7 THEN 'other' ELSE 'acct' END,
                 id, id<>8 FROM paper_trades;",
        ).unwrap();
        let binding = AccountBinding {
            account_id: "acct".into(),
            epoch_id: "epoch".into(),
            manifest_hash: "test".into(),
        };
        let now = Local::now();
        assert_eq!(
            reconcile_persisted_candidate_buys(&mut conn, &now, &binding).unwrap(),
            1
        );
        assert_eq!(
            reconcile_persisted_candidate_buys(&mut conn, &now, &binding).unwrap(),
            0
        );
        let rows: Vec<ConsumptionRow> = diesel::sql_query(
            "SELECT consumed_at, consumed_by, outcome FROM pushed_stocks
             WHERE consumed_at IS NOT NULL ORDER BY id",
        )
        .load(&mut conn)
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].consumed_by.as_deref(), Some("paper_trade_recovery"));
        assert_eq!(rows[0].outcome.as_deref(), Some("reason-1"));
        assert_eq!(rows[1].consumed_at.as_deref(), Some("prior"));
        assert_eq!(rows[1].outcome.as_deref(), Some("keep"));
    }
    #[test]
    fn ticket_lane_keeps_reference_independent_and_blocks_unresolved_orders() {
        use diesel::connection::SimpleConnection;
        let mut conn = diesel::SqliteConnection::establish(":memory:").unwrap();
        conn.batch_execute("CREATE TABLE ticket_decision(code,proposal_status,output_kind,as_of,valid_until);
            INSERT INTO ticket_decision VALUES ('A','triggered','reference','2026-12-01','2026-12-11'),
            ('B','triggered','executable','2026-12-01','2026-12-11');").unwrap();
        crate::database::ticket_paper_intent::create_schema(&mut conn).unwrap();
        assert!(!ticket_owns_buy(&mut conn, "A", "2026-12-11").unwrap());
        assert!(ticket_owns_buy(&mut conn, "B", "2026-12-11").unwrap());
        assert!(!ticket_owns_buy(&mut conn, "B", "2026-12-12").unwrap());
        conn.batch_execute("INSERT INTO ticket_paper_intent(decision_id,ticket_id,code,name,side,qty,limit_price,status)
            VALUES ('td-1',1,'B','test','buy',100,10,'submitted')").unwrap();
        assert!(ticket_owns_buy(&mut conn, "B", "2026-12-12").unwrap());
    }

    #[test]
    #[serial_test::serial]
    fn paper_sizing_uses_risk_budget_not_one_lot() {
        let mut guard = prepare_execution_account();
        let code = unique_code("SIZING_RULE");
        guard.codes.push(code.clone());
        let date = Local::now().date_naive().to_string();
        seed_sizing_history(&code, &date, 10.0);
        let mut conn = DatabaseManager::get()
            .get_conn()
            .expect("test database connection");
        let quantity = paper_quantity_for_decision(&mut conn, &code, &date, 10.0)
            .expect("seeded buy zone must yield a risk-budget quantity");
        // 10 万总资产、10% 单票硬线、留 5% 余量、10 元价格 → 900 股，而不是固定 100 股。
        assert_eq!(quantity, 900);
    }

    fn test_binding() -> AccountBinding {
        use crate::trading::paper_ledger::*;
        let cutover = chrono::DateTime::parse_from_rfc3339("2026-09-14T02:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let seed = SeedManifest {
            account_id: "TEST_CODE_INTRADAY_ACCOUNT".into(),
            epoch_id: "TEST_CODE_INTRADAY_EPOCH".into(),
            command_id: "seed".into(),
            cutover_at: cutover,
            account_effective_at: cutover,
            positions_effective_at: cutover,
            source_reference: "TEST_CODE_explicit_seed".into(),
            source_hash: "b".repeat(64),
            approved_by: "TEST_CODE_operator".into(),
            cash: Money::from_cny(100_000.0).unwrap(),
            original_total: Money::from_cny(100_000.0).unwrap(),
            excluded_residual: None,
            lots: vec![],
            marks: vec![],
            policy: RiskPolicyV1::default(),
        };
        let binding = seed.binding().unwrap();
        PaperLedger::open(DatabaseManager::get(), &chrono::Utc::now)
            .apply(PaperCommand::Seed(seed))
            .unwrap();
        binding
    }

    fn admitted_test_executor(
        signal: &PaperSignal,
        quote: &crate::broker::ExecutionQuote,
    ) -> Result<paper_trade::PaperOutcome, String> {
        assert!(signal.code.starts_with("TEST_CODE_"));
        paper_ledger_runtime::execute_on(
            DatabaseManager::get(),
            &test_binding(),
            signal,
            quote,
            &chrono::Utc::now,
            &|code| {
                assert!(code.starts_with("TEST_CODE_"));
                Ok(crate::broker::ExecutionQuote {
                    observed_at: chrono::Utc::now(),
                    ..quote.clone()
                })
            },
            &std::sync::atomic::AtomicBool::new(false),
        )
    }

    #[derive(QueryableByName)]
    struct ConsumptionRow {
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
        consumed_at: Option<String>,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
        consumed_by: Option<String>,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
        outcome: Option<String>,
    }

    fn consumption(id: i64) -> ConsumptionRow {
        let mut conn = DatabaseManager::get()
            .get_conn()
            .expect("test database connection");
        diesel::sql_query(
            "SELECT consumed_at, consumed_by, outcome FROM pushed_stocks WHERE id = ?",
        )
        .bind::<diesel::sql_types::BigInt, _>(id)
        .get_result::<ConsumptionRow>(&mut conn)
        .expect("push consumption audit")
    }

    fn candidate(kind: &str, subkind: &str, vol_ratio: f64) -> Candidate {
        let json = serde_json::json!({
            "vol_ratio": vol_ratio,
            "price_chg_pct": 0.1,
            "main_net_yi": 1.0,
            "sector": "测试板块",
            "push_subkind": subkind,
        })
        .to_string();
        Candidate {
            id: 1,
            push_time: Local::now().format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
            push_kind: kind.to_string(),
            code: "TEST_CODE_000001".to_string(),
            name: "测试".to_string(),
            push_price: 10.0,
            metric_json: json,
        }
    }

    #[test]
    fn volume_gate_cannot_be_bypassed_by_alternate_subkind() {
        for label in [Some("VolumeSurge"), Some("AuctionVolume"), None] {
            let mut c = candidate("P-02", "VolumeSurge", 4.99);
            c.metric_json =
                serde_json::json!({"vol_ratio": 4.99, "push_subkind": label}).to_string();
            assert!(IntradayMonitor::score_candidate(&c).unwrap().is_none());
            c.metric_json =
                serde_json::json!({"vol_ratio": 5.0, "push_subkind": label}).to_string();
            assert!(IntradayMonitor::score_candidate(&c).unwrap().is_some());
        }
    }

    #[test]
    fn notices_require_a_new_fill_and_use_the_executed_price() {
        use paper_trade::PaperTradeStatus::*;
        for (status, inserted, price, expected) in [
            (Filled, true, Some(10.37), Some(10.37)),
            (Filled, false, Some(10.37), None),
            (NotFilled, true, None, None),
            (Invalidated, true, None, None),
            (SignalTriggered, true, Some(10.37), None),
            (Filled, true, None, None),
        ] {
            let outcome = paper_trade::PaperOutcome {
                inserted,
                result: paper_trade::PaperResult {
                    status,
                    fill_price: price,
                    not_fill_reason: None,
                },
                terminal_receipt: None,
            };
            assert_eq!(new_fill_price(&outcome), expected);
        }
    }

    #[test]
    fn skips_auction_volume_with_low_vol_ratio() {
        let monitor = IntradayMonitor;
        let c = candidate("P-02", "AuctionVolume", 2.0);
        let s = monitor
            .evaluate_candidate(&c, Local::now())
            .expect("valid candidate");
        assert!(s.is_none(), "vol_ratio 2.0 < 5.0 应跳过");
    }

    #[test]
    fn accepts_auction_volume_with_high_vol_ratio() {
        let monitor = IntradayMonitor;
        let c = candidate("P-02", "AuctionVolume", 8.0);
        // 传 push_time 自身作为 now, 避开精度差
        let now = c.push_time_parsed().expect("valid time");
        let s = monitor
            .evaluate_candidate(&c, now)
            .expect("valid candidate");
        assert!(s.is_some());
        assert_eq!(s.expect("signal").source, "VolumeSurge");
    }

    #[test]
    fn skips_old_pushes_after_1h() {
        let monitor = IntradayMonitor;
        let mut c = candidate("D-01", "NewsCatalyst", 0.0);
        c.push_time = (Local::now() - Duration::hours(2))
            .format("%Y-%m-%d %H:%M:%S%.3f")
            .to_string();
        let s = monitor
            .evaluate_candidate(&c, Local::now())
            .expect("valid candidate");
        assert!(s.is_none(), "推送 2h 前应跳过");
    }

    #[test]
    fn accepts_pushes_within_1h() {
        let monitor = IntradayMonitor;
        let c = candidate("D-01", "NewsCatalyst", 0.0);
        // 传 push_time 自身作为 now, 避开精度差
        let now = c.push_time_parsed().expect("valid time");
        let s = monitor
            .evaluate_candidate(&c, now)
            .expect("valid candidate");
        assert!(s.is_some());
    }

    #[test]
    fn momentum_gets_highest_score() {
        let monitor = IntradayMonitor;
        let c = candidate("Momentum", "Momentum", 6.0);
        let now = c.push_time_parsed().expect("valid time");
        let s = monitor
            .evaluate_candidate(&c, now)
            .expect("valid candidate")
            .expect("signal");
        assert!((s.score - 8.02).abs() < 1e-9, "Momentum 应使用真实指标评分");
    }

    #[test]
    fn breakout_score_is_7_5() {
        let monitor = IntradayMonitor;
        let mut c = candidate("I-03", "Breakout", 4.0);
        c.metric_json = serde_json::json!({
            "vol_ratio": 4.0,
            "price_chg_pct": 5.0,
            "push_subkind": "Breakout"
        })
        .to_string();
        let now = c.push_time_parsed().expect("valid time");
        let s = monitor
            .evaluate_candidate(&c, now)
            .expect("valid candidate")
            .expect("signal");
        assert_eq!(s.score, 7.5);
    }

    #[test]
    fn unknown_kind_returns_none() {
        let monitor = IntradayMonitor;
        let c = candidate("UnknownKind", "UnknownSubkind", 0.0);
        let s = monitor
            .evaluate_candidate(&c, Local::now())
            .expect("valid candidate");
        assert!(s.is_none());
    }

    #[test]
    fn rejects_invalid_metric_json_explicitly() {
        let monitor = IntradayMonitor;
        let mut c = candidate("P-02", "AuctionVolume", 8.0);
        c.metric_json = "not-json".to_string();
        let error = monitor
            .evaluate_candidate(&c, Local::now())
            .expect_err("invalid JSON must fail");
        assert!(error.contains("metric_json 解析失败"));
    }

    #[test]
    fn rejects_future_push_time_explicitly() {
        let monitor = IntradayMonitor;
        let mut c = candidate("D-01", "NewsCatalyst", 1.0);
        c.push_time = (Local::now() + Duration::minutes(5))
            .format("%Y-%m-%d %H:%M:%S%.3f")
            .to_string();
        let error = monitor
            .evaluate_candidate(&c, Local::now())
            .expect_err("future row must fail");
        assert!(error.contains("位于未来"));
    }

    #[test]
    fn push_time_parser_accepts_database_seconds_precision() {
        let mut c = candidate("D-01", "NewsCatalyst", 1.0);
        c.push_time = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        assert!(c.push_time_parsed().is_ok());
    }

    #[test]
    fn push_kind_label_maps_d01() {
        let c = candidate("D-01", "NewsCatalyst", 0.0);
        assert_eq!(c.push_kind_label(), "NewsCatalyst");
    }

    #[test]
    fn push_kind_label_maps_postclose() {
        let c = candidate("盘后资金", "MainNetInflow", 0.0);
        assert_eq!(c.push_kind_label(), "MainNetInflow");
    }

    #[test]
    fn br098_every_registered_push_kind_reaches_its_real_strategy() {
        let successful = [
            ("D-01", "NewsCatalyst", 6.0, 0.1, 1.0),
            ("盘后资金", "MainNetInflow", 6.0, 0.1, 1.0),
            ("I-01", "SectorLeader", 6.0, 1.0, 1.0),
            ("I-03", "Breakout", 6.0, 5.0, 1.0),
            ("P-02", "VolumeSurge", 6.0, 1.0, 1.0),
            ("AuctionAnomaly", "AuctionAnomaly", 6.0, 1.0, 1.0),
            ("Momentum", "Momentum", 6.0, 1.0, 1.0),
        ];
        for (kind, expected_reason, vol_ratio, price_chg_pct, main_net_yi) in successful {
            let mut cand = candidate(kind, expected_reason, vol_ratio);
            cand.metric_json = serde_json::json!({
                "vol_ratio": vol_ratio,
                "price_chg_pct": price_chg_pct,
                "main_net_yi": main_net_yi,
                "sector": "测试板块",
                "push_subkind": expected_reason,
            })
            .to_string();
            let output = IntradayMonitor::score_candidate(&cand)
                .unwrap_or_else(|error| panic!("kind={kind}: {error}"))
                .unwrap_or_else(|| panic!("kind={kind} must reach its strategy"));
            assert_eq!(output.virtual_reason, expected_reason, "kind={kind}");
        }

        let mut llm = candidate("LLMSelect", "LLMSelect", 1.0);
        llm.metric_json = serde_json::json!({
            "llm_confidence": 0.8,
            "llm_verdict": "看多"
        })
        .to_string();
        let output = IntradayMonitor::score_candidate(&llm)
            .expect("valid LLM fields")
            .expect("LLMSelect strategy output");
        assert_eq!(output.virtual_reason, "LLMSelect");
    }

    #[test]
    fn br098_required_fields_and_llm_bounds_fail_explicitly() {
        for (kind, json, expected) in [
            ("P-02", "{}", "vol_ratio"),
            ("I-03", r#"{"vol_ratio":3.0}"#, "price_chg_pct"),
            ("盘后资金", r#"{"price_chg_pct":1.0}"#, "main_net_yi"),
            ("I-01", r#"{"price_chg_pct":1.0}"#, "sector"),
            (
                "LLMSelect",
                r#"{"llm_confidence":1.1,"llm_verdict":"看多"}"#,
                "越界",
            ),
            (
                "LLMSelect",
                r#"{"llm_confidence":0.8,"llm_verdict":" "}"#,
                "llm_verdict",
            ),
        ] {
            let mut cand = candidate(kind, kind, 1.0);
            cand.metric_json = json.to_string();
            let error = IntradayMonitor::score_candidate(&cand)
                .expect_err("missing/malformed required evidence must fail");
            assert!(error.contains(expected), "kind={kind} error={error}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn br126_intraday_tick_consumes_only_audited_valid_candidate() {
        let mut guard = prepare_execution_account();
        let good_code = unique_code("INTRADAY_GOOD");
        let bad_code = unique_code("INTRADAY_BAD");
        guard.codes.extend([good_code.clone(), bad_code.clone()]);
        seed_sizing_history(&good_code, &Local::now().date_naive().to_string(), 10.0);
        let good_id =
            crate::signal::push_recorder::record(&crate::signal::push_recorder::PushRecordMeta {
                code: good_code,
                name: "盘中有效候选".to_string(),
                push_kind: "P-02".to_string(),
                push_price: 10.0,
                metric_json: serde_json::json!({
                    "vol_ratio": 6.0,
                    "price_chg_pct": 1.0,
                    "push_subkind": "VolumeSurge"
                })
                .to_string(),
                source: "preopen".to_string(),
            })
            .expect("record valid candidate");
        let bad_id =
            crate::signal::push_recorder::record(&crate::signal::push_recorder::PushRecordMeta {
                code: bad_code,
                name: "盘中坏候选".to_string(),
                push_kind: "P-02".to_string(),
                push_price: 10.0,
                metric_json: serde_json::json!({"price_chg_pct": 1.0}).to_string(),
                source: "preopen".to_string(),
            })
            .expect("record structurally valid candidate for decision rejection");
        guard.push_ids.extend([good_id, bad_id]);
        let eligible_time = (Local::now() - Duration::minutes(1))
            .format("%Y-%m-%d %H:%M:%S%.3f")
            .to_string();
        let mut conn = DatabaseManager::get()
            .get_conn()
            .expect("test database connection");
        for id in [good_id, bad_id] {
            diesel::sql_query("UPDATE pushed_stocks SET push_time = ? WHERE id = ?")
                .bind::<diesel::sql_types::Text, _>(&eligible_time)
                .bind::<diesel::sql_types::BigInt, _>(id)
                .execute(&mut conn)
                .expect("place test candidate inside strict one-hour window");
        }

        assert_eq!(
            IntradayMonitor
                .tick_with_executor(test_risk_context(), &test_binding(), admitted_test_executor)
                .expect("intraday tick"),
            1
        );
        let good = consumption(good_id);
        assert!(good.consumed_at.is_some());
        assert_eq!(good.consumed_by.as_deref(), Some("intraday_monitor"));
        assert_eq!(good.outcome.as_deref(), Some("VolumeSurge"));
        let bad = consumption(bad_id);
        assert!(bad.consumed_at.is_none());
        assert!(bad.consumed_by.is_none());
        assert!(bad.outcome.is_none());
        assert_eq!(
            IntradayMonitor
                .tick_with_executor(test_risk_context(), &test_binding(), admitted_test_executor)
                .expect("idempotent follow-up tick"),
            0
        );
    }

    #[test]
    #[serial_test::serial]
    fn br126_replay_after_trade_before_consumption_does_not_buy_twice() {
        #[derive(diesel::QueryableByName)]
        struct TradeIdentity {
            #[diesel(sql_type = diesel::sql_types::Text)]
            plan_id: String,
        }

        let mut guard = prepare_execution_account();
        let code = unique_code("CRASH_REPLAY");
        guard.codes.push(code.clone());
        seed_sizing_history(&code, &Local::now().date_naive().to_string(), 10.0);
        let id =
            crate::signal::push_recorder::record(&crate::signal::push_recorder::PushRecordMeta {
                code: code.clone(),
                name: "成交后消费前重放".to_string(),
                push_kind: "P-02".to_string(),
                push_price: 10.0,
                metric_json: serde_json::json!({
                    "vol_ratio": 6.0,
                    "price_chg_pct": 1.0,
                    "push_subkind": "VolumeSurge"
                })
                .to_string(),
                source: "preopen".to_string(),
            })
            .expect("record replay candidate");
        guard.push_ids.push(id);
        let mut conn = DatabaseManager::get()
            .get_conn()
            .expect("test database connection");
        diesel::sql_query("UPDATE pushed_stocks SET push_time = ? WHERE id = ?")
            .bind::<diesel::sql_types::Text, _>(
                (Local::now() - Duration::minutes(1))
                    .format("%Y-%m-%d %H:%M:%S%.3f")
                    .to_string(),
            )
            .bind::<diesel::sql_types::BigInt, _>(id)
            .execute(&mut conn)
            .expect("place candidate inside decision window");

        assert_eq!(
            IntradayMonitor
                .tick_with_executor(test_risk_context(), &test_binding(), admitted_test_executor)
                .expect("first buy"),
            1
        );
        let first: Vec<TradeIdentity> = diesel::sql_query(
            "SELECT plan_id FROM paper_trades WHERE code = ? AND direction = 'buy'",
        )
        .bind::<diesel::sql_types::Text, _>(&code)
        .load(&mut conn)
        .expect("first persisted trade");
        assert_eq!(first.len(), 1);

        // Emulate a crash after paper_trades commits but before pushed_stocks is consumed.
        diesel::sql_query(
            "UPDATE pushed_stocks SET consumed_at = NULL, consumed_by = NULL, outcome = NULL WHERE id = ?",
        )
        .bind::<diesel::sql_types::BigInt, _>(id)
        .execute(&mut conn)
        .expect("restore unconsumed candidate");
        std::thread::sleep(std::time::Duration::from_millis(5));

        assert_eq!(
            IntradayMonitor
                .tick_with_executor(test_risk_context(), &test_binding(), admitted_test_executor)
                .expect("immediate replay after crash"),
            0
        );
        let replayed: Vec<TradeIdentity> = diesel::sql_query(
            "SELECT plan_id FROM paper_trades WHERE code = ? AND direction = 'buy'",
        )
        .bind::<diesel::sql_types::Text, _>(&code)
        .load(&mut conn)
        .expect("trade identities after replay");
        assert_eq!(replayed.len(), 1, "replayed candidate created a second buy");
        assert_eq!(replayed[0].plan_id, first[0].plan_id);
        assert!(consumption(id).consumed_at.is_some());

        diesel::sql_query(
            "UPDATE pushed_stocks SET consumed_at = NULL, consumed_by = NULL, outcome = NULL WHERE id = ?",
        )
        .bind::<diesel::sql_types::BigInt, _>(id)
        .execute(&mut conn)
        .expect("restore candidate for replay after reservation expiry");
        diesel::sql_query(
            "UPDATE order_idempotency SET reserved_at = datetime('now', '-61 seconds') \
             WHERE business_order_id = ?",
        )
        .bind::<diesel::sql_types::Text, _>(&first[0].plan_id)
        .execute(&mut conn)
        .expect("expire short reservation to test durable idempotency");
        assert_eq!(
            IntradayMonitor
                .tick_with_executor(test_risk_context(), &test_binding(), admitted_test_executor)
                .expect("replay after reservation expiry"),
            0
        );
        assert!(consumption(id).consumed_at.is_some());

        diesel::sql_query(
            "UPDATE pushed_stocks SET consumed_at = NULL, consumed_by = NULL, outcome = NULL, push_time = ? WHERE id = ?",
        )
        .bind::<diesel::sql_types::Text, _>(
            (Local::now() - Duration::hours(2))
                .format("%Y-%m-%d %H:%M:%S%.3f")
                .to_string(),
        )
        .bind::<diesel::sql_types::BigInt, _>(id)
        .execute(&mut conn)
        .expect("restore stale candidate after trade commit");
        assert_eq!(
            IntradayMonitor
                .tick_with_executor(test_risk_context(), &test_binding(), admitted_test_executor)
                .expect("replay after decision window"),
            0
        );
        assert!(consumption(id).consumed_at.is_some());
    }

    #[test]
    #[serial_test::serial]
    fn br134_reduce_only_context_allows_paper_buy_after_20260922_policy() {
        let mut guard = prepare_execution_account();
        let code = unique_code("REDUCE_ONLY");
        guard.codes.push(code.clone());
        seed_sizing_history(&code, &Local::now().date_naive().to_string(), 10.0);
        let id =
            crate::signal::push_recorder::record(&crate::signal::push_recorder::PushRecordMeta {
                code,
                name: "风险模式候选".to_string(),
                push_kind: "P-02".to_string(),
                push_price: 10.0,
                metric_json: serde_json::json!({
                    "vol_ratio": 6.0,
                    "price_chg_pct": 1.0,
                    "push_subkind": "VolumeSurge"
                })
                .to_string(),
                source: "preopen".to_string(),
            })
            .expect("record candidate");
        guard.push_ids.push(id);
        let eligible_time = (Local::now() - Duration::minutes(1))
            .format("%Y-%m-%d %H:%M:%S%.3f")
            .to_string();
        let mut conn = DatabaseManager::get()
            .get_conn()
            .expect("test database connection");
        diesel::sql_query("UPDATE pushed_stocks SET push_time = ? WHERE id = ?")
            .bind::<diesel::sql_types::Text, _>(&eligible_time)
            .bind::<diesel::sql_types::BigInt, _>(id)
            .execute(&mut conn)
            .expect("place candidate inside decision window");

        let context = risk_context(
            crate::risk::action_gate::AccountMode::ReduceOnly,
            crate::monitor::data_mode::DataMode::Full,
        );
        assert_eq!(
            IntradayMonitor
                .tick_with_executor(context, &test_binding(), admitted_test_executor)
                .expect("account mode is informational for paper buy"),
            1
        );
        let row = consumption(id);
        assert!(row.consumed_at.is_some());
        assert_eq!(row.consumed_by.as_deref(), Some("intraday_monitor"));
        assert_eq!(row.outcome.as_deref(), Some("VolumeSurge"));
    }

    #[test]
    #[serial_test::serial]
    fn br126_evening_review_consumes_momentum_once_per_day() {
        let mut guard = prepare_execution_account();
        let code = unique_code("EVENING");
        guard.codes.push(code.clone());
        seed_sizing_history(&code, "2098-01-02", 10.0);
        let id =
            crate::signal::push_recorder::record(&crate::signal::push_recorder::PushRecordMeta {
                code,
                name: "盘后动量候选".to_string(),
                push_kind: "Momentum".to_string(),
                push_price: 10.0,
                metric_json: serde_json::json!({
                    "vol_ratio": 6.0,
                    "price_chg_pct": 1.0,
                    "push_subkind": "Momentum"
                })
                .to_string(),
                source: "postclose".to_string(),
            })
            .expect("record evening candidate");
        guard.push_ids.push(id);
        let review_date = NaiveDate::from_ymd_opt(2098, 1, 2).unwrap();
        let mut conn = DatabaseManager::get()
            .get_conn()
            .expect("test database connection");
        diesel::sql_query("UPDATE pushed_stocks SET push_time = ? WHERE id = ?")
            .bind::<diesel::sql_types::Text, _>(format!("{review_date} 15:00:00.000"))
            .bind::<diesel::sql_types::BigInt, _>(id)
            .execute(&mut conn)
            .expect("place candidate before evening cutoff");

        assert_eq!(
            evening_review_with_executor(
                review_date,
                test_risk_context(),
                &test_binding(),
                admitted_test_executor,
            )
            .expect("evening review"),
            1
        );
        let row = consumption(id);
        assert!(row.consumed_at.is_some());
        assert_eq!(row.consumed_by.as_deref(), Some("evening_review"));
        assert_eq!(row.outcome.as_deref(), Some("Momentum"));
        assert_eq!(
            evening_review_with_executor(
                review_date,
                test_risk_context(),
                &test_binding(),
                admitted_test_executor,
            )
            .expect("same-day reentry"),
            0
        );
    }

    #[test]
    #[serial_test::serial]
    fn br126_intraday_tick_rejects_a_valid_but_below_threshold_score_before_quote() {
        let mut guard = prepare_execution_account();
        let code = unique_code("INTRADAY_LOW_SCORE");
        guard.codes.push(code.clone());
        let id =
            crate::signal::push_recorder::record(&crate::signal::push_recorder::PushRecordMeta {
                code,
                name: "盘中低分候选".to_string(),
                push_kind: "盘后资金".to_string(),
                push_price: 10.0,
                metric_json: serde_json::json!({
                    "main_net_yi": 1.0,
                    "price_chg_pct": -20.0,
                    "push_subkind": "MainNetInflow"
                })
                .to_string(),
                source: "preopen".to_string(),
            })
            .expect("record low-score candidate");
        guard.push_ids.push(id);
        let eligible_time = (Local::now() - Duration::minutes(1))
            .format("%Y-%m-%d %H:%M:%S%.3f")
            .to_string();
        let mut conn = DatabaseManager::get()
            .get_conn()
            .expect("test database connection");
        diesel::sql_query("UPDATE pushed_stocks SET push_time = ? WHERE id = ?")
            .bind::<diesel::sql_types::Text, _>(&eligible_time)
            .bind::<diesel::sql_types::BigInt, _>(id)
            .execute(&mut conn)
            .expect("place low-score candidate inside strict window");

        assert_eq!(
            IntradayMonitor
                .tick_with_executor(test_risk_context(), &test_binding(), |_, _| {
                    panic!("below-threshold candidate must not execute")
                })
                .expect("low-score tick"),
            0
        );
        assert!(consumption(id).consumed_at.is_none());
    }

    #[test]
    #[serial_test::serial]
    fn br126_evening_review_skips_wrong_kind_bad_metrics_and_empty_strategy_output() {
        let mut guard = prepare_execution_account();
        let review_date = NaiveDate::from_ymd_opt(2098, 1, 3).unwrap();
        let fixtures = [
            ("D-01", serde_json::json!({"price_chg_pct": 1.0})),
            ("Momentum", serde_json::json!({})),
            (
                "Momentum",
                serde_json::json!({"vol_ratio": 2.0, "price_chg_pct": 1.0}),
            ),
        ];
        let mut conn = DatabaseManager::get()
            .get_conn()
            .expect("test database connection");
        for (index, (kind, metrics)) in fixtures.into_iter().enumerate() {
            let code = unique_code(&format!("EVENING_SKIP_{index}"));
            guard.codes.push(code.clone());
            let id = crate::signal::push_recorder::record(
                &crate::signal::push_recorder::PushRecordMeta {
                    code,
                    name: format!("盘后跳过候选{index}"),
                    push_kind: kind.to_string(),
                    push_price: 10.0,
                    metric_json: metrics.to_string(),
                    source: "postclose".to_string(),
                },
            )
            .expect("record evening skip candidate");
            guard.push_ids.push(id);
            diesel::sql_query("UPDATE pushed_stocks SET push_time = ? WHERE id = ?")
                .bind::<diesel::sql_types::Text, _>(format!("{review_date} 15:00:00.000"))
                .bind::<diesel::sql_types::BigInt, _>(id)
                .execute(&mut conn)
                .expect("place evening skip candidate before cutoff");
        }

        assert_eq!(
            evening_review_with_executor(
                review_date,
                test_risk_context(),
                &test_binding(),
                |_, _| { panic!("ineligible evening candidate must not execute") }
            )
            .expect("skip-only review"),
            0
        );
        assert!(guard
            .push_ids
            .iter()
            .all(|id| consumption(*id).consumed_at.is_none()));
    }

    #[test]
    #[serial_test::serial]
    fn evening_failure_debounce_is_explicit_and_resettable() {
        let _guard = prepare_execution_account();
        let review_date = NaiveDate::from_ymd_opt(2198, 1, 4).unwrap();
        *EVENING_LAST_RUN.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *EVENING_LAST_FAIL.lock().unwrap_or_else(|e| e.into_inner()) = Some(chrono::Utc::now());
        let error = evening_review_with_executor(
            review_date,
            test_risk_context(),
            &test_binding(),
            |_, _| panic!("debounced review must not execute"),
        )
        .expect_err("recent failure must debounce");
        assert!(error.contains("debounce"));
        *EVENING_LAST_FAIL.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}
