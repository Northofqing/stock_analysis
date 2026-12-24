//! BR-134 虚拟仓卖出闭环（独立 PaperLedger 批次持仓 × 四大铁律）。
//!
//! 显式激活 epoch 的 seed/成交事件按 FIFO 重建，只把 T+1 可卖
//! 批次的数量、加权成本和最早日期交给每 tick 的实时价（BR-218 5s 门）+ 日K指标
//! （MA5/20/60、ATR14、布林+MACD）评估四大铁律卖出条件；触发则虚拟卖出
//! （独立 PaperLedger 原子写 event/head + paper_trades + order_audit），
//! 返回结果供 monitor 推送。
//!
//! BR-023 隔离：本模块零写 stock_position；交易权限只来自锁内模拟账本，
//! 用户后续真实账户快照不覆盖模拟账户资金。
//!
//! 卖出判定统一走 `pipeline::position_tracker::evaluate_sell_rules`（BR-134
//! 抽离的纯函数），与旧模拟仓 track_position 共用，避免规则漂移。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use diesel::prelude::*;
use diesel::sql_types::Text;
use log::{info, warn};

use crate::data_gateway::historical_bars::HistoricalBarsGateway;
use crate::data_provider::KlineData;
use crate::database::decision_outcome;
use crate::database::paper_inventory_failure_audit::{
    append_failure_on_conn, PaperInventoryFailureRecord, PaperInventoryFailureStage,
    PaperInventorySourceFact,
};
use crate::database::DatabaseManager;
use crate::pipeline::position_tracker::{evaluate_sell_rules_with_net_return, SellEvaluation};
use crate::strategy::detect_boll_macd_signal;
use crate::trading::paper_trade::{Direction, PaperRiskContext, PaperSignal, PaperTradeStatus};
use crate::trend_analyzer::StockTrendAnalyzer;

/// 可卖持仓视图（由 Filled 成交按 FIFO 重建）。
#[derive(Debug, Clone)]
pub struct PaperPosition {
    pub code: String,
    pub name: String,
    /// T+1 可卖数量（股，> 0）
    pub quantity: i64,
    /// 可卖批次加权成本
    pub avg_buy_price: f64,
    /// 每笔原始买入佣金按 FIFO 剩余可卖股数分摊的 Scenario 成本。
    pub buy_fee_cost: f64,
    /// 最早可卖批次的买入日期
    pub first_buy_date: chrono::NaiveDate,
    /// 绑定评估日、成交身份与剩余批次的规范化审计证据。
    pub inventory_audit_evidence: String,
    /// `effective:<paper_trade_id>` lot identities; used for deterministic
    /// decision linkage on exit. Empty when the caller has no ledger lots.
    pub lot_ids: Vec<String>,
    /// Required for production execution; legacy diagnostic inventories cannot authorize orders.
    pub checkpoint: Option<crate::trading::paper_ledger_runtime::InventoryCheckpoint>,
}

/// 一次卖出动作的结果（供 monitor 推送）。
#[derive(Debug, Clone)]
pub struct PaperSellResult {
    pub code: String,
    pub name: String,
    pub quantity: i64,
    pub price: f64,
    /// 净收益率（逐笔买入成本分摊 + 本次卖出费用，Scenario 口径）
    pub return_rate_pct: f64,
    pub reason: String,
}

// ============================================================================
// 日K指标缓存（15min TTL）— 避免每 30s tick 对每只持仓拉一次 K 线
// ============================================================================

#[derive(Debug, Clone)]
struct Indicators {
    ma5: Option<f64>,
    ma20: Option<f64>,
    ma60: Option<f64>,
    atr: Option<f64>,
    boll_macd: crate::strategy::BollMacdSignal,
}

const INDICATOR_TTL: Duration = Duration::from_secs(15 * 60);

static INDICATOR_CACHE: Mutex<Option<HashMap<String, (Instant, Indicators)>>> = Mutex::new(None);

fn cached_indicators(code: &str) -> Option<Indicators> {
    let guard = INDICATOR_CACHE.lock().ok()?;
    let map = guard.as_ref()?;
    let (stored_at, indicators) = map.get(code)?;
    if stored_at.elapsed() > INDICATOR_TTL {
        return None;
    }
    Some(indicators.clone())
}

fn store_indicators(code: &str, indicators: Indicators) {
    if let Ok(mut guard) = INDICATOR_CACHE.lock() {
        let map = guard.get_or_insert_with(HashMap::new);
        map.insert(code.to_string(), (Instant::now(), indicators));
        if map.len() > 500 {
            map.clear(); // 上限保护：缓存超载时整体失效，下次 tick 重拉
        }
    }
}

/// ATR14：最近 14 个交易日的真实波幅（True Range）均值。
/// TR = max(high-low, |high-prev_close|, |low-prev_close|)，计入隔夜跳空；
/// 旧实现只用 high-low，会低估跳空行情（2026-11-19 审查）。K 线按日期降序
/// （最新在前），这里先归一化排序，避免不同来源顺序差异改变结果。
fn atr14(data: &[KlineData]) -> Option<f64> {
    let mut bars = data.iter().collect::<Vec<_>>();
    bars.sort_by_key(|bar| std::cmp::Reverse(bar.date));
    if bars.len() < 15 {
        // 14 个 TR 需要 14 根当根 + 每根的前收盘，至少 15 根。
        return None;
    }
    let mut sum = 0.0;
    for index in 0..14 {
        let bar = bars[index];
        let prev_close = bars[index + 1].close;
        let tr = (bar.high - bar.low)
            .max((bar.high - prev_close).abs())
            .max((bar.low - prev_close).abs());
        if !tr.is_finite() || tr < 0.0 {
            return None;
        }
        sum += tr;
    }
    Some(sum / 14.0)
}

/// StopLoss::new consumes ATR percentage relative to the entry price. The
/// admitted daily-bar range above is CNY/share, so normalize at this boundary.
fn atr_percent_for_entry(atr_cny: Option<f64>, entry_price: f64) -> Option<f64> {
    atr_cny
        .filter(|atr| atr.is_finite() && *atr > 0.0)
        .filter(|_| entry_price.is_finite() && entry_price > 0.0)
        .map(|atr| atr / entry_price * 100.0)
        .filter(|pct| pct.is_finite())
}

fn daily_indicators(code: &str, records: &[KlineData]) -> Indicators {
    let trend = StockTrendAnalyzer::new().analyze_with_kline(records, code);
    Indicators {
        ma5: (trend.ma5 > 0.0).then_some(trend.ma5),
        ma20: (trend.ma20 > 0.0).then_some(trend.ma20),
        ma60: (trend.ma60 > 0.0).then_some(trend.ma60),
        atr: atr14(records),
        boll_macd: detect_boll_macd_signal(records),
    }
}

/// 独立对照账户只读判定。绝不进入真实账本缓存、扫描或委托接口。
pub fn shadow_exit_reason(
    code: &str,
    name: &str,
    buy: (chrono::NaiveDate, f64, u32),
    now: (chrono::NaiveDate, f64),
    net_pct: f64,
    settled: &[KlineData],
) -> Option<String> {
    let indicators = daily_indicators(code, settled);
    let eval = SellEvaluation {
        code,
        name,
        buy_date: buy.0,
        buy_price: buy.1,
        quantity: u64::from(buy.2),
        today: now.0,
        current_price: now.1,
        ma5: indicators.ma5,
        ma20: indicators.ma20,
        ma60: indicators.ma60,
        atr: atr_percent_for_entry(indicators.atr, buy.1),
        boll_macd: Some(&indicators.boll_macd),
    };
    evaluate_sell_rules_with_net_return(&eval, net_pct)
}

/// 拉取并缓存日K指标（MA5/20/60、ATR14、布林+MACD）。
/// 失败出声（warn 在调用方），本 tick 跳过该只（fail-closed）。
fn fetch_indicators(code: &str, io: &impl PaperSellReadIo) -> Result<Indicators, String> {
    if let Some(cached) = cached_indicators(code) {
        return Ok(cached);
    }
    let records = io.daily_bars(code)?;
    if records.is_empty() {
        return Err(format!("{code} 日K为空"));
    }
    let indicators = daily_indicators(code, &records);
    store_indicators(code, indicators.clone());
    Ok(indicators)
}

// ============================================================================
// 聚合持仓
// ============================================================================

/// 从 paper_trades 逐行重建当前持仓，只返回 T+1 可卖候选。
/// Legacy diagnostic reader only. Production scan inventory comes exclusively
/// from the explicitly active PaperLedger epoch, including seed sellability.
pub fn aggregate_open_positions() -> Result<Vec<PaperPosition>, String> {
    let db = DatabaseManager::try_get().ok_or("DB 未初始化，无法取得模拟持仓")?;
    aggregate_open_positions_at(db, chrono::Local::now().date_naive())
}

fn aggregate_open_positions_at(
    db: &DatabaseManager,
    as_of_date: chrono::NaiveDate,
) -> Result<Vec<PaperPosition>, String> {
    match crate::performance::economic_position::query_effective_fills_through_from_database(
        db, as_of_date,
    )
    .and_then(|set| positions_from_effective(&set))
    {
        Ok(positions) => Ok(positions),
        Err(error) => {
            // Raw rows are used ONLY to persist failure evidence. They cannot
            // recover/authorize an unavailable effective inventory.
            match audit_raw_inventory_failure(db, as_of_date, &error) {
                Ok(diagnostic) => Err(diagnostic),
                Err(audit_error) => Err(format!("{error}; {audit_error}")),
            }
        }
    }
}

pub fn positions_from_effective(
    set: &crate::trading::paper_ledger::VerifiedEffectiveFillSet,
) -> Result<Vec<PaperPosition>, String> {
    let sample = set
        .opening_inventory_sample()
        .map_err(|error| error.to_string())?;
    Ok(sample
        .sellable_positions()
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|position| PaperPosition {
            code: position.code,
            name: position.name,
            quantity: i64::from(position.quantity),
            avg_buy_price: position.basis.cny() / f64::from(position.quantity),
            buy_fee_cost: position.buy_fee.cny(),
            first_buy_date: position.first_buy_date,
            inventory_audit_evidence: format!(
                "OpeningInventorySampleV1;effective_projection={};seed={:?}",
                sample.projection_hash, sample.seed_binding
            ),
            lot_ids: position.lot_ids,
            checkpoint: None,
        })
        .collect())
}

fn audit_raw_inventory_failure(
    db: &DatabaseManager,
    as_of_date: chrono::NaiveDate,
    effective_error: &str,
) -> Result<String, String> {
    let mut conn = db
        .get_conn()
        .map_err(|error| format!("DB 连接失败: {error}；BR-249 来源不可用，失败审计未形成"))?;
    let rows = diesel::sql_query(
        "SELECT id, code, name, direction, fill_price, quantity, \
                CAST(ts AS TEXT) AS occurred_at \
         FROM paper_trades \
         WHERE status = 'Filled' \
         ORDER BY ts ASC, id ASC",
    )
    .load::<FilledTradeRow>(&mut conn)
    .map_err(|error| {
        format!("paper_trades Filled 读取失败: {error}；BR-249 来源事实不可用，失败审计未形成")
    })?;
    let source_facts = rows
        .iter()
        .map(|row| {
            PaperInventorySourceFact::new(
                row.id,
                row.code.clone(),
                row.name.clone(),
                row.direction.clone(),
                row.fill_price,
                row.quantity,
                row.occurred_at.clone(),
            )
        })
        .collect::<Vec<_>>();

    Ok(audit_inventory_failure(
        &mut conn,
        as_of_date,
        PaperInventoryFailureStage::RebuildFifo,
        effective_error,
        &source_facts,
    ))
}

fn audit_inventory_failure(
    conn: &mut SqliteConnection,
    as_of_date: chrono::NaiveDate,
    stage: PaperInventoryFailureStage,
    diagnostic: &str,
    source_facts: &[PaperInventorySourceFact],
) -> String {
    let record = PaperInventoryFailureRecord {
        as_of_date,
        stage,
        diagnostic,
        source_facts,
    };
    match append_failure_on_conn(conn, &record) {
        Ok(receipt) => format!(
            "{diagnostic}; BR-249 audit_id={} record_hash={} disposition={}",
            receipt.audit_id,
            receipt.record_hash,
            receipt.disposition.as_str()
        ),
        Err(error) => {
            format!("{diagnostic}; BR-249 持久失败审计不可用: {error}")
        }
    }
}

#[derive(QueryableByName)]
struct FilledTradeRow {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    id: i64,
    #[diesel(sql_type = diesel::sql_types::Text)]
    code: String,
    #[diesel(sql_type = diesel::sql_types::Text)]
    name: String,
    #[diesel(sql_type = diesel::sql_types::Text)]
    direction: String,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Double>)]
    fill_price: Option<f64>,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    quantity: i64,
    #[diesel(sql_type = diesel::sql_types::Text)]
    occurred_at: String,
}

/// 当日是否已对该 code 卖出（当日一票一卖幂等）。
#[cfg(test)]
fn already_sold_today(db: &DatabaseManager, code: &str, today: &str) -> Result<bool, String> {
    let mut conn = db
        .get_conn()
        .map_err(|error| format!("DB 连接失败: {error}"))?;
    let count: i64 = diesel::sql_query(
        "SELECT COUNT(*) AS n FROM paper_trades \
         WHERE code = ? AND direction = 'sell' AND status = 'Filled' AND date(ts) = ?",
    )
    .bind::<diesel::sql_types::Text, _>(code)
    .bind::<diesel::sql_types::Text, _>(today)
    .load::<CountRow>(&mut conn)
    .map_err(|error| format!("当日卖出幂等检查失败: {error}"))?
    .first()
    .map(|row: &CountRow| row.n)
    .unwrap_or(0);
    Ok(count > 0)
}

#[derive(QueryableByName)]
struct CountRow {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    n: i64,
}

// ============================================================================
// 盘中时间窗（已核验交易日，北京时间 9:30-11:30 / 13:00-15:00）
// ============================================================================

fn in_trading_session() -> bool {
    intraday_session_open_at(chrono::Utc::now())
}

/// Scheduling eligibility for both paper buy and sell scans.
pub fn intraday_session_open_at(now: chrono::DateTime<chrono::Utc>) -> bool {
    let shanghai = chrono::FixedOffset::east_opt(8 * 60 * 60).expect("Shanghai offset");
    let now = now.with_timezone(&shanghai);
    matches!(
        crate::calendar::verified_a_share_trading_day(now.date_naive()),
        Ok(true)
    ) && crate::calendar::session_at(now.naive_local()).is_trading()
}

// ============================================================================
// 卖出扫描
// ============================================================================

#[derive(Clone, Copy, Debug)]
pub enum PaperScanPhase {
    Intraday,
    PostClose,
}

#[derive(Debug)]
pub struct PaperScanFailure {
    pub sold: Vec<PaperSellResult>,
    pub detail: String,
}

impl std::fmt::Display for PaperScanFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} (completed_sales={})",
            self.detail,
            self.sold.len()
        )
    }
}

struct PaperScanJob {
    worker: tokio::task::JoinHandle<Result<Vec<PaperSellResult>, String>>,
    sold: Arc<Mutex<Vec<PaperSellResult>>>,
}

/// Owns blocking paper work independently of the async caller awaiting it.
/// The monitor supervisor must call `close_and_drain` before closing writers
/// or releasing the instance lease, including when the caller future is dropped.
#[derive(Default)]
pub struct PaperScanSession {
    closing: Arc<AtomicBool>,
    active: tokio::sync::Mutex<Option<PaperScanJob>>,
}

impl PaperScanSession {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn scan(
        &self,
        phase: PaperScanPhase,
        risk_context: PaperRiskContext,
    ) -> Result<Vec<PaperSellResult>, PaperScanFailure> {
        if matches!(phase, PaperScanPhase::Intraday) && !in_trading_session() {
            return Ok(Vec::new());
        }
        let today = chrono::Local::now().date_naive();
        if matches!(phase, PaperScanPhase::PostClose) {
            let io = ClosePaperSellReadIo::new(today).map_err(|detail| PaperScanFailure {
                sold: Vec::new(),
                detail,
            })?;
            return self.scan_with_io(risk_context, today, Arc::new(io)).await;
        }
        self.scan_with_io(risk_context, today, Arc::new(ProductionPaperSellReadIo))
            .await
    }

    async fn scan_with_io(
        &self,
        risk_context: PaperRiskContext,
        today: chrono::NaiveDate,
        io: Arc<impl PaperSellReadIo + Send + Sync + 'static>,
    ) -> Result<Vec<PaperSellResult>, PaperScanFailure> {
        let mut active = self.active.lock().await;
        if self.closing.load(Ordering::SeqCst) {
            return Err(PaperScanFailure {
                sold: Vec::new(),
                detail: "paper scan session is closing".to_owned(),
            });
        }
        if active.is_some() {
            return Err(PaperScanFailure {
                sold: Vec::new(),
                detail: "previous paper scan still requires supervisor drain".to_owned(),
            });
        }
        let closing = Arc::clone(&self.closing);
        let sold = Arc::new(Mutex::new(Vec::new()));
        let worker_sold = Arc::clone(&sold);
        *active = Some(PaperScanJob {
            sold,
            worker: tokio::task::spawn_blocking(move || {
                scan_and_sell_inner_with_io(
                    risk_context,
                    today,
                    io.as_ref(),
                    &closing,
                    &worker_sold,
                )
            }),
        });
        // Await a borrowed handle: dropping this future releases the mutex,
        // leaving the worker owned by the session for the supervisor to join.
        Self::join_active(&mut active).await
    }

    /// Close admission immediately; this never waits for the active-slot lock.
    pub fn cancel(&self) {
        self.closing.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    pub async fn close_and_drain(&self) -> Result<Vec<PaperSellResult>, PaperScanFailure> {
        self.cancel();
        let mut active = self.active.lock().await;
        Self::join_active(&mut active).await
    }

    async fn join_active(
        active: &mut Option<PaperScanJob>,
    ) -> Result<Vec<PaperSellResult>, PaperScanFailure> {
        let Some(job) = active.as_mut() else {
            return Ok(Vec::new());
        };
        let result = (&mut job.worker).await;
        let job = active.take().expect("joined paper scan");
        let completed = job
            .sold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match result {
            Ok(Ok(sold)) => Ok(sold),
            other => Err(PaperScanFailure {
                sold: completed,
                detail: match other {
                    Ok(Err(error)) => error,
                    Err(error) => format!("paper scan blocking worker join failed: {error}"),
                    Ok(Ok(_)) => unreachable!("success handled above"),
                },
            }),
        }
    }
}

/// 盘中卖出扫描（30s tick）：带交易时段守卫。
pub fn scan_and_sell(risk_context: PaperRiskContext) -> Result<Vec<PaperSellResult>, String> {
    if !in_trading_session() {
        return Ok(Vec::new());
    }
    scan_and_sell_inner(risk_context)
}

/// 收盘后卖出扫描（15:30 evening_review）：无交易时段守卫。
pub fn scan_and_sell_post_close(
    risk_context: PaperRiskContext,
) -> Result<Vec<PaperSellResult>, String> {
    scan_and_sell_inner(risk_context)
}

fn scan_and_sell_inner(risk_context: PaperRiskContext) -> Result<Vec<PaperSellResult>, String> {
    let today = chrono::Local::now().date_naive();
    scan_and_sell_inner_with_io(
        risk_context,
        today,
        &ProductionPaperSellReadIo,
        &AtomicBool::new(false),
        &Mutex::new(Vec::new()),
    )
}

/// External reads used by the real scan; rule evaluation stays below this seam.
trait PaperSellReadIo {
    fn ledger_db(&self) -> Result<&DatabaseManager, String> {
        DatabaseManager::try_get().ok_or_else(|| "DB not initialized".into())
    }
    fn positions(&self, today: chrono::NaiveDate) -> Result<Vec<PaperPosition>, String>;
    fn execution_quote(&self, code: &str) -> Result<crate::broker::ExecutionQuote, String>;
    fn daily_bars(&self, code: &str) -> Result<Vec<KlineData>, String> {
        HistoricalBarsGateway::new()
            .daily_bars(code, 90)
            .map(|admitted| admitted.records().to_vec())
            .map_err(|error| format!("{code} 日K获取失败: {error}"))
    }
    fn already_sold(&self, code: &str, today: &str) -> Result<bool, String> {
        crate::trading::paper_ledger_runtime::already_sold_today(code, today)
    }
    fn execute(
        &self,
        position: &PaperPosition,
        signal: &PaperSignal,
        quote: &crate::broker::ExecutionQuote,
        cancelled: &AtomicBool,
    ) -> Result<crate::trading::paper_trade::PaperOutcome, String> {
        let checkpoint = position
            .checkpoint
            .as_ref()
            .ok_or("paper sell candidate lacks ledger checkpoint")?;
        crate::trading::paper_ledger_runtime::execute_candidate(
            checkpoint, signal, quote, cancelled,
        )
    }
}

struct ProductionPaperSellReadIo;

impl PaperSellReadIo for ProductionPaperSellReadIo {
    fn positions(&self, today: chrono::NaiveDate) -> Result<Vec<PaperPosition>, String> {
        crate::trading::paper_ledger_runtime::sellable_positions(today)
    }

    fn execution_quote(&self, code: &str) -> Result<crate::broker::ExecutionQuote, String> {
        crate::broker::execution_quote(code)
    }
}

/// 盘后卖出评估的读取口：成交价取当日收盘 Mark。
/// 收盘后没有新的实时报价，BR-218 的 5s 新鲜度门在这里不适用；
/// 价带仍按当日校验（authority 优先，未交付时用 op67 观察价带）。
struct ClosePaperSellReadIo {
    quotes: HashMap<String, crate::broker::ExecutionQuote>,
}

impl ClosePaperSellReadIo {
    fn new(today: chrono::NaiveDate) -> Result<Self, String> {
        let db = DatabaseManager::try_get().ok_or("DB not initialized")?;
        let binding = crate::trading::paper_ledger_runtime::active_binding()?;
        let view = crate::trading::paper_ledger::PaperLedger::open(db, &chrono::Utc::now)
            .read(&binding)
            .map_err(|error| error.to_string())?;
        let shanghai =
            chrono::FixedOffset::east_opt(8 * 60 * 60).expect("Shanghai UTC offset is fixed");
        let mut quotes = HashMap::new();
        for lot in &view.lots {
            let code = lot.code.as_str();
            let mark = view
                .marks
                .get(code)
                .ok_or_else(|| format!("paper close {code} missing mark"))?;
            let price_date = mark.observed_at.with_timezone(&shanghai).date_naive();
            if price_date != today {
                return Err(format!(
                    "paper close {code} lacks exact price_date={today} (mark {price_date})"
                ));
            }
            let close = mark.price.micros() as f64 / 1_000_000.0;
            quotes.insert(
                code.to_owned(),
                crate::broker::closing_execution_quote(code, today, close)?,
            );
        }
        Ok(Self { quotes })
    }
}

impl PaperSellReadIo for ClosePaperSellReadIo {
    fn positions(&self, today: chrono::NaiveDate) -> Result<Vec<PaperPosition>, String> {
        crate::trading::paper_ledger_runtime::sellable_positions(today)
    }

    fn execution_quote(&self, code: &str) -> Result<crate::broker::ExecutionQuote, String> {
        self.quotes
            .get(code)
            .cloned()
            .ok_or_else(|| format!("paper close {code} missing in closing quotes"))
    }
}

fn scan_and_sell_inner_with_io(
    risk_context: PaperRiskContext,
    today: chrono::NaiveDate,
    io: &impl PaperSellReadIo,
    cancelled: &AtomicBool,
    completed: &Mutex<Vec<PaperSellResult>>,
) -> Result<Vec<PaperSellResult>, String> {
    if cancelled.load(Ordering::SeqCst) {
        return Ok(Vec::new());
    }
    let positions = io.positions(today)?;
    if positions.is_empty() {
        return Ok(Vec::new());
    }
    let mut sold = Vec::new();
    for (index, original) in positions.iter().enumerate() {
        if cancelled.load(Ordering::SeqCst) {
            break;
        }
        // The preceding attempt may itself append a terminal and advance the
        // account head. Re-read the entire next candidate (cost/qty/T+1/proof),
        // then re-evaluate it; never attach a fresh head to an old decision.
        // The initial code list is bounded, and disappeared inventory is skipped.
        let candidate = if index > 0 && original.checkpoint.is_some() {
            io.positions(today)?
                .into_iter()
                .find(|position| position.code == original.code)
        } else {
            Some(original.clone())
        };
        let Some(pos) = candidate else { continue };
        match evaluate_and_sell(&pos, risk_context, today, io, cancelled) {
            Ok(Some(result)) => {
                completed
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(result.clone());
                sold.push(result);
            }
            Ok(None) => {}
            Err(error) => warn!("[paper_sell] {} 评估失败: {error}", pos.code),
        }
    }
    Ok(sold)
}

/// 同一已验证的成交视图内按 FIFO 批次归因。跳过期初和无决策买单，不猜测其归属。
pub(crate) fn persist_sell_exit_outcome(
    conn: &mut diesel::SqliteConnection,
    binding: &super::paper_ledger::AccountBinding,
    sale_plan: &str,
    reason: &str,
    today: chrono::NaiveDate,
) -> Result<(), String> {
    use super::paper_ledger::{
        verified_effective_fills_on, EffectiveFillRequest, EffectiveFillScope, EffectiveHistory,
    };
    use diesel::sql_types::BigInt;
    #[derive(QueryableByName)]
    struct Sale {
        #[diesel(sql_type=BigInt)]
        id: i64,
    }
    conn.transaction::<_, Box<dyn std::error::Error>, _>(|conn| {
        let sale = diesel::sql_query(
            "SELECT id FROM paper_trades WHERE plan_id=?1 AND direction='sell' AND status='Filled'",
        )
        .bind::<Text, _>(sale_plan)
        .get_result::<Sale>(conn)?;
        let set = verified_effective_fills_on(
            conn,
            &EffectiveFillRequest {
                scope: EffectiveFillScope::Epoch(binding.clone()),
                history: EffectiveHistory::RestatedLatest,
                as_of: today,
            },
        )?;
        persist_sale_allocations(
            conn,
            sale.id,
            reason,
            &set.receipt().projection_hash,
            &set.sale_allocations(sale.id)?,
        )
    })
    .map_err(|e| e.to_string())
}

fn persist_sale_allocations(
    conn: &mut diesel::SqliteConnection,
    sale_id: i64,
    reason: &str,
    projection: &str,
    allocations: &[super::paper_ledger::SaleAllocation],
) -> Result<(), Box<dyn std::error::Error>> {
    use diesel::sql_types::BigInt;
    #[derive(QueryableByName)]
    struct Link {
        #[diesel(sql_type=Text)]
        plan_id: String,
        #[diesel(sql_type=Text)]
        decision_id: String,
    }
    for lot in allocations {
        let link = diesel::sql_query(
            "SELECT b.plan_id,l.decision_id FROM paper_trades b
                JOIN paper_trade_decision l ON l.plan_id=b.plan_id
                WHERE b.id=?1 AND b.direction='buy' AND b.status='Filled'",
        )
        .bind::<BigInt, _>(lot.buy_id)
        .get_result::<Link>(conn)
        .optional()?;
        let Some(link) = link else {
            warn!("[paper_sell] sale={} unlinked buy={}", sale_id, lot.buy_id);
            continue;
        };
        let entry = lot.basis.cny();
        let price = lot.price.cny();
        let gross = (price / entry - 1.0) * 100.0;
        let fees = lot.fees.cny();
        let exit = decision_outcome::PaperExit {
            decision_id: &link.decision_id,
            lot_ref: &link.plan_id,
            filled_qty: i64::from(lot.qty),
            avg_entry: Some(entry),
            exit_kind: reason,
            exit_price: Some(price),
            exit_at: Some(&lot.sold_at),
            gross_pct: Some(gross),
            net_pct: Some(gross - fees / (entry * f64::from(lot.qty)) * 100.0),
            fees: Some(fees),
            mfe_pct: None,
            mae_pct: None,
            holding_days: Some((lot.sold_on - lot.acquired_on).num_days()),
            opportunity_cost_pct: None,
            observed_fill_price: Some(price),
            modeled_slippage: None,
            cost_model_version: Some("paper_effective_fifo_v1"),
            no_fill_reason: None,
            data_version: Some(projection),
        };
        decision_outcome::record_paper_exit_for_sale(conn, &exit, Some(sale_id))?;
    }
    Ok(())
}

fn evaluate_and_sell(
    pos: &PaperPosition,
    risk_context: PaperRiskContext,
    today: chrono::NaiveDate,
    io: &impl PaperSellReadIo,
    cancelled: &AtomicBool,
) -> Result<Option<PaperSellResult>, String> {
    // Explicit seed may carry same-day, evidence-backed sellability. The ledger
    // authorizes exact T+1 lots under its write lock; this is only a sanity gate.
    if pos.first_buy_date > today {
        return Err(format!(
            "BR-134 sellable inventory invariant violated: code={} first_buy_date={} today={}",
            pos.code, pos.first_buy_date, today
        ));
    }

    // 2. 实时价（BR-218 5s 门；超龄 fail-closed，下 tick 重试）
    if cancelled.load(Ordering::SeqCst) {
        return Ok(None);
    }
    let quote = io.execution_quote(&pos.code).map_err(|error| {
        warn!(
            "[paper_sell] {} 实时价不可用，本 tick 跳过: {error}",
            pos.code
        );
        error
    })?;

    // 3. 日K指标（15min 缓存）
    if cancelled.load(Ordering::SeqCst) {
        return Ok(None);
    }
    let indicators = fetch_indicators(&pos.code, io).map_err(|error| {
        warn!("[paper_sell] {error}，本 tick 跳过");
        error
    })?;

    // 4. 四大铁律判定（BR-134 共用纯函数）
    let buy_notional = pos.avg_buy_price * pos.quantity as f64;
    let sell_notional = quote.price * pos.quantity as f64;
    let net_pct = crate::performance::fee_evidence::net_return_pct_with_allocated_buy_fee(
        buy_notional,
        sell_notional,
        pos.buy_fee_cost,
    )?;
    let eval = SellEvaluation {
        code: &pos.code,
        name: &pos.name,
        buy_price: pos.avg_buy_price,
        buy_date: pos.first_buy_date,
        current_price: quote.price,
        quantity: pos.quantity as u64,
        ma5: indicators.ma5,
        ma20: indicators.ma20,
        ma60: indicators.ma60,
        atr: atr_percent_for_entry(indicators.atr, pos.avg_buy_price),
        boll_macd: Some(&indicators.boll_macd),
        today,
    };
    let Some(reason) = evaluate_sell_rules_with_net_return(&eval, net_pct) else {
        return Ok(None);
    };

    // 5. 当日一票一卖幂等
    if cancelled.load(Ordering::SeqCst) {
        return Ok(None);
    }
    let today_str = today.format("%Y-%m-%d").to_string();
    if io.already_sold(&pos.code, &today_str)? {
        info!("[paper_sell] {} 当日已卖出，跳过", pos.code);
        return Ok(None);
    }

    // 6. 虚拟卖出（跌停/滑点判定 + INSERT paper_trades + order_audit）
    let gross_pct = (quote.price / pos.avg_buy_price - 1.0) * 100.0;
    if cancelled.load(Ordering::SeqCst) {
        return Ok(None);
    }
    let signal = PaperSignal {
        plan_id: format!("paper-sell-{}-{}", pos.code, today_str),
        code: pos.code.clone(),
        name: pos.name.clone(),
        direction: Direction::Sell,
        price: quote.price,
        quantity: pos.quantity as u32,
        // 历史归因与回测以该前缀识别卖出事件；规则正文现登记为 BR-134，
        // 但这里保留存量事件协议，避免同一类卖出被拆成两个信号族。
        // Ledger execution appends account/head/inventory to order_audit basis;
        // keep the existing attribution protocol unchanged in paper_trades.
        virtual_reason: format!("BR-234四大铁律卖出:{reason}"),
        is_limit_up: false,
        is_limit_down: quote.price <= quote.limit_down_price,
        is_suspended: false,
        limit_up_price: Some(quote.limit_up_price),
        limit_down_price: Some(quote.limit_down_price),
        secondary_confirmed: false,
        quote_observed_at: quote.observed_at,
        risk_context,
    };
    if cancelled.load(Ordering::SeqCst) {
        return Ok(None);
    }
    let outcome = io.execute(pos, &signal, &quote, cancelled)?;
    if outcome.result.status != PaperTradeStatus::Filled || !outcome.inserted {
        warn!(
            "[paper_sell] {} 卖出未成交: {:?}",
            pos.code, outcome.result.status
        );
        return Ok(None);
    }
    info!(
        "[paper_sell] {} 虚拟卖出 {}股 @{:.2}，收益率 {:+.2}%（毛 {:+.2}%）（原因: {}）",
        pos.name, pos.quantity, quote.price, net_pct, gross_pct, reason
    );
    let result = PaperSellResult {
        code: pos.code.clone(),
        name: pos.name.clone(),
        quantity: pos.quantity,
        price: quote.price,
        // 评估 #1: 卡片取净值 (return_rate_pct 进入 decision_identity 哈希,
        // 口径变更后同票同日生成新投递决策行 — 评估 §8.1 已核验无冲突).
        return_rate_pct: net_pct,
        reason,
    };
    if let (Some(checkpoint), Some(receipt)) = (&pos.checkpoint, &outcome.terminal_receipt) {
        let saved = io
            .ledger_db()
            .and_then(|db| db.get_conn().map_err(|e| e.to_string()))
            .and_then(|mut conn| {
                persist_sell_exit_outcome(
                    &mut conn,
                    &checkpoint.binding,
                    &receipt.plan_id,
                    &result.reason,
                    today,
                )
            });
        if let Err(error) = saved {
            warn!(
                "[paper_sell][decision_outcome] {} 卖出腿未写 plan={}: {error}",
                pos.code, receipt.plan_id
            );
        }
    }
    Ok(Some(result))
}

// ============================================================================
// 单元测试
// ============================================================================

#[cfg(test)]
#[path = "paper_sell_runtime_tests.rs"]
mod runtime_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::DatabaseManager;

    fn unique_code(_label: &str) -> String {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(850000);
        format!(
            "TEST_CODE_{:06}",
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )
    }

    // 原始成交样本必须在未注资的独立库中重建，不能与其他测试的已绑定账户共享。
    fn test_store() -> (DatabaseManager, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db =
            DatabaseManager::open_isolated_for_test(dir.path().join("TEST_CODE_legacy_sell.db"))
                .unwrap();
        let mut conn = db.get_conn().unwrap();
        diesel::sql_query("PRAGMA application_id=1398035265")
            .execute(&mut conn)
            .unwrap();
        diesel::sql_query("PRAGMA user_version=2")
            .execute(&mut conn)
            .unwrap();
        (db, dir)
    }

    fn date(year: i32, month: u32, day: u32) -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    /// 写入一笔 Filled buy（TEST_CODE_ 前缀保证测试隔离）。
    fn insert_buy(db: &DatabaseManager, code: &str, name: &str, price: f64, qty: i64, ts: &str) {
        let mut conn = db.get_conn().unwrap();
        diesel::sql_query(
            "INSERT OR IGNORE INTO paper_trades \
             (plan_id, code, name, direction, price, quantity, status, fill_price, \
              virtual_reason, account_mode, data_mode, ts) \
             VALUES (?, ?, ?, 'buy', ?, ?, 'Filled', ?, \
                     'test-fixture', 'Normal', 'Full', ?)",
        )
        .bind::<diesel::sql_types::Text, _>(format!("test-buy-{code}-{ts}"))
        .bind::<diesel::sql_types::Text, _>(code)
        .bind::<diesel::sql_types::Text, _>(name)
        .bind::<diesel::sql_types::Double, _>(price)
        .bind::<diesel::sql_types::BigInt, _>(qty)
        .bind::<diesel::sql_types::Double, _>(price)
        .bind::<diesel::sql_types::Text, _>(ts)
        .execute(&mut conn)
        .unwrap();
    }

    fn insert_sell(db: &DatabaseManager, code: &str, price: f64, qty: i64, ts: &str) {
        let mut conn = db.get_conn().unwrap();
        diesel::sql_query(
            "INSERT OR IGNORE INTO paper_trades \
             (plan_id, code, name, direction, price, quantity, status, fill_price, \
              virtual_reason, account_mode, data_mode, ts) \
             VALUES (?, ?, 'TEST', 'sell', ?, ?, 'Filled', ?, \
                     'test-fixture', 'Normal', 'Full', ?)",
        )
        .bind::<diesel::sql_types::Text, _>(format!("test-sell-{code}-{ts}"))
        .bind::<diesel::sql_types::Text, _>(code)
        .bind::<diesel::sql_types::Double, _>(price)
        .bind::<diesel::sql_types::BigInt, _>(qty)
        .bind::<diesel::sql_types::Double, _>(price)
        .bind::<diesel::sql_types::Text, _>(ts)
        .execute(&mut conn)
        .unwrap();
    }

    fn insert_fill(
        db: &DatabaseManager,
        code: &str,
        name: &str,
        direction: &str,
        signal_price: f64,
        fill_price: Option<f64>,
        quantity: i64,
        occurred_at: &str,
    ) {
        let mut conn = db.get_conn().unwrap();
        diesel::sql_query(
            "INSERT INTO paper_trades
             (plan_id, code, name, direction, price, quantity, status, fill_price,
              virtual_reason, account_mode, data_mode, ts)
             VALUES (?, ?, ?, ?, ?, ?, 'Filled', ?,
                     'TEST_REASON', 'Normal', 'Full', ?)",
        )
        .bind::<diesel::sql_types::Text, _>(format!(
            "TEST_CODE_PAPER_SELL_FILL_{}",
            chrono::Utc::now()
                .timestamp_nanos_opt()
                .expect("test timestamp")
        ))
        .bind::<diesel::sql_types::Text, _>(code)
        .bind::<diesel::sql_types::Text, _>(name)
        .bind::<diesel::sql_types::Text, _>(direction)
        .bind::<diesel::sql_types::Double, _>(signal_price)
        .bind::<diesel::sql_types::BigInt, _>(quantity)
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Double>, _>(fill_price)
        .bind::<diesel::sql_types::Text, _>(occurred_at)
        .execute(&mut conn)
        .unwrap();
    }

    fn inventory_failure_audit_count(db: &DatabaseManager, code: &str) -> i64 {
        let mut conn = db.get_conn().unwrap();
        diesel::sql_query(
            "SELECT COUNT(*) AS n FROM paper_inventory_failure_audit
             WHERE instr(source_facts_json, ?) > 0",
        )
        .bind::<diesel::sql_types::Text, _>(code)
        .get_result::<CountRow>(&mut conn)
        .expect("count BR-249 audit rows")
        .n
    }

    fn order_audit_count(db: &DatabaseManager, code: &str) -> i64 {
        let mut conn = db.get_conn().unwrap();
        diesel::sql_query("SELECT COUNT(*) AS n FROM order_audit WHERE code = ?")
            .bind::<diesel::sql_types::Text, _>(code)
            .get_result::<CountRow>(&mut conn)
            .expect("count order audit rows")
            .n
    }

    #[test]
    #[serial_test::serial]
    fn aggregate_uses_fill_price_instead_of_signal_price() {
        let code = unique_code("FILL_PRICE");
        let (db, _dir) = test_store();
        insert_fill(
            &db,
            &code,
            "测试成交价",
            "buy",
            99.0,
            Some(10.0),
            100,
            "2026-08-03 10:00:00",
        );

        let positions =
            aggregate_open_positions_at(&db, chrono::Local::now().date_naive()).unwrap();
        let position = positions.iter().find(|item| item.code == code).unwrap();

        assert_eq!(position.avg_buy_price, 10.0);
    }

    #[test]
    #[serial_test::serial]
    fn aggregate_computes_fifo_remaining_cost_and_first_sellable_date() {
        let code = unique_code("FIFO_REMAINING");
        let (db, _dir) = test_store();
        insert_buy(&db, &code, "测试甲", 10.0, 200, "2026-08-03 10:00:00");
        insert_buy(&db, &code, "测试甲", 12.0, 100, "2026-08-05 10:00:00");
        insert_sell(&db, &code, 11.0, 100, "2026-08-06 10:00:00");

        let positions = aggregate_open_positions_at(&db, date(2026, 8, 7)).unwrap();
        let pos = positions
            .iter()
            .find(|p| p.code == code)
            .expect("持仓应存在");
        // FIFO 卖出最老的 100 股后，剩余为 100@10 + 100@12。
        assert_eq!(pos.quantity, 200);
        assert_eq!(pos.avg_buy_price, 11.0);
        assert!((pos.buy_fee_cost - 7.5).abs() < 1e-9);
        assert_eq!(
            pos.first_buy_date,
            chrono::NaiveDate::from_ymd_opt(2026, 8, 3).unwrap()
        );
    }

    #[test]
    #[serial_test::serial]
    fn aggregate_drops_fully_sold_positions() {
        let code = unique_code("FULLY_SOLD");
        let (db, _dir) = test_store();
        insert_buy(&db, &code, "测试乙", 10.0, 100, "2026-08-03 10:00:00");
        insert_sell(&db, &code, 11.0, 100, "2026-08-06 10:00:00");
        let positions = aggregate_open_positions_at(&db, date(2026, 8, 7)).unwrap();
        assert!(!positions.iter().any(|p| p.code == code));
    }

    #[test]
    #[serial_test::serial]
    fn already_sold_today_returns_true_after_sell() {
        let sold_code = unique_code("SOLD_TODAY");
        let untouched_code = unique_code("NOT_SOLD_TODAY");
        let (db, _dir) = test_store();
        insert_sell(&db, &sold_code, 11.0, 100, "2026-08-06 10:00:00");
        assert!(already_sold_today(&db, &sold_code, "2026-08-06").unwrap());
        assert!(!already_sold_today(&db, &sold_code, "2026-08-07").unwrap());
        assert!(!already_sold_today(&db, &untouched_code, "2026-08-06").unwrap());
    }

    #[test]
    #[serial_test::serial]
    fn mixed_position_exposes_only_overnight_quantity_and_cost() {
        let code = unique_code("MIXED");
        let (db, _dir) = test_store();
        insert_fill(
            &db,
            &code,
            "混合持仓",
            "buy",
            10.0,
            Some(10.0),
            200,
            "2026-08-03 10:00:00",
        );
        insert_fill(
            &db,
            &code,
            "混合持仓",
            "buy",
            12.0,
            Some(12.0),
            100,
            "2026-08-05 10:00:00",
        );

        let positions = aggregate_open_positions_at(&db, date(2026, 8, 5)).unwrap();
        let position = positions.iter().find(|item| item.code == code).unwrap();

        assert_eq!(position.quantity, 200);
        assert_eq!(position.avg_buy_price, 10.0);
        assert!((position.buy_fee_cost - 5.0).abs() < 1e-9);
        assert_eq!(position.first_buy_date, date(2026, 8, 3));
    }

    #[test]
    #[serial_test::serial]
    fn same_day_only_position_is_not_a_sell_candidate() {
        let code = unique_code("LOCKED_ONLY");
        let (db, _dir) = test_store();
        insert_fill(
            &db,
            &code,
            "当日锁定",
            "buy",
            12.0,
            Some(12.0),
            100,
            "2026-08-05 10:00:00",
        );

        let positions = aggregate_open_positions_at(&db, date(2026, 8, 5)).unwrap();

        assert!(!positions.iter().any(|item| item.code == code));
    }

    #[test]
    #[serial_test::serial]
    fn aggregate_rejects_missing_fill_price_for_the_whole_batch() {
        let code = unique_code("MISSING_FILL");
        let (db, _dir) = test_store();
        insert_fill(
            &db,
            &code,
            "缺成交价",
            "buy",
            10.0,
            None,
            100,
            "2026-08-03 10:00:00",
        );

        let first_error = aggregate_open_positions_at(&db, date(2026, 8, 5))
            .expect_err("Filled 缺成交价必须整批失败");
        let replay_error = aggregate_open_positions_at(&db, date(2026, 8, 5))
            .expect_err("同一坏事实重放仍必须失败");

        assert!(
            first_error.contains("Filled") && first_error.contains("incomplete terminal facts"),
            "{first_error}"
        );
        assert!(
            first_error.contains("BR-249 audit_id=")
                && first_error.contains("disposition=appended"),
            "{first_error}"
        );
        assert!(
            replay_error.contains("disposition=existing"),
            "{replay_error}"
        );
        assert_eq!(inventory_failure_audit_count(&db, &code), 1);
    }

    #[test]
    #[serial_test::serial]
    fn aggregate_persists_t1_failure_before_any_order_attempt() {
        let code = unique_code("T1_AUDIT");
        let (db, _dir) = test_store();
        insert_fill(
            &db,
            &code,
            "T+1审计",
            "buy",
            10.0,
            Some(10.0),
            100,
            "2026-08-05 01:31:00",
        );
        insert_fill(
            &db,
            &code,
            "T+1审计",
            "sell",
            10.2,
            Some(10.2),
            100,
            "2026-08-05 06:31:00",
        );
        let order_attempts_before = order_audit_count(&db, &code);

        let error = aggregate_open_positions_at(&db, date(2026, 8, 12))
            .expect_err("同日卖出必须在订单前失败并审计");

        assert!(error.contains("T+1"), "{error}");
        assert!(error.contains("BR-249 audit_id="), "{error}");
        assert_eq!(inventory_failure_audit_count(&db, &code), 1);
        assert_eq!(order_audit_count(&db, &code), order_attempts_before);
    }

    #[test]
    #[serial_test::serial]
    fn aggregate_rejects_sqlite_time_modifiers_and_partial_times() {
        for (label, raw_timestamp) in [("SQLITE_NOW", "now"), ("TIME_ONLY", "12:34")] {
            let code = unique_code(label);
            let (db, _dir) = test_store();
            insert_fill(
                &db,
                &code,
                "非法成交时间",
                "buy",
                10.0,
                Some(10.0),
                100,
                raw_timestamp,
            );

            let error = aggregate_open_positions_at(&db, date(2099, 1, 1))
                .expect_err("raw paper fill timestamp must be complete and immutable");

            assert!(
                error.contains("timestamp invalid") && error.contains("BR-249 audit_id="),
                "{raw_timestamp}: {error}"
            );
        }
    }

    #[test]
    fn atr14_computes_window_mean() {
        let bars: Vec<KlineData> = (0..15)
            .map(|_| KlineData {
                date: chrono::NaiveDate::from_ymd_opt(2026, 8, 1).unwrap(),
                open: 10.0,
                high: 11.0,
                low: 9.0,
                close: 10.0,
                volume: 1000.0,
                amount: 10000.0,
                pct_chg: 0.0,
                intraday_price: None,
                settled: true,
                pe_ratio: None,
                pb_ratio: None,
                turnover_rate: None,
                market_cap: None,
                circulating_cap: None,
                eps: None,
                roe: None,
                revenue_yoy: None,
                net_profit_yoy: None,
                gross_margin: None,
                net_margin: None,
                sharpe_ratio: None,
                financials_history: None,
                valuation_history: None,
                consensus: None,
                industry: None,
                is_limit_up: false,
                is_limit_down: false,
                is_suspended: false,
                adjust: crate::data_provider::AdjustType::None,
            })
            .collect();
        // 每根 TR = max(2, |11-10|, |9-10|) = 2.0，14 根均值 = 2.0
        assert_eq!(atr14(&bars), Some(2.0));
        let short: Vec<KlineData> = bars[..5].to_vec();
        assert_eq!(atr14(&short), None);
    }

    #[test]
    fn atr14_includes_overnight_gap_in_true_range() {
        let mut bars: Vec<KlineData> = (0..15)
            .map(|index| KlineData {
                date: chrono::NaiveDate::from_ymd_opt(2026, 8, 1).unwrap()
                    + chrono::Duration::days(index as i64),
                open: 10.0,
                high: 11.0,
                low: 9.0,
                close: 10.0,
                volume: 1000.0,
                amount: 10000.0,
                pct_chg: 0.0,
                intraday_price: None,
                settled: true,
                pe_ratio: None,
                pb_ratio: None,
                turnover_rate: None,
                market_cap: None,
                circulating_cap: None,
                eps: None,
                roe: None,
                revenue_yoy: None,
                net_profit_yoy: None,
                gross_margin: None,
                net_margin: None,
                sharpe_ratio: None,
                financials_history: None,
                valuation_history: None,
                consensus: None,
                industry: None,
                is_limit_up: false,
                is_limit_down: false,
                is_suspended: false,
                adjust: crate::data_provider::AdjustType::None,
            })
            .collect();
        // 倒数第二根收 12（高于次日 high 11），次日 high-low 仅 1.2，
        // 但向下跳空到 9.8 距前收 12 为 2.2 → 真实 TR=2.2；
        // 旧口径（只用 high-low）会得 1.2，均值 1.943 而不是 2.014。
        bars[13].close = 12.0;
        bars[14].high = 11.0;
        bars[14].low = 9.8;
        bars[14].close = 10.0;
        bars.reverse(); // 降序：最新在前
        let atr = atr14(&bars).expect("15 根降序日线必须可算 ATR14");
        let expected = (2.2 + 13.0 * 2.0) / 14.0;
        assert!(
            (atr - expected).abs() < 1e-9,
            "atr={atr} expected={expected}"
        );
    }

    #[test]
    fn paper_sell_atr_percent_preserves_stop_threshold_across_price_levels() {
        for entry_price in [10.0, 100.0] {
            let atr = atr_percent_for_entry(Some(entry_price * 0.01), entry_price);
            assert_eq!(atr, Some(1.0));
            for (relative_price, triggers) in [(0.985, false), (0.975, true)] {
                let evaluation = SellEvaluation {
                    code: "TEST_CODE_ATR_UNITS",
                    name: "fixture",
                    buy_price: entry_price,
                    buy_date: date(2026, 10, 9),
                    current_price: entry_price * relative_price,
                    quantity: 100,
                    ma5: None,
                    ma20: None,
                    ma60: None,
                    atr,
                    boll_macd: None,
                    today: date(2026, 10, 12),
                };
                let result = evaluate_sell_rules_with_net_return(
                    &evaluation,
                    (relative_price - 1.0) * 100.0,
                );
                assert_eq!(
                    result.is_some(),
                    triggers,
                    "entry={entry_price} relative={relative_price}"
                );
                if let Some(reason) = result {
                    assert!(reason.starts_with("ATR动态止损"));
                }
            }
        }
        assert_eq!(atr_percent_for_entry(Some(1.0), 0.0), None);
        assert_eq!(atr_percent_for_entry(Some(f64::NAN), 10.0), None);
    }

    #[test]
    fn paper_intraday_session_uses_shanghai_continuous_hours() {
        for (timestamp, open) in [
            ("2026-09-30T01:29:59Z", false),
            ("2026-09-30T01:30:00Z", true),
            ("2026-09-30T03:29:59Z", true),
            ("2026-09-30T03:30:00Z", false),
            ("2026-09-30T04:59:59Z", false),
            ("2026-09-30T05:00:00Z", true),
            ("2026-09-30T06:59:59Z", true),
            ("2026-09-30T07:00:00Z", false),
            ("2026-09-19T02:00:00Z", false),
            ("2027-01-04T02:00:00Z", false),
        ] {
            let instant = chrono::DateTime::parse_from_rfc3339(timestamp)
                .unwrap()
                .with_timezone(&chrono::Utc);
            assert_eq!(intraday_session_open_at(instant), open, "{timestamp}");
        }
    }

    #[test]
    fn paper_intraday_scans_skip_exchange_holidays() {
        let holiday = chrono::DateTime::parse_from_rfc3339("2026-10-02T10:00:00+08:00")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert!(!intraday_session_open_at(holiday));
    }
}
