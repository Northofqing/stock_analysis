//! 入场价格的触发与失效（批 1.4 / 1.5，2026-10-23）。
//!
//! ## 两件事
//!
//! 1. **触发确认（1.4，Q5=昨日最高价）**：`entry_proposed` 的票，现价 ≥ 昨日最高价
//!    且当日涨幅 < 6% → 记 `ticket_event(kind='entry_triggered')` + `candidate_trigger_selection`，
//!    并推一条「突破确认」。1 票/日只推一次（`(trigger_date, code)` 主键天然幂等）。
//! 2. **价格失效（1.5）**：跌破放弃价记 entry_invalidated，仅提醒今日已推计划里的候选。
//!    情绪型满 1 个、趋势型满 3 个交易日未触发，盘后静默记 entry_expired。
//!    开启提案回收时回到 observing，淘汰仍归 ticket_eviction。
//!
//! ## 为什么缓存
//!
//! 扫描每 30 秒一轮，每轮都对每只票重算 `buy_zone`（含日线聚合）会把主库读爆。
//! 每日 09:26 / 13:01 预热一次内存 `HashMap`，扫描只比价。
//! 预热失败（日线缺失）的票不参与 —— 没有放弃价就没有失效判据，不编造（BR-222）。
//!
//! ## 边界
//!
//! - 实时行情合同**没有量比字段**（2026-08-31 注释），所以不加量能条件；
//! - 无分钟线，触发后的走势无法回测，上线后按方案观察两周；
//! - 「所属板块退出 top10」这一条失效条件**没有实现**：`board_member` 只覆盖采集成功的板块，
//!   「表里没有」≠「不属于」，用它作废价格会误杀；明日计划已有 C 规则做同样的过滤。

use std::collections::{HashMap, HashSet};

use diesel::prelude::*;
use diesel::sql_types::{BigInt, Double, Nullable, Text};

use crate::data_gateway::grpc_source;
use crate::data_gateway::RealtimeMarketQuote;
use crate::database::{ticket_lifecycle, ticket_paper_intent, DatabaseManager};
use crate::monitor::buy_zone;
use crate::monitor::ticket_decision::{
    self, Decision, DecisionContext, EntryMode, EntryPolicy, EvidenceGrade, ProposalStatus,
    QuoteView, SourceStatus,
};
use crate::monitor::ticket_regime::{self, Regime};

/// 触发确认的涨幅上限：涨幅超过它说明已经拉到高位，突破买点没有意义。
const MAX_TRIGGER_CHANGE_PCT: f64 = 6.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriggerPolicyMode {
    Legacy,
    Shadow,
    New,
}

/// 提案失效/到期后是否把票放回 observing，让下一轮能重新提案。
/// 默认 shadow，只记“将回收”，不改 stage；`TICKET_PROPOSAL_REOPEN=on` 才生效。
fn proposal_reopen_enabled() -> bool {
    matches!(
        std::env::var("TICKET_PROPOSAL_REOPEN").as_deref(),
        Ok("on") | Ok("1")
    )
}

fn trigger_policy_mode() -> TriggerPolicyMode {
    match std::env::var("TICKET_ENTRY_POLICY")
        .unwrap_or_else(|_| "legacy".to_owned())
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "new" => TriggerPolicyMode::New,
        "shadow" => TriggerPolicyMode::Shadow,
        _ => TriggerPolicyMode::Legacy,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitAction {
    /// 现价站上昨日最高价
    Triggered,
    /// 现价跌破放弃价
    Invalidated,
}

impl HitAction {
    pub fn as_str(self) -> &'static str {
        match self {
            HitAction::Triggered => "triggered",
            HitAction::Invalidated => "invalidated",
        }
    }
}

/// 一只票的盘中判据（预热得到，不随扫描变化）。
#[derive(Debug, Clone)]
pub struct TriggerTarget {
    pub ticket_id: i64,
    pub code: String,
    pub name: String,
    pub prev_high: f64,
    pub entry_low: f64,
    pub entry_high: f64,
    pub abandon: Option<f64>,
    pub regime: Regime,
    /// `None` = 旧提案还没有 context；只允许 legacy 路径使用。
    pub context: Option<DecisionContext>,
}

impl TriggerTarget {
    pub fn entry_mode(&self) -> EntryMode {
        self.context
            .as_ref()
            .map(|context| context.entry_mode)
            .unwrap_or(EntryMode::Unknown)
    }

    /// 突破位按**触发日昨高**（Q5），不用提案时的快照。
    pub fn trigger_level(&self) -> Option<f64> {
        Some(self.prev_high)
    }

    pub fn decision_id(&self) -> Option<&str> {
        self.context
            .as_ref()
            .map(|context| context.decision_id.as_str())
            .filter(|decision_id| !decision_id.is_empty())
    }

    pub fn source_health(&self) -> &[SourceStatus] {
        self.context
            .as_ref()
            .map(|context| context.source_health.as_slice())
            .unwrap_or(&[])
    }

    pub fn evidence_grade(&self) -> EvidenceGrade {
        self.context
            .as_ref()
            .map(|context| context.evidence_grade)
            .unwrap_or(EvidenceGrade::L1)
    }
}

#[derive(Debug, Default)]
pub struct TriggerCache {
    pub as_of: String,
    pub targets: Vec<TriggerTarget>,
    /// 预热时被跳过的票（无日线 / 无买点），只用于日志计数
    pub skipped: Vec<String>,
}

impl TriggerCache {
    /// 当日有没有可看的票（没有就不必拉行情）。
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    pub fn codes(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        self.targets
            .iter()
            .filter_map(|item| {
                let code = item.code.trim();
                if code.is_empty() || !seen.insert(code.to_owned()) {
                    None
                } else {
                    Some(code.to_owned())
                }
            })
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct TriggerHit {
    pub ticket_id: i64,
    pub code: String,
    pub name: String,
    pub price: f64,
    pub change_pct: f64,
    pub prev_high: f64,
    pub entry_low: f64,
    pub entry_high: f64,
    pub abandon: Option<f64>,
    pub regime: Regime,
    pub action: HitAction,
    pub decision_id: Option<String>,
    pub entry_mode: EntryMode,
    pub trigger_level: Option<f64>,
}

impl TriggerHit {
    /// 只在记账成功后核验计划。重新入池的同代码股票不继承上一次的提醒资格。
    pub fn should_notify(
        &self,
        root: &std::path::Path,
        day: chrono::NaiveDate,
    ) -> Result<bool, String> {
        if self.action == HitAction::Triggered {
            return Ok(true);
        }
        let previous = crate::calendar::prev_trading_day(day);
        let Some(plan) = super::plan_tracking::sent_plan(root, previous)? else {
            return Ok(false);
        };
        Ok(plan.execution_day == day.to_string()
            && plan
                .picks
                .iter()
                .any(|p| p.ticket_id == self.ticket_id && p.code == self.code))
    }

    pub fn basis(&self) -> String {
        match self.action {
            HitAction::Triggered => match self.entry_mode {
                EntryMode::Pullback => {
                    // 只有价格真落在区间内才叫「进入参考区间」。legacy 判据是
                    // 站上昨高，可能远高于区间上沿；照抄 entry_mode 会把追高说成回踩成交。
                    if self.price >= self.entry_low && self.price <= self.entry_high {
                        format!(
                            "进入{}（现价 {:.2}，{:+.2}%）",
                            self.range_label(),
                            self.price,
                            self.change_pct
                        )
                    } else if self.price > self.entry_high {
                        if self.zero_width() {
                            format!(
                                "高于触发位 {:.2}（现价 {:.2}，{:+.2}%）；{}",
                                self.entry_low,
                                self.price,
                                self.change_pct,
                                self.range_label()
                            )
                        } else {
                            format!(
                                "高于参考区间上沿 {:.2}（现价 {:.2}，{:+.2}%）；{}",
                                self.entry_high,
                                self.price,
                                self.change_pct,
                                self.range_label()
                            )
                        }
                    } else if self.zero_width() {
                        format!(
                            "低于触发位 {:.2}（现价 {:.2}，{:+.2}%）；{}",
                            self.entry_low,
                            self.price,
                            self.change_pct,
                            self.range_label()
                        )
                    } else {
                        format!(
                            "低于参考区间下沿 {:.2}（现价 {:.2}，{:+.2}%）；{}",
                            self.entry_low,
                            self.price,
                            self.change_pct,
                            self.range_label()
                        )
                    }
                }
                EntryMode::Breakout => self.trigger_level.map_or_else(
                    || {
                        format!(
                            "突破昨高 {:.2}（现价 {:.2}，{:+.2}%）；{}",
                            self.prev_high,
                            self.price,
                            self.change_pct,
                            self.range_label()
                        )
                    },
                    |level| {
                        format!(
                            "站上触发位 {level:.2}（现价 {:.2}，{:+.2}%）；{}",
                            self.price,
                            self.change_pct,
                            self.range_label()
                        )
                    },
                ),
                EntryMode::AuctionReference | EntryMode::Unknown => format!(
                    "突破昨高 {:.2}（现价 {:.2}，{:+.2}%）；{}",
                    self.prev_high,
                    self.price,
                    self.change_pct,
                    self.range_label()
                ),
            },
            HitAction::Invalidated => format!(
                "跌破放弃价 {:.2}（现价 {:.2}）",
                self.abandon.unwrap_or(0.0),
                self.price
            ),
        }
    }

    fn zero_width(&self) -> bool {
        (self.entry_high - self.entry_low).abs() < 0.005
    }

    /// 突破按触发日前高判断。提案区间收窄成单价时也不能叫第二个触发位。
    fn range_label(&self) -> String {
        if !self.zero_width() {
            return format!("参考区间 {:.2}-{:.2}", self.entry_low, self.entry_high);
        }
        let label = match self.entry_mode {
            EntryMode::Pullback => "触发位",
            _ => "提案参考价",
        };
        format!("{label} {:.2}", self.entry_low)
    }

    pub fn render(&self) -> String {
        self.render_with(None)
    }

    /// 7.3：盘中触发正文可附一行日线指标（只读展示，不参与触发判定）。
    pub fn render_with(&self, daily_note: Option<&str>) -> String {
        let head = match self.action {
            HitAction::Triggered => "⚡ 突破确认",
            HitAction::Invalidated => "⚠ 价格失效",
        };
        // 名称缺失时调用方回退成代码；不要把同一个代码打印两遍。
        let code = self.code.trim();
        let name = self.name.trim();
        let label = if name.is_empty() || name == code {
            code.to_owned()
        } else {
            format!("{code} {name}")
        };
        // 触发只代表价格触及参考区间，不是成交，也不是自动买入指令（6.10）。
        let suffix = match self.action {
            HitAction::Triggered => "｜未核验成交，非自动买入",
            HitAction::Invalidated => "｜本次入场参考作废，持仓风险另行提醒",
        };
        let mut out = format!(
            "{head} {label} 现价 {:.2}（{:+.2}%）— {}｜{}{suffix}",
            self.price,
            self.change_pct,
            self.regime.label(),
            self.basis()
        );
        if let Some(note) = daily_note.filter(|note| !note.is_empty()) {
            out.push_str(&format!("\n  指标: {note}"));
        }
        out
    }
}

fn prev_high_before(
    conn: &mut SqliteConnection,
    code: &str,
    as_of: &str,
) -> Result<Option<f64>, String> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = Nullable<Double>)]
        high: Option<f64>,
    }
    let row = diesel::sql_query(
        "SELECT high FROM stock_daily \
          WHERE code = ?1 AND date < ?2 AND high IS NOT NULL \
          ORDER BY date DESC LIMIT 1",
    )
    .bind::<Text, _>(code)
    .bind::<Text, _>(as_of)
    .get_result::<Row>(conn)
    .optional()
    .map_err(|error| format!("昨高查询失败 ({code}): {error}"))?;
    Ok(row.and_then(|row| row.high))
}

/// 最近一次入场参考之后是否已经关闭（失效/到期/被新提案取代）。
///
/// `entry_invalidated` 只作废这一次价格窗口，不淘汰票；旧实现把它当成
/// 纯日志：warm 仍把票放进缓存，价格回升后还能再触发，expiry 也会每天重复写。
/// 新 proposal 事件会把窗口重新打开，所以比较的是「最近一次 proposal」。
fn invalidated_after_latest_proposal(
    conn: &mut SqliteConnection,
    ticket_id: i64,
) -> Result<bool, String> {
    // 同一天回收旧提案并重新提案时，两个 event_at 都可能只有日期。
    // 复用按 event_at、id 排序的投影，确保最后写入的提案能重新打开窗口。
    Ok(matches!(
        ticket_decision::latest_proposal_status(conn, ticket_id)?,
        Some(ProposalStatus::Invalidated | ProposalStatus::Expired | ProposalStatus::Superseded)
    ))
}

/// Shadow 模式下给旧 proposal 做只读重建：只用于比较，不写库、不参与 new 模式。
fn legacy_shadow_context(
    ticket_id: i64,
    code: &str,
    source: &str,
    as_of: &str,
    regime: Regime,
    prev_high: f64,
    zone: &buy_zone::BuyZone,
) -> DecisionContext {
    let mut context = DecisionContext::new(
        ticket_id,
        code,
        as_of,
        source,
        regime.as_str(),
        ticket_decision::entry_mode_for(regime, zone.trend, source),
    );
    context.price_low = zone.entry_low;
    context.price_high = zone.entry_high;
    context.trigger_level = Some(prev_high);
    context.prev_high = Some(prev_high);
    context.abandon = zone.abandon;
    context.confirmation = "price_only".to_owned();
    context.valid_from = Some(as_of.to_owned());
    context.missing_fields.push("volume_ratio".to_owned());
    context.missing_fields.push("legacy_backfill".to_owned());
    context.seal();
    // 这是 shadow 比较用的临时 context，没有写入 ticket_decision；
    // 清空 decision_id，避免 record() 去更新一条不存在的决策行。
    context.decision_id.clear();
    context
}

/// 从 `entry_proposed` 事件摘要解析提案区间：
/// `"22.00-23.00｜回踩 ma10｜放弃 20.00"` → `(22.0, 23.0)`。
/// 只接受正数且 high >= low；解析失败返回 None，不猜。
fn parse_proposed_range(summary: &str) -> Option<(f64, f64)> {
    let first = summary.split('｜').next()?.trim();
    let (low, high) = first.split_once('-')?;
    let low: f64 = low.trim().parse().ok()?;
    let high: f64 = high.trim().parse().ok()?;
    (low > 0.0 && high >= low).then_some((low, high))
}

fn latest_proposed_range(
    conn: &mut SqliteConnection,
    ticket_id: i64,
) -> Result<Option<(f64, f64)>, String> {
    #[derive(QueryableByName)]
    struct SummaryRow {
        #[diesel(sql_type = Nullable<Text>)]
        summary: Option<String>,
    }
    let row: Option<SummaryRow> = diesel::sql_query(
        "SELECT summary FROM ticket_event \
         WHERE ticket_id = ?1 AND event_kind = 'entry_proposed' \
         ORDER BY event_at DESC, id DESC LIMIT 1",
    )
    .bind::<BigInt, _>(ticket_id)
    .get_result::<SummaryRow>(conn)
    .optional()
    .map_err(|error| format!("entry_proposed 摘要查询失败: {error}"))?;
    Ok(row
        .and_then(|row| row.summary)
        .as_deref()
        .and_then(parse_proposed_range))
}

/// 预热当日判据：`entry_proposed` 的票 → 昨高 + buy_zone 区间 + 分型。
pub fn warm(db: &DatabaseManager, as_of: &str) -> Result<TriggerCache, String> {
    chrono::NaiveDate::parse_from_str(as_of, "%Y-%m-%d")
        .map_err(|error| format!("as_of 非法 ({as_of}): {error}"))?;

    #[derive(QueryableByName)]
    struct TicketRow {
        #[diesel(sql_type = BigInt)]
        id: i64,
        #[diesel(sql_type = Text)]
        code: String,
        #[diesel(sql_type = Text)]
        source: String,
    }

    let mut conn = db.get_conn().map_err(|error| error.to_string())?;
    let mut tickets: Vec<TicketRow> = diesel::sql_query(
        "SELECT id, code, source FROM ticket_lifecycle \
          WHERE close_date IS NULL AND stage = 'entry_proposed' \
          ORDER BY code, open_date DESC, id DESC",
    )
    .load(&mut conn)
    .map_err(|error| format!("entry_proposed 票查询失败: {error}"))?;

    // 2026-11-11 A 方案读路径：状态投影先 shadow，再按开关过滤。
    // `TICKET_STATE_FILTER=on` 时，已有终态提案事件的票不再进入触发缓存；
    // 默认 shadow 只记日志，不改变触发集合。
    #[derive(QueryableByName)]
    struct StateRow {
        #[diesel(sql_type = Text)]
        code: String,
        #[diesel(sql_type = Nullable<Text>)]
        proposal_status: Option<String>,
    }
    let state_filter = matches!(
        std::env::var("TICKET_STATE_FILTER").as_deref(),
        Ok("on") | Ok("1")
    );
    if let Ok(states) = diesel::sql_query(
        "SELECT code, proposal_status FROM ticket_state_v1 \
         WHERE close_date IS NULL AND stage = 'entry_proposed'",
    )
    .load::<StateRow>(&mut conn)
    {
        let blocked: HashSet<String> = states
            .iter()
            .filter(|row| {
                matches!(
                    row.proposal_status.as_deref(),
                    Some("triggered" | "invalidated" | "expired" | "superseded")
                )
            })
            .map(|row| row.code.clone())
            .collect();
        let open = states
            .iter()
            .filter(|row| row.proposal_status.as_deref() == Some("open"))
            .count();
        let sample = blocked
            .iter()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .join(",");
        log::info!(
            "[触发确认][state-v1] mode={} stage_targets={} open={} blocked={} sample={}",
            if state_filter { "on" } else { "shadow" },
            tickets.len(),
            open,
            blocked.len(),
            sample
        );
        if state_filter {
            let before = tickets.len();
            tickets.retain(|ticket| !blocked.contains(ticket.code.trim()));
            log::info!(
                "[触发确认][state-v1] filtered {} -> {}",
                before,
                tickets.len()
            );
        }
    } else {
        log::debug!("[触发确认][state-v1] 视图不可用，跳过状态过滤");
    }

    let mut cache = TriggerCache {
        as_of: as_of.to_string(),
        ..Default::default()
    };
    let mut seen_codes = HashSet::new();
    let policy_mode = trigger_policy_mode();
    let mut missing_context = 0_usize;
    log::info!("[触发确认] policy_mode={policy_mode:?}");

    for ticket in tickets {
        let code = ticket.code.trim().to_owned();
        if code.is_empty() || !seen_codes.insert(code.clone()) {
            cache.skipped.push(format!("{} 重复/空活跃票", ticket.code));
            continue;
        }
        if invalidated_after_latest_proposal(&mut conn, ticket.id)? {
            cache.skipped.push(format!("{code} 已有失效价格窗口"));
            continue;
        }
        let Some(prev_high) = prev_high_before(&mut conn, &code, as_of)? else {
            cache.skipped.push(format!("{code} 无昨高"));
            continue;
        };
        let zone = match buy_zone::compute(&mut conn, &code, as_of) {
            Ok(Some(zone)) => zone,
            Ok(None) => {
                cache.skipped.push(format!("{code} 无日线"));
                continue;
            }
            Err(error) => {
                cache.skipped.push(format!("{code} 买点失败: {error}"));
                continue;
            }
        };
        let (entry_low, entry_high) = match (zone.entry_low, zone.entry_high) {
            (Some(low), Some(high)) if low > 0.0 && high >= low => (low, high),
            _ => match latest_proposed_range(&mut conn, ticket.id)? {
                Some((low, high)) => {
                    log::debug!(
                        "[触发确认] {code} 当日 buy_zone 无区间，回退提案原文区间 {low:.2}-{high:.2}"
                    );
                    (low, high)
                }
                None => {
                    cache.skipped.push(format!("{code} 无入场区间"));
                    continue;
                }
            },
        };
        let regime =
            match ticket_regime::resolve(&mut conn, ticket.id, &code, &ticket.source, as_of) {
                Ok(decision) => decision.regime,
                Err(error) => {
                    cache.skipped.push(format!("{code} 分型失败: {error}"));
                    continue;
                }
            };
        let loaded_context = if policy_mode == TriggerPolicyMode::Legacy {
            None
        } else {
            match ticket_decision::latest_open_proposal(&mut conn, ticket.id) {
                Ok(context) => context,
                Err(error) => {
                    cache
                        .skipped
                        .push(format!("{code} decision context 查询失败: {error}"));
                    None
                }
            }
        };
        let context = match loaded_context {
            Some(context) => Some(context),
            None if policy_mode == TriggerPolicyMode::Shadow => Some(legacy_shadow_context(
                ticket.id,
                &code,
                &ticket.source,
                as_of,
                regime,
                prev_high,
                &zone,
            )),
            None => None,
        };
        if context.is_none() && policy_mode == TriggerPolicyMode::New {
            // 2026-11-16: 存量 58/74 只没有 decision context，直接跳过会让它们
            // 整体停止触发确认。new 模式对无 context 的票回退旧判据（evaluate 内
            // 显式记录），这里只统计，不剔除目标。
            missing_context += 1;
        }
        let (target_entry_low, target_entry_high, target_abandon) = match &context {
            Some(context) => (
                context.price_low.unwrap_or(entry_low),
                context.price_high.unwrap_or(entry_high),
                context.abandon.or(zone.abandon),
            ),
            None => (entry_low, entry_high, zone.abandon),
        };
        cache.targets.push(TriggerTarget {
            ticket_id: ticket.id,
            name: zone.name.clone().unwrap_or_else(|| code.clone()),
            code,
            prev_high,
            entry_low: target_entry_low,
            entry_high: target_entry_high,
            abandon: target_abandon,
            regime,
            context,
        });
    }

    if missing_context > 0 {
        log::info!(
            "[触发确认][new-fallback] {missing_context} 只无 decision context，回退旧判据（覆盖不降）"
        );
    }
    Ok(cache)
}

/// 旧触发判据。保留为 legacy 开关的回归基线，不再作为默认新逻辑。
fn judge_legacy(target: &TriggerTarget, price: f64, change_pct: f64) -> Option<HitAction> {
    if price <= 0.0 {
        return None;
    }
    if let Some(abandon) = target.abandon {
        if price < abandon {
            return Some(HitAction::Invalidated);
        }
    }
    if price >= target.prev_high && change_pct < MAX_TRIGGER_CHANGE_PCT {
        return Some(HitAction::Triggered);
    }
    None
}

/// 旧测试和 legacy 路径使用的名字。
fn judge(target: &TriggerTarget, price: f64, change_pct: f64) -> Option<HitAction> {
    judge_legacy(target, price, change_pct)
}

/// 新策略结果 + 原因；没有 context 时返回 NoDecision 原因，不猜。
fn judge_policy(
    target: &TriggerTarget,
    price: f64,
    change_pct: f64,
) -> (Option<HitAction>, &'static str) {
    let Some(context) = target.context.as_ref() else {
        return (None, "legacy_context_missing");
    };
    let outcome = EntryPolicy::evaluate_with_trigger_level(
        context,
        QuoteView { price, change_pct },
        Some(target.prev_high),
    );
    let action = match outcome.decision {
        Decision::Triggered => Some(HitAction::Triggered),
        Decision::Invalidated => Some(HitAction::Invalidated),
        Decision::Expired | Decision::NoDecision => None,
    };
    (action, outcome.reason)
}

/// 拉一次行情并判定。行情不可用时返回错误（调用方记 warn、下一轮再试）。
pub async fn evaluate(cache: &TriggerCache) -> Result<Vec<TriggerHit>, String> {
    if cache.is_empty() {
        return Ok(Vec::new());
    }
    let policy_mode = trigger_policy_mode();
    let codes = cache.codes();
    let bridge = grpc_source::bridge_for("RealtimeQuotes").map_err(|error| error.to_string())?;
    let result = bridge.realtime_quotes_with_isolation(&codes).await;
    if let Some(reason) = result.last_failure {
        log::warn!(
            "[触发确认] 行情子批失败 last_reason={reason} 隔离={} 请求={}",
            result.isolated.len(),
            result.requests
        );
        if result.quotes.is_empty() {
            return Err(format!("行情拉取失败: {reason}"));
        }
    }
    let quotes = result.quotes;
    let by_code: HashMap<&str, &RealtimeMarketQuote> = quotes
        .iter()
        .map(|quote| (quote.code.as_str(), quote))
        .collect();

    let mut hits = Vec::new();
    for target in &cache.targets {
        let Some(quote) = by_code.get(target.code.as_str()) else {
            continue;
        };
        let legacy = judge_legacy(target, quote.price, quote.change_percent);
        let (policy_action, policy_reason) =
            judge_policy(target, quote.price, quote.change_percent);
        let action = match policy_mode {
            TriggerPolicyMode::Legacy => legacy,
            TriggerPolicyMode::Shadow => {
                if legacy != policy_action {
                    log::info!(
                        "[触发确认][shadow] code={} policy={:?} old={:?} new={:?} reason={} mode={} price={:.2} change={:.2}",
                        target.code,
                        policy_mode,
                        legacy,
                        policy_action,
                        policy_reason,
                        target.entry_mode().as_str(),
                        quote.price,
                        quote.change_percent
                    );
                }
                legacy
            }
            TriggerPolicyMode::New => {
                if target.context.is_some() {
                    policy_action
                } else {
                    log::debug!(
                        "[触发确认][new-fallback] code={} legacy_context_missing, 用旧判据",
                        target.code
                    );
                    legacy
                }
            }
        };
        let Some(action) = action else {
            continue;
        };
        hits.push(TriggerHit {
            ticket_id: target.ticket_id,
            code: target.code.clone(),
            name: target.name.clone(),
            price: quote.price,
            change_pct: quote.change_percent,
            prev_high: target.prev_high,
            entry_low: target.entry_low,
            entry_high: target.entry_high,
            abandon: target.abandon,
            regime: target.regime,
            action,
            decision_id: target.decision_id().map(str::to_owned),
            entry_mode: target.entry_mode(),
            trigger_level: target.trigger_level(),
        });
    }
    Ok(hits)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordOutcome {
    /// 本次真的写入了，随后按通知规则判断。
    Recorded,
    /// 当日已经记过（不推送）
    Duplicate,
    /// 预热后已经转持仓、关闭或结束提案，旧判据不再适用。
    Inactive,
}

type RecordTxError = Box<dyn std::error::Error>;

/// 某票当日是否已经记录过入场触发。事件是唯一事实，不能拿候选表的
/// 精确 basis 做幂等键 —— 现价每轮变化会让同一票重复追加事件。
fn entry_triggered_exists(
    conn: &mut SqliteConnection,
    ticket_id: i64,
    as_of: &str,
) -> Result<bool, String> {
    #[derive(QueryableByName)]
    struct CountRow {
        #[diesel(sql_type = BigInt)]
        n: i64,
    }
    let row: CountRow = diesel::sql_query(
        "SELECT COUNT(*) AS n FROM ticket_event \
         WHERE ticket_id = ?1 AND event_kind = 'entry_triggered' AND date(event_at) = date(?2)",
    )
    .bind::<BigInt, _>(ticket_id)
    .bind::<Text, _>(as_of)
    .get_result(conn)
    .map_err(|error| format!("entry_triggered 去重查询失败: {error}"))?;
    Ok(row.n > 0)
}

/// 6.3：盘中触发的决策证据包。best-effort，失败只告警，不影响触发记账。
fn write_trigger_evidence(
    conn: &mut SqliteConnection,
    as_of: &str,
    hit: &TriggerHit,
    filings: Option<&crate::monitor::ticket_evidence_bundle::Filings>,
) {
    use crate::monitor::ticket_evidence_bundle as evidence;

    let business_date = as_of.get(..10).unwrap_or(as_of).to_owned();
    let streak_src =
        crate::monitor::market_regime::streak_with_source_on(conn, &business_date, &hit.code);
    let phase_src = crate::monitor::market_regime::phase_with_source_on(conn, &business_date);

    let (positions, position_error) = match crate::portfolio::load_positions() {
        Ok(positions) => (
            positions
                .into_iter()
                .map(|position| {
                    (
                        position.code.clone(),
                        (position.shares, position.cost_price),
                    )
                })
                .collect::<std::collections::HashMap<_, _>>(),
            None,
        ),
        Err(error) => (std::collections::HashMap::new(), Some(error)),
    };
    let (portfolio, mut missing) = match &position_error {
        Some(_) => (
            evidence::Portfolio {
                position_quantity: None,
                cost_price: None,
                market_value: None,
                weight_pct: None,
                source: "read_failed".to_owned(),
            },
            vec!["position_snapshot".to_owned()],
        ),
        None => match positions.get(&hit.code) {
            Some((shares, cost)) => (
                evidence::Portfolio {
                    position_quantity: Some(*shares),
                    cost_price: Some(*cost),
                    market_value: None,
                    weight_pct: None,
                    source: "user_confirmed_snapshot".to_owned(),
                },
                Vec::new(),
            ),
            None => (
                evidence::Portfolio {
                    position_quantity: None,
                    cost_price: None,
                    market_value: None,
                    weight_pct: None,
                    source: "user_confirmed_snapshot".to_owned(),
                },
                Vec::new(),
            ),
        },
    };
    missing.extend([
        "auction_price".to_owned(),
        "raw_auction_depth".to_owned(),
        "limit_pool_batch_id".to_owned(),
        "official_filing".to_owned(),
        "independent_financial_source".to_owned(),
        "financial_statements".to_owned(),
    ]);
    if filings.is_some_and(|value| value.status == "ok") {
        missing.retain(|field| field != "official_filing");
    }
    if streak_src.is_none() {
        missing.push("streak".to_owned());
    }
    if phase_src.is_none() {
        missing.push("phase".to_owned());
    }
    let bundle = evidence::EvidenceBundle {
        schema_version: evidence::SCHEMA_VERSION.to_owned(),
        business_date: business_date.clone(),
        code: hit.code.clone(),
        name: hit.name.clone(),
        ticket_id: hit.ticket_id,
        captured_at: as_of.to_owned(),
        level: "L1".to_owned(),
        selection: evidence::Selection {
            source: "intraday_trigger".to_owned(),
            concept: None,
            limit_pool_batch_id: None,
            streak_raw: None,
            recommend_price_raw: None,
            news: Vec::new(),
        },
        pricing: evidence::Pricing {
            auction_batch_id: None,
            auction_source_at: None,
            auction_price: None,
            auction_pct: Some(hit.change_pct),
            tier: None,
            quoted_price: Some(hit.price),
            streak: streak_src.as_ref().map(|(value, _)| *value),
            streak_source_date: streak_src.as_ref().map(|(_, date)| date.clone()),
            phase: phase_src.as_ref().map(|(value, _)| value.code().to_owned()),
            phase_source_date: phase_src.as_ref().map(|(_, date)| date.clone()),
            prev_high: Some(hit.prev_high),
            entry_low: Some(hit.entry_low),
            entry_high: Some(hit.entry_high),
            trigger_level: hit.trigger_level,
            decision_id: hit.decision_id.clone(),
            risk_note: None,
            pre3_gain: None,
            fillability: None,
            fillability_note: None,
        },
        portfolio,
        fundamentals: evidence::Fundamentals {
            status: "unavailable".to_owned(),
            reason: Some("financial_statements_not_fetched".to_owned()),
            report_period: None,
            announced_on: None,
            batch_id: None,
            kinds: Vec::new(),
        },
        filings: filings.cloned().unwrap_or_else(|| evidence::Filings {
            status: "not_fetched".to_owned(),
            items: Vec::new(),
            reason: Some("intraday_sync_path".to_owned()),
        }),
        holding: None,
        missing,
    };
    if let Err(error) = evidence::write_bundle(std::path::Path::new("."), conn, &bundle, 3) {
        log::warn!("[证据包] 盘中触发 {} 写入失败: {error}", hit.code);
    }
    if let Some(filings) = filings {
        for item in &filings.items {
            let summary = format!("公告：{}｜{}｜{}", item.title, item.published_at, item.url);
            match ticket_lifecycle::event_exists_same_day(
                conn,
                hit.ticket_id,
                "filing",
                as_of,
                &summary,
            ) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    log::warn!("[证据包] 盘中触发 {} 公告查重失败: {error}", hit.code);
                    continue;
                }
            }
            if let Err(error) = ticket_lifecycle::append_event(
                conn,
                hit.ticket_id,
                as_of,
                "filing",
                Some("OfficialFiling"),
                Some(&item.announcement_id),
                Some(&summary),
            ) {
                log::warn!("[证据包] 盘中触发 {} 公告事件写入失败: {error}", hit.code);
            }
        }
    }
}

/// 同一写事务内确认活跃提案并写入触发、候选和可执行意图。
fn record_trigger_on(
    conn: &mut SqliteConnection,
    hit: &TriggerHit,
    as_of: &str,
) -> Result<RecordOutcome, String> {
    conn.immediate_transaction::<_, RecordTxError, _>(|conn| {
        if entry_triggered_exists(conn, hit.ticket_id, as_of)? {
            return Ok(RecordOutcome::Duplicate);
        }
        let active = ticket_lifecycle::find_active_ticket(conn, &hit.code)?;
        if !active.is_some_and(|row| row.id == hit.ticket_id && row.stage == "entry_proposed") {
            return Err(format!("inactive ticket {}", hit.ticket_id).into());
        }
        let basis = hit.basis();
        ticket_lifecycle::append_event(
            conn,
            hit.ticket_id,
            as_of,
            "entry_triggered",
            None,
            hit.decision_id.as_deref(),
            Some(&basis),
        )?;
        DatabaseManager::record_candidate_trigger_on(conn, as_of, &hit.code, &hit.name, &basis)?;
        if let Some(id) = hit.decision_id.as_deref() {
            let context = ticket_decision::load_context_by_id(conn, id)?
                .ok_or_else(|| format!("missing decision {id}"))?;
            if context.ticket_id != hit.ticket_id
                || context.code != hit.code
                || context.as_of.as_str() > as_of
                || context
                    .valid_from
                    .as_deref()
                    .is_some_and(|start| start > as_of)
                || context
                    .valid_until
                    .as_deref()
                    .is_some_and(|end| end < as_of)
                || !ticket_decision::update_proposal_status(conn, id, ProposalStatus::Triggered)?
            {
                return Err(format!("stale or mismatched decision {id}").into());
            }
            if context.output_kind == ticket_decision::OutputKind::ExecutablePrice {
                if !ticket_decision::executable_output_allowed(&context) {
                    return Err(format!("invalid executable decision {id}").into());
                }
                let intent = ticket_paper_intent::TicketPaperIntent {
                    decision_id: id.to_owned(),
                    ticket_id: hit.ticket_id,
                    code: hit.code.clone(),
                    name: hit.name.clone(),
                    qty: context.qty.ok_or("missing qty")?,
                    limit_price: paper_limit_price(hit, &context),
                    valid_until: context.valid_until,
                };
                if !ticket_paper_intent::insert_pending(conn, &intent)? {
                    return Err(format!("intent exists before trigger {id}").into());
                }
            }
        }
        Ok(RecordOutcome::Recorded)
    })
    .map_err(|error| error.to_string())
}

/// 模拟盘 intent 的限价（2026-12-17）：执行取价在触发后 30–60 秒，锁死触发价 = 要求价格一分不涨。
/// 按入场模式分开：
/// - Pullback：区间上沿 price_high（回踩区间内都允许成交；缺区间退回触发价）
/// - Breakout / AuctionReference：触发价上浮 0.5% 容忍
/// - Unknown：原样，不猜
///
/// 结果一律向下压到 0.01 元 tick 网格（账本价格权威：`micros % 10000 == 0`）。
/// 2026-12-18：breakout 27.35×1.005=27.48675 被拒 "not on tick grid 10000"，intent 卡 submitted。
const ENTRY_LIMIT_TOLERANCE: f64 = 0.005;

fn paper_limit_price(hit: &TriggerHit, context: &DecisionContext) -> f64 {
    let raw = match context.entry_mode {
        EntryMode::Pullback => context.price_high.unwrap_or(hit.price),
        EntryMode::Breakout | EntryMode::AuctionReference => {
            hit.price * (1.0 + ENTRY_LIMIT_TOLERANCE)
        }
        EntryMode::Unknown => hit.price,
    };
    floor_to_cent_tick(raw)
}

fn floor_to_cent_tick(price: f64) -> f64 {
    ((price * 100.0) + 1e-6).floor() / 100.0
}

/// 把一次命中写进库。同日同票同动作只记一次。
pub fn record(
    db: &DatabaseManager,
    as_of: &str,
    hit: &TriggerHit,
    filings: Option<&crate::monitor::ticket_evidence_bundle::Filings>,
) -> Result<RecordOutcome, String> {
    let mut conn = db.get_conn().map_err(|error| error.to_string())?;
    match hit.action {
        HitAction::Triggered => {
            let result = record_trigger_on(&mut conn, hit, as_of)?;
            if result == RecordOutcome::Recorded {
                write_trigger_evidence(&mut conn, as_of, hit, filings);
            }
            Ok(result)
        }
        HitAction::Invalidated => {
            // 摘要不带现价：现价每轮变，带进去等于永远判不出重复。
            let summary = format!("价格失效：跌破放弃价 {:.2}", hit.abandon.unwrap_or(0.0));
            if ticket_lifecycle::event_exists_same_day(
                &mut conn,
                hit.ticket_id,
                "entry_invalidated",
                as_of,
                &summary,
            )? {
                return Ok(RecordOutcome::Duplicate);
            }
            conn.immediate_transaction::<_, RecordTxError, _>(|conn| {
                let active = ticket_lifecycle::ticket_state(conn, hit.ticket_id)?;
                if !active.is_some_and(|row| {
                    row.code == hit.code
                        && row.close_date.is_none()
                        && row.stage == "entry_proposed"
                        && matches!(row.proposal_status.as_deref(), None | Some("open"))
                }) {
                    return Ok(RecordOutcome::Inactive);
                }
                ticket_lifecycle::append_event(
                    conn,
                    hit.ticket_id,
                    as_of,
                    "entry_invalidated",
                    None,
                    hit.decision_id.as_deref(),
                    Some(&summary),
                )?;
                if let Some(decision_id) = hit.decision_id.as_deref() {
                    let changed = ticket_decision::update_proposal_status(
                        conn,
                        decision_id,
                        ProposalStatus::Invalidated,
                    )?;
                    if !changed {
                        return Err(format!(
                            "entry_invalidated 回滚，决策缺失或已结束: {decision_id}"
                        )
                        .into());
                    }
                }
                if proposal_reopen_enabled() {
                    let changed = ticket_lifecycle::set_stage(conn, hit.ticket_id, "observing")?;
                    if changed > 0 {
                        ticket_lifecycle::append_event(
                            conn,
                            hit.ticket_id,
                            as_of,
                            "proposal_reopened",
                            None,
                            hit.decision_id.as_deref(),
                            Some("价格失效，回到观察池等待下一次提案"),
                        )?;
                    }
                } else {
                    log::info!(
                        "[提案回收] shadow 将把 {} 从 entry_proposed 回 observing（原因：价格失效）",
                        hit.code
                    );
                }
                Ok(RecordOutcome::Recorded)
            })
            .map_err(|error| error.to_string())
        }
    }
}

#[derive(Debug, Default)]
pub struct ExpiryReport {
    pub scanned: usize,
    pub invalidated: Vec<(String, String)>,
    pub errors: Vec<String>,
}

impl ExpiryReport {
    pub fn log(&self) {
        log::info!(
            "[价格失效] 时效检查 scanned={} invalidated={} errors={}",
            self.scanned,
            self.invalidated.len(),
            self.errors.len()
        );
        for (code, reason) in &self.invalidated {
            log::info!("[价格失效] {code} {reason}");
        }
        for error in &self.errors {
            log::warn!("[价格失效] {error}");
        }
    }
}

/// 盘后回收和明日计划共用同一截止点。提案当日不计，收盘当日计入，
/// 交易日历独立于 stock_daily 的导入进度。
pub(super) fn expiry_reason(
    conn: &mut SqliteConnection,
    ticket_id: i64,
    code: &str,
    source: &str,
    proposed_at: &str,
    as_of: &str,
) -> Result<Option<String>, String> {
    let proposed = proposed_at
        .get(..10)
        .unwrap_or(proposed_at)
        .parse::<chrono::NaiveDate>()
        .map_err(|e| format!("提案日期无效 {proposed_at}: {e}"))?;
    let through = as_of
        .parse::<chrono::NaiveDate>()
        .map_err(|e| format!("检查日期无效 {as_of}: {e}"))?;
    if proposed > through {
        return Err(format!("提案日期 {proposed} 晚于检查日 {as_of}"));
    }
    let elapsed = proposed
        .iter_days()
        .skip(1)
        .take_while(|day| *day <= through)
        .filter(|day| crate::calendar::is_trading_day(*day))
        .count();
    if elapsed == 0 {
        return Ok(None);
    }
    let regime = ticket_regime::resolve(conn, ticket_id, code, source, as_of)?.regime;
    let limit = regime.proposal_trading_days();
    Ok((elapsed >= limit).then(|| {
        format!(
            "{}入场参考 {proposed} 起已 {elapsed} 个交易日未触发（上限 {limit}）",
            regime.label()
        )
    }))
}

pub fn invalidate_expired(db: &DatabaseManager, as_of: &str) -> Result<ExpiryReport, String> {
    #[derive(QueryableByName)]
    struct TicketRow {
        #[diesel(sql_type = BigInt)]
        id: i64,
        #[diesel(sql_type = Text)]
        code: String,
        #[diesel(sql_type = Text)]
        source: String,
    }
    #[derive(QueryableByName)]
    struct EventRow {
        #[diesel(sql_type = Nullable<Text>)]
        event_at: Option<String>,
    }

    let mut conn = db.get_conn().map_err(|error| error.to_string())?;
    let tickets: Vec<TicketRow> = diesel::sql_query(
        "SELECT id, code, source FROM ticket_lifecycle \
          WHERE close_date IS NULL AND stage = 'entry_proposed' ORDER BY code",
    )
    .load(&mut conn)
    .map_err(|error| format!("entry_proposed 票查询失败: {error}"))?;

    let mut report = ExpiryReport {
        scanned: tickets.len(),
        ..Default::default()
    };

    for ticket in tickets {
        // 最近一次给出入场参考的日期。
        let proposed_at: Option<String> = diesel::sql_query(
            "SELECT event_at FROM ticket_event \
              WHERE ticket_id = ? AND event_kind = 'entry_proposed' \
              ORDER BY event_at DESC, id DESC LIMIT 1",
        )
        .bind::<BigInt, _>(ticket.id)
        .get_result::<EventRow>(&mut conn)
        .optional()
        .map_err(|error| format!("entry_proposed 事件查询失败: {error}"))?
        .and_then(|row| row.event_at);
        let Some(proposed_at) = proposed_at else {
            continue;
        };
        match ticket_decision::latest_proposal_status(&mut conn, ticket.id) {
            Ok(Some(ProposalStatus::Open)) | Ok(None) => {}
            Ok(Some(_)) => continue, // 已触发/失效/到期/被取代，不重复写
            Err(error) => {
                report
                    .errors
                    .push(format!("{} 状态投影失败: {error}", ticket.code));
                continue;
            }
        }
        let reason = match expiry_reason(
            &mut conn,
            ticket.id,
            &ticket.code,
            &ticket.source,
            &proposed_at,
            as_of,
        ) {
            Ok(Some(reason)) => reason,
            Ok(None) => continue,
            Err(error) => {
                report.errors.push(format!("{} {error}", ticket.code));
                continue;
            }
        };
        // 同日重跑（重启补跑）不重复记。到期是独立事件，不能再伪装成
        // entry_invalidated；旧历史事件保留不动。
        match ticket_lifecycle::event_exists_same_day(
            &mut conn,
            ticket.id,
            "entry_expired",
            as_of,
            &reason,
        ) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => {
                report.errors.push(format!("{} {error}", ticket.code));
                continue;
            }
        }
        let decision_id = match ticket_decision::latest_open_proposal(&mut conn, ticket.id) {
            Ok(Some(context)) => Some(context.decision_id),
            Ok(None) => None,
            Err(error) => {
                report
                    .errors
                    .push(format!("{} 提案上下文查询失败: {error}", ticket.code));
                continue;
            }
        };
        let result = conn.transaction::<(), RecordTxError, _>(|conn| {
            ticket_lifecycle::append_event(
                conn,
                ticket.id,
                as_of,
                "entry_expired",
                None,
                decision_id.as_deref(),
                Some(&reason),
            )?;
            if let Some(decision_id) = decision_id.as_deref() {
                let changed = ticket_decision::update_proposal_status(
                    conn,
                    decision_id,
                    ProposalStatus::Expired,
                )?;
                if !changed {
                    return Err(
                        format!("entry_expired 回滚，决策缺失或已结束: {decision_id}").into(),
                    );
                }
            }
            if proposal_reopen_enabled() {
                let changed = ticket_lifecycle::set_stage(conn, ticket.id, "observing")?;
                if changed > 0 {
                    ticket_lifecycle::append_event(
                        conn,
                        ticket.id,
                        as_of,
                        "proposal_reopened",
                        None,
                        decision_id.as_deref(),
                        Some("提案到期，回到观察池等待下一次提案"),
                    )?;
                }
            } else {
                log::info!(
                    "[提案回收] shadow 将把 {} 从 entry_proposed 回 observing（原因：提案到期）",
                    ticket.code
                );
            }
            Ok(())
        });
        match result {
            Ok(()) => report.invalidated.push((ticket.code.clone(), reason)),
            Err(error) => report
                .errors
                .push(format!("{} 记到期事件失败: {error}", ticket.code)),
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(prev_high: f64, abandon: Option<f64>) -> TriggerTarget {
        TriggerTarget {
            ticket_id: 1,
            code: "002696".to_string(),
            name: "测试".to_string(),
            prev_high,
            entry_low: 10.0,
            entry_high: 10.5,
            abandon,
            regime: Regime::Emotion,
            context: None,
        }
    }

    fn quote(price: f64, change: f64) -> (f64, f64) {
        (price, change)
    }

    fn policy_target(mode: EntryMode, prev_high: f64) -> TriggerTarget {
        let mut base = target(prev_high, Some(9.0));
        let mut context =
            DecisionContext::new(1, "002696", "2026-10-27", "board_rotation", "trend", mode);
        context.price_low = Some(10.0);
        context.price_high = Some(10.5);
        context.trigger_level = Some(10.8);
        context.abandon = Some(9.0);
        context.seal();
        base.context = Some(context);
        base
    }

    #[test]
    fn pullback_policy_uses_range_not_prev_high() {
        let target = policy_target(EntryMode::Pullback, 11.0);
        let (price, change) = quote(10.2, 3.0);
        assert_eq!(judge_legacy(&target, price, change), None);
        assert_eq!(
            judge_policy(&target, price, change).0,
            Some(HitAction::Triggered)
        );
    }

    #[test]
    fn breakout_policy_uses_prevailing_prev_high() {
        let target = policy_target(EntryMode::Breakout, 11.0);
        // 提案 context 的 trigger_level 是 10.8，但触发日昨高 11.0：
        // 10.9 不算突破（旧逻辑会误触发）。
        let (price, change) = quote(10.9, 3.0);
        assert_eq!(judge_policy(&target, price, change).0, None);
        let (price, change) = quote(11.2, 3.0);
        assert_eq!(
            judge_policy(&target, price, change).0,
            Some(HitAction::Triggered)
        );
    }

    #[test]
    fn policy_without_context_is_no_decision() {
        let target = target(10.3, Some(9.0));
        let outcome = judge_policy(&target, 11.0, 3.0);
        assert_eq!(outcome.0, None);
        assert_eq!(outcome.1, "legacy_context_missing");
    }

    #[test]
    fn shadow_synthetic_context_does_not_claim_a_decision_row() {
        let mut context = DecisionContext::new(
            1,
            "002696",
            "2026-10-27",
            "board_rotation",
            "trend",
            EntryMode::Breakout,
        );
        context.seal();
        context.decision_id.clear();
        let mut target = target(10.3, Some(9.0));
        target.context = Some(context);
        assert!(target.decision_id().is_none());
        assert_eq!(target.entry_mode(), EntryMode::Breakout);
    }

    #[test]
    fn breaks_prev_high_triggers_but_high_change_is_skipped() {
        let t = target(10.30, Some(9.00));
        let (price, change) = quote(10.35, 3.0);
        assert_eq!(judge(&t, price, change), Some(HitAction::Triggered));
        // 涨幅过大不追（Q2 回测：高开 >6% 是唯一死亡区）
        let (price, change) = quote(10.35, 7.5);
        assert_eq!(judge(&t, price, change), None);
    }

    #[test]
    fn below_abandon_invalidates_before_trigger() {
        let t = target(10.30, Some(9.00));
        let (price, change) = quote(8.90, -5.0);
        assert_eq!(judge(&t, price, change), Some(HitAction::Invalidated));
    }

    #[test]
    fn missing_abandon_never_invalidates() {
        let t = target(10.30, None);
        let (price, change) = quote(8.00, -9.0);
        assert_eq!(judge(&t, price, change), None);
    }

    #[test]
    fn paper_limit_price_follows_entry_mode() {
        let mut ctx = DecisionContext::new(
            1,
            "002696",
            "2026-12-17",
            "board_rotation",
            "trend",
            EntryMode::Pullback,
        );
        ctx.price_low = Some(17.44);
        ctx.price_high = Some(17.79);
        ctx.seal();
        let mut hit = TriggerHit {
            ticket_id: 1,
            code: "002696".to_string(),
            name: "测试".to_string(),
            price: 17.52,
            change_pct: 1.0,
            prev_high: 17.5,
            entry_low: 17.44,
            entry_high: 17.79,
            abandon: Some(16.0),
            regime: Regime::Emotion,
            action: HitAction::Triggered,
            decision_id: None,
            entry_mode: EntryMode::Pullback,
            trigger_level: None,
        };
        // pullback：走区间上沿，不是触发价
        assert_eq!(paper_limit_price(&hit, &ctx), 17.79);
        // breakout / auction：触发价上浮 0.5%，再向下压到 0.01 tick（30.32×1.005=30.4716 → 30.47）
        ctx.entry_mode = EntryMode::Breakout;
        hit.price = 30.32;
        assert_eq!(paper_limit_price(&hit, &ctx), 30.47);
        ctx.entry_mode = EntryMode::AuctionReference;
        assert_eq!(paper_limit_price(&hit, &ctx), 30.47);
        // unknown：原样
        ctx.entry_mode = EntryMode::Unknown;
        assert_eq!(paper_limit_price(&hit, &ctx), hit.price);
    }

    #[test]
    fn paper_limit_price_lands_on_cent_tick_grid() {
        // 2026-12-18 事故：605589 breakout 触发价 27.35 → 27.35×1.005=27.48675，
        // 账本价格权威拒收 "price 27486750 is not on tick grid 10000"，intent 卡 submitted。
        let mut ctx = DecisionContext::new(
            1,
            "605589",
            "2026-12-18",
            "board_rotation",
            "trend",
            EntryMode::Breakout,
        );
        ctx.seal();
        let hit = TriggerHit {
            ticket_id: 1,
            code: "605589".to_string(),
            name: "圣泉集团".to_string(),
            price: 27.35,
            change_pct: 3.0,
            prev_high: 27.0,
            entry_low: 27.0,
            entry_high: 27.35,
            abandon: Some(25.0),
            regime: Regime::Emotion,
            action: HitAction::Triggered,
            decision_id: None,
            entry_mode: EntryMode::Breakout,
            trigger_level: Some(27.0),
        };
        let limit = paper_limit_price(&hit, &ctx);
        assert_eq!(limit, 27.48, "必须向下压到 0.01 元 tick 网格");
        assert!((limit * 100.0 - (limit * 100.0).round()).abs() < 1e-9);
        assert!(limit <= 27.35 * (1.0 + ENTRY_LIMIT_TOLERANCE) + 1e-12);
    }

    #[test]
    fn zero_width_range_renders_trigger_not_degenerate() {
        // 2026-12-08 审计回归：entry_low==entry_high 不应渲染「参考区间 11.34-11.34」。
        let hit = TriggerHit {
            ticket_id: 1,
            code: "000729".to_string(),
            name: "燕京啤酒".to_string(),
            price: 12.56,
            change_pct: 1.29,
            prev_high: 12.48,
            entry_low: 11.34,
            entry_high: 11.34,
            abandon: Some(10.65),
            regime: Regime::Emotion,
            action: HitAction::Triggered,
            decision_id: None,
            entry_mode: EntryMode::Breakout,
            trigger_level: Some(12.48),
        };
        let b = hit.basis();
        assert!(b.contains("站上触发位 12.48"));
        assert!(b.contains("提案参考价 11.34"));
        assert_eq!(b.matches("触发位 ").count(), 1);
        assert!(!b.contains("11.34-11.34"), "不应有退化区间: {b}");

        let mut pullback = hit.clone();
        pullback.entry_mode = EntryMode::Pullback;
        pullback.trigger_level = None;
        let b = pullback.basis();
        assert!(b.contains("高于触发位 11.34"), "零宽前缀也应写触发位: {b}");
        assert!(!b.contains("高于参考区间上沿"), "零宽不应再说参考区间: {b}");
    }

    fn sample_hit() -> TriggerHit {
        TriggerHit {
            ticket_id: 1,
            code: "002696".to_string(),
            name: "测试".to_string(),
            price: 10.4,
            change_pct: 3.2,
            prev_high: 10.3,
            entry_low: 10.0,
            entry_high: 10.5,
            abandon: Some(9.0),
            regime: Regime::Emotion,
            action: HitAction::Triggered,
            decision_id: None,
            entry_mode: EntryMode::Unknown,
            trigger_level: None,
        }
    }

    #[test]
    fn invalidation_only_notifies_exact_sent_pick_on_execution_day() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let day = "2026-12-21".parse().unwrap();
        let mut hit = TriggerHit {
            action: HitAction::Invalidated,
            price: 8.95,
            change_pct: -3.0,
            ..sample_hit()
        };
        assert!(!hit.should_notify(root, day).unwrap());
        assert!(hit.render().contains("跌破放弃价 9.00"));
        assert!(hit.render().contains("本次入场参考作废"));
        fs::create_dir(root.join("buy_zone_archive")).unwrap();
        fs::create_dir(root.join("buy_zone_pushed")).unwrap();
        let archive = root.join("buy_zone_archive/2026-12-18.json");
        let mut plan = serde_json::json!({
            "as_of": "2026-12-18", "execution_day": "2026-12-21", "text": "test",
            "picks": [{"code": "002696", "ticket_id": 1, "close": 10.0, "evidence": {}}]
        });
        fs::write(&archive, plan.to_string()).unwrap();
        assert!(!hit.should_notify(root, day).unwrap());
        fs::write(root.join("buy_zone_pushed/2026-12-18"), "4").unwrap();
        assert!(hit.should_notify(root, day).unwrap());
        for other in ["2026-12-19", "2026-12-22"] {
            assert!(!hit.should_notify(root, other.parse().unwrap()).unwrap());
        }
        hit.ticket_id = 2;
        assert!(!hit.should_notify(root, day).unwrap());
        hit.ticket_id = 1;
        hit.code = "600620".into();
        assert!(!hit.should_notify(root, day).unwrap());
        plan["execution_day"] = "2026-12-22".into();
        fs::write(&archive, plan.to_string()).unwrap();
        assert!(hit.should_notify(root, day).is_err());
        fs::write(&archive, "{").unwrap();
        assert!(hit.should_notify(root, day).is_err());
        assert!(sample_hit().should_notify(root, day).unwrap());
    }

    #[test]
    fn expiry_and_intraday_recording_do_not_depend_on_alerts_or_daily_import() {
        use diesel::connection::SimpleConnection;
        let dir = tempfile::tempdir().unwrap();
        let db = DatabaseManager::open_isolated_for_test(dir.path().join("TEST_CODE_expiry.db"))
            .unwrap();
        let mut conn = db.get_conn().unwrap();
        ticket_lifecycle::create_schema(&mut conn).unwrap();
        conn.batch_execute(
            "INSERT INTO ticket_lifecycle(id,code,source,open_date,stage) VALUES
             (1,'002696','test','2026-12-21','entry_proposed'),
             (2,'600002','test','2026-12-17','entry_proposed'),
             (3,'600003','test','2026-12-21','entry_proposed'),
             (4,'600004','test','2026-12-17','holding');
             INSERT INTO ticket_event(ticket_id,event_at,event_kind)
             SELECT id,open_date,'entry_proposed' FROM ticket_lifecycle;
             INSERT INTO ticket_event(ticket_id,event_at,event_kind,summary)
             SELECT id,open_date,'regime',CASE WHEN id=2 THEN 'trend' ELSE 'emotion' END
             FROM ticket_lifecycle;",
        )
        .unwrap();
        drop(conn);
        let day = "2026-12-22";
        let hit = TriggerHit {
            action: HitAction::Invalidated,
            price: 8.95,
            ..sample_hit()
        };
        assert_eq!(
            record(&db, day, &hit, None).unwrap(),
            RecordOutcome::Recorded
        );
        assert!(!hit.should_notify(dir.path(), day.parse().unwrap()).unwrap());
        assert_eq!(
            record(&db, day, &hit, None).unwrap(),
            RecordOutcome::Duplicate
        );
        let held = TriggerHit {
            ticket_id: 4,
            code: "600004".into(),
            ..hit
        };
        assert_eq!(
            record(&db, day, &held, None).unwrap(),
            RecordOutcome::Inactive
        );
        let report = invalidate_expired(&db, day).unwrap();
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(report.invalidated.len(), 2);
        assert!(report.invalidated[0].1.contains("已 3 个交易日"));
        assert!(report.invalidated[1].1.contains("已 1 个交易日"));
        let replay = invalidate_expired(&db, day).unwrap();
        assert!(replay.invalidated.is_empty() && replay.errors.is_empty());
        let mut conn = db.get_conn().unwrap();
        for (id, status) in [
            (1, "invalidated"),
            (2, "expired"),
            (3, "expired"),
            (4, "open"),
        ] {
            let row = ticket_lifecycle::ticket_state(&mut conn, id)
                .unwrap()
                .unwrap();
            assert_eq!(row.proposal_status.as_deref(), Some(status));
            let stage = if id == 4 {
                "holding"
            } else if proposal_reopen_enabled() {
                "observing"
            } else {
                "entry_proposed"
            };
            assert_eq!(row.stage, stage);
        }
    }

    #[test]
    fn hit_render_carries_action_and_regime() {
        let hit = sample_hit();
        let text = hit.render();
        assert!(text.contains("突破确认"));
        assert!(text.contains("情绪型"));
        assert!(text.contains("002696"));
        // 6.10：触发不是成交，正文必须带参考语义。
        assert!(text.contains("未核验成交，非自动买入"));

        // 7.3：日线只读追加，只允许量价描述，不改变触发判定。
        let with_note = hit.render_with(Some("量价 放量上涨"));
        assert!(with_note.contains("\n  指标: 量价 放量上涨"));
        assert!(!with_note.contains("MACD"));
        assert!(with_note.contains("未核验成交，非自动买入"));
        assert!(!hit.render_with(None).contains("指标:"));

        // 名称缺失时调用方回退成代码，不应把代码打印两遍。
        let mut fallback = hit.clone();
        fallback.name = fallback.code.clone();
        let text = fallback.render();
        assert!(text.contains("⚡ 突破确认 002696 现价"));
        assert!(!text.contains("002696 002696"));
    }

    #[test]
    fn pullback_label_reflects_actual_position_vs_range() {
        let mut hit = TriggerHit {
            ticket_id: 1,
            code: "002696".to_string(),
            name: "测试".to_string(),
            price: 12.0,
            change_pct: 3.2,
            prev_high: 10.3,
            entry_low: 10.0,
            entry_high: 10.5,
            abandon: Some(9.0),
            regime: Regime::Emotion,
            action: HitAction::Triggered,
            decision_id: None,
            entry_mode: EntryMode::Pullback,
            trigger_level: Some(10.3),
        };
        assert!(hit.basis().starts_with("高于参考区间上沿"));
        hit.price = 10.2;
        assert!(hit.basis().starts_with("进入参考区间"));
        hit.price = 9.8;
        assert!(hit.basis().starts_with("低于参考区间下沿"));
    }

    #[test]
    fn trigger_codes_are_unique_and_trimmed() {
        let mut cache = TriggerCache::default();
        cache.targets.push(target(10.0, Some(9.0)));
        let mut duplicate = target(11.0, Some(9.5));
        duplicate.ticket_id = 2;
        duplicate.code = " 002696 ".to_string();
        cache.targets.push(duplicate);
        assert_eq!(cache.codes(), vec!["002696".to_string()]);
    }

    #[test]
    fn invalidation_only_closes_the_current_proposal() {
        let mut conn = SqliteConnection::establish(":memory:").expect("in-memory sqlite");
        diesel::sql_query(
            "CREATE TABLE ticket_event (\
               id INTEGER PRIMARY KEY AUTOINCREMENT,\
               ticket_id INTEGER NOT NULL,\
               event_kind TEXT NOT NULL,\
               event_at TEXT NOT NULL)",
        )
        .execute(&mut conn)
        .expect("ticket_event schema");
        for (kind, at) in [
            ("entry_proposed", "2026-10-20 15:40:00"),
            ("entry_invalidated", "2026-10-21 09:31:00"),
        ] {
            diesel::sql_query(
                "INSERT INTO ticket_event (ticket_id, event_kind, event_at) VALUES (1, ?1, ?2)",
            )
            .bind::<Text, _>(kind)
            .bind::<Text, _>(at)
            .execute(&mut conn)
            .expect("insert event");
        }
        assert_eq!(
            invalidated_after_latest_proposal(&mut conn, 1).unwrap(),
            true
        );

        diesel::sql_query(
            "INSERT INTO ticket_event (ticket_id, event_kind, event_at) VALUES (1, 'entry_proposed', '2026-10-22 15:40:00')",
        )
        .execute(&mut conn)
        .expect("insert refreshed proposal");
        assert_eq!(
            invalidated_after_latest_proposal(&mut conn, 1).unwrap(),
            false
        );
    }

    #[test]
    fn expiry_and_supersede_also_close_the_current_window() {
        let mut conn = SqliteConnection::establish(":memory:").expect("in-memory sqlite");
        diesel::sql_query(
            "CREATE TABLE ticket_event (\
               id INTEGER PRIMARY KEY AUTOINCREMENT,\
               ticket_id INTEGER NOT NULL,\
               event_kind TEXT NOT NULL,\
               event_at TEXT NOT NULL)",
        )
        .execute(&mut conn)
        .expect("ticket_event schema");
        for (kind, at) in [
            ("entry_proposed", "2026-10-20 15:40:00"),
            ("entry_expired", "2026-10-21 15:42:00"),
        ] {
            diesel::sql_query(
                "INSERT INTO ticket_event (ticket_id, event_kind, event_at) VALUES (1, ?1, ?2)",
            )
            .bind::<Text, _>(kind)
            .bind::<Text, _>(at)
            .execute(&mut conn)
            .expect("insert event");
        }
        assert!(invalidated_after_latest_proposal(&mut conn, 1).unwrap());
        diesel::sql_query(
            "INSERT INTO ticket_event (ticket_id, event_kind, event_at) \
             VALUES (1, 'entry_proposed', '2026-10-22 15:40:00')",
        )
        .execute(&mut conn)
        .expect("new proposal reopens window");
        diesel::sql_query(
            "INSERT INTO ticket_event (ticket_id, event_kind, event_at) \
             VALUES (1, 'entry_superseded', '2026-10-23 15:40:00')",
        )
        .execute(&mut conn)
        .expect("supersede closes window");
        assert!(invalidated_after_latest_proposal(&mut conn, 1).unwrap());
    }

    #[test]
    fn a_new_proposal_reopens_the_window_on_the_same_date() {
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        ticket_lifecycle::create_schema(&mut conn).unwrap();
        diesel::sql_query(
            "INSERT INTO ticket_lifecycle(id,code,source,open_date,stage)
             VALUES (1,'002696','test','2026-12-21','entry_proposed')",
        )
        .execute(&mut conn)
        .unwrap();
        for kind in ["entry_expired", "entry_invalidated", "entry_superseded"] {
            for event in [kind, "entry_proposed"] {
                ticket_lifecycle::append_event(&mut conn, 1, "2026-12-22", event, None, None, None)
                    .unwrap();
                assert_eq!(
                    invalidated_after_latest_proposal(&mut conn, 1).unwrap(),
                    event == kind
                );
            }
        }
    }

    #[test]
    fn ticket_trigger_rolls_back_candidate_event_and_decision_when_enqueue_fails() {
        use diesel::connection::SimpleConnection;
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        ticket_lifecycle::create_schema(&mut conn).unwrap();
        ticket_paper_intent::create_schema(&mut conn).unwrap();
        conn.batch_execute("CREATE TABLE candidate_trigger_selection(trigger_date TEXT,code TEXT,name TEXT,basis TEXT,selected_at TEXT,PRIMARY KEY(trigger_date,code));
            CREATE TRIGGER fail_queue BEFORE INSERT ON ticket_paper_intent BEGIN SELECT RAISE(ABORT,'queue fault'); END;").unwrap();
        let date = "2026-12-10";
        let id = ticket_lifecycle::open_ticket(
            &mut conn,
            "002696",
            date,
            "entry_proposed",
            "test",
            None,
        )
        .unwrap();
        let mut ctx =
            DecisionContext::new(id, "002696", date, "test", "trend", EntryMode::Pullback);
        ctx.price_low = Some(10.0);
        ctx.price_high = Some(10.5);
        ctx.valid_until = Some("2026-12-11".into());
        ctx.config_hash = Some(ticket_decision::config_hash_for(&ctx));
        ctx.qty = Some(100);
        ctx.output_kind = ticket_decision::OutputKind::ExecutablePrice;
        ctx.seal();
        ticket_decision::persist_proposal_on(&mut conn, &ctx).unwrap();
        let hit = TriggerHit {
            ticket_id: id,
            code: ctx.code.clone(),
            name: "test".into(),
            price: 10.3,
            change_pct: 0.0,
            prev_high: 10.2,
            entry_low: 10.0,
            entry_high: 10.5,
            abandon: None,
            regime: Regime::Trend,
            action: HitAction::Triggered,
            decision_id: Some(ctx.decision_id.clone()),
            entry_mode: EntryMode::Pullback,
            trigger_level: None,
        };
        assert!(record_trigger_on(&mut conn, &hit, date)
            .unwrap_err()
            .contains("queue fault"));
        assert!(!entry_triggered_exists(&mut conn, id, date).unwrap());
        assert!(ticket_decision::latest_open_proposal(&mut conn, id)
            .unwrap()
            .is_some());
        #[derive(QueryableByName)]
        struct Count {
            #[diesel(sql_type=BigInt)]
            n: i64,
        }
        assert_eq!(
            diesel::sql_query("SELECT COUNT(*) AS n FROM candidate_trigger_selection")
                .get_result::<Count>(&mut conn)
                .unwrap()
                .n,
            0
        );
        conn.batch_execute("DROP TRIGGER fail_queue").unwrap();
        assert_eq!(
            record_trigger_on(&mut conn, &hit, date).unwrap(),
            RecordOutcome::Recorded
        );
        assert_eq!(
            record_trigger_on(&mut conn, &hit, date).unwrap(),
            RecordOutcome::Duplicate
        );
        assert_eq!(
            ticket_paper_intent::load_pending(&mut conn, date)
                .unwrap()
                .len(),
            1
        );
        assert!(!ticket_decision::update_proposal_status(
            &mut conn,
            &ctx.decision_id,
            ProposalStatus::Expired
        )
        .unwrap());
        conn.batch_execute("CREATE TABLE paper_trades(code,direction,status,ts,plan_id);
            INSERT INTO paper_trades VALUES ('002696','buy','Filled','2026-12-10 10:00:00','paper:epoch:pushed-stock-buy-v1:5');").unwrap();
        let pending = ticket_paper_intent::load_pending(&mut conn, date)
            .unwrap()
            .pop()
            .unwrap();
        assert!(
            !crate::decision::ticket_paper_execution::claim_for_execution(
                &mut conn, &pending, "plan", "epoch", date
            )
            .unwrap()
        );
        assert_eq!(diesel::sql_query("SELECT COUNT(*) AS n FROM decision_outcome WHERE no_fill_reason='legacy candidate already filled'").get_result::<Count>(&mut conn).unwrap().n,1);
    }

    #[test]
    fn entry_triggered_dedupe_ignores_changing_price_basis() {
        let mut conn = SqliteConnection::establish(":memory:").expect("in-memory sqlite");
        diesel::sql_query(
            "CREATE TABLE ticket_event (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               ticket_id INTEGER NOT NULL,
               event_kind TEXT NOT NULL,
               event_at TEXT NOT NULL,
               summary TEXT)",
        )
        .execute(&mut conn)
        .expect("ticket_event schema");
        for summary in [
            "突破昨高 38.52（现价 40.16）",
            "突破昨高 38.52（现价 39.90）",
        ] {
            diesel::sql_query(
                "INSERT INTO ticket_event (ticket_id, event_kind, event_at, summary) \
                 VALUES (1, 'entry_triggered', '2026-10-28', ?1)",
            )
            .bind::<Text, _>(summary)
            .execute(&mut conn)
            .expect("insert trigger");
        }
        assert!(entry_triggered_exists(&mut conn, 1, "2026-10-28").unwrap());
        assert!(!entry_triggered_exists(&mut conn, 1, "2026-10-29").unwrap());
        assert!(!entry_triggered_exists(&mut conn, 2, "2026-10-28").unwrap());
    }

    #[test]
    fn proposal_range_parses_stored_summary_and_rejects_garbage() {
        assert_eq!(
            parse_proposed_range("22.00-23.50｜回踩 ma10｜放弃 20.00"),
            Some((22.0, 23.5))
        );
        assert_eq!(parse_proposed_range("not-a-range"), None);
        assert_eq!(parse_proposed_range("23.50-22.00"), None);
        assert_eq!(parse_proposed_range("0-1"), None);
    }
}
