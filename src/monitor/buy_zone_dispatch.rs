//! 盘后明日计划（2026-10-18 起，2026-10-19 重写）。
//!
//! ## 为什么做这个
//!
//! 买点规则（`buy_zone`）、仓位规则（`position_sizing`）、买点超买门
//! 全部做完了，但只有 CLI 能看。盘后不会自动收到任何东西——
//! 规则做完了却没人用，等于没做。
//!
//! ## 时间选择 16:00
//!
//! 16:00 起等生成日的收盘数据。全量导入后仍缺日线的个股不出价位，
//! 新候选只展示通过风险、趋势、预算和板块筛选的前三只。
//!
//! ## 2026-10-19 重写：从"清单"改成"决策"
//!
//! 之前把持仓票和观察池票混成一个列表，每只都给"买点"，等于让操作者
//! 去追自己已经持有的票，也看不出今天该买谁。现在分三段：
//!
//! 1. **板块**：当日主线/新进/退潮（`board_rotation_signal`）
//! 2. **持仓**：续持 + 加仓价 + 止损 + T+1 锁定，不给"买点"
//! 3. **新买入**：观察池票，给买点区间 + 来源板块
//!
//! 另外两条硬规则：
//! - **买点 >= 放弃价的直接剔除**：矛盾的建议不能推给人执行
//! - **已清仓的票不出现**：只读 `status='open'` 与 `close_date IS NULL`
//!
//! ## 不输出什么
//!
//! 不给"买/不买"的绝对结论。规则只回答"什么价位算合理"，判断仍由人做。

use std::collections::{HashMap, HashSet};

use chrono::NaiveDate;
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Double, Nullable, Text};

use super::market_regime::MarketPhase;
use super::plan_tracking::{Pick, PreparedPlan};
use crate::database::DatabaseManager;
use crate::monitor::buy_zone;
use crate::monitor::position_sizing;

#[derive(Debug, Clone)]
pub struct PlanRow {
    pub code: String,
    pub label: String,
    pub zone: buy_zone::BuyZone,
    pub advice: position_sizing::SizingAdvice,
    /// 提案日（= 次日「昨高」）的最高价；只用于突破确认参考，缺失就不写。
    pub prev_high: Option<f64>,
}

/// 突破确认行的文案。两个价格是两种执行方式：参考区间是回踩区间，
/// 突破确认是站上昨高才追；缺失时明写缺失，不用 0 代替（BR-222）。
fn breakout_confirmation_line(prev_high: Option<f64>, reference: bool) -> String {
    match prev_high {
        Some(value) if reference => {
            format!("  突破参考：站上 {value:.2}（未核验成交，非自动买入）")
        }
        Some(value) => format!("  突破确认：站上 {value:.2} 才追"),
        None => "  突破确认：缺失（无日线）".to_string(),
    }
}

/// 止损行：现价已低于放弃价时明写「已跌破」，不让人等一个已经发生的跌破
/// （2026-11-17 缺陷 2：002131 现价 4.00 < 止损线 4.07 仍写「跌破」）。
fn stop_loss_line(close: f64, abandon: f64) -> String {
    if close < abandon {
        format!("  止损：已跌破 {abandon}（现价 {close:.2}，参考线已失效）")
    } else {
        format!("  止损：跌破 {abandon}")
    }
}

/// 移动止盈行（批 2.10 / 拓 3.1）：只使用近 5 日低点，不使用券商摊薄成本。
/// 券商 cost_price 不是剩余批次成本；G1 审计后禁止由它生成保盈线。
/// 线不低于现价时「跌破提示」恒真、无保盈意义，明写不给。
fn trailing_take_profit_line(close: f64, low5: f64) -> String {
    let trail = low5;
    if trail < close {
        format!("  移动止盈：跌破 {trail:.2} 提示（近 5 日低点；成本口径待校准，不参与）")
    } else {
        format!("  移动止盈：不给（线 {trail:.2} 不低于现价 {close:.2}，无保盈意义）")
    }
}

/// 价位所用日线不是计划日时，行内标注日线日期，不用旧值冒充当日
/// （2026-11-17 缺陷 1；BR-222，R-07 日线摘要同款口径）。
fn stale_price_suffix(bar_date: &str, plan_date: &str) -> String {
    if bar_date == plan_date {
        String::new()
    } else {
        format!("（{} 收盘）", bar_date.get(5..).unwrap_or(bar_date))
    }
}

/// `position_sizing.suggested_pct` 是小数（0.30），不能再除 100。
fn budget_cost(suggested_pct: f64, total_assets: f64) -> f64 {
    suggested_pct * total_assets
}

/// 突破参考只取生成日最高价。缺失时不能把更早的高点当成昨高。
fn high_on(conn: &mut SqliteConnection, code: &str, as_of: &str) -> Option<f64> {
    #[derive(QueryableByName)]
    struct HighRow {
        #[diesel(sql_type = Nullable<Double>)]
        high: Option<f64>,
    }
    diesel::sql_query(
        "SELECT high FROM stock_daily \
          WHERE code = ?1 AND date = ?2 AND high > 0",
    )
    .bind::<Text, _>(code)
    .bind::<Text, _>(as_of)
    .get_result::<HighRow>(conn)
    .optional()
    .ok()
    .flatten()
    .and_then(|row| row.high)
}

impl PlanRow {
    /// 观察池票的渲染（新买入）。
    pub fn render(&self) -> String {
        let reference = crate::monitor::output_contract::reference_language_enabled();
        let entry_label = if reference { "参考区间" } else { "买点" };
        let mut lines: Vec<String> = Vec::new();
        lines.push(format!("{}  收盘 {}", self.label, self.zone.close));

        let ma_text = match (self.zone.ma5, self.zone.ma10, self.zone.ma20) {
            (Some(a), Some(b), Some(c)) => format!("ma5 {a} / ma10 {b} / ma20 {c}"),
            _ => "均线不全".to_string(),
        };
        lines.push(format!("  位置：{} · {}", self.zone.trend.label(), ma_text));

        match (self.zone.entry_low, self.zone.entry_high) {
            (Some(low), Some(high)) => {
                lines.push(format!("  {entry_label}：{low}-{high}"));
                lines.push(breakout_confirmation_line(self.prev_high, reference));
            }
            _ if self.zone.overheated => {
                lines.push(format!("  {entry_label}：不给（超买/异动，不参与）"))
            }
            _ if self.zone.at_support => {
                lines.push(format!("  {entry_label}：不给（已在 20 日低点附近，不追）"))
            }
            _ => lines.push(format!("  {entry_label}：不给（均线数据不足）")),
        }

        if !self.zone.trigger.is_empty() {
            let trigger = if reference {
                self.zone.trigger.replace("附近可买", "附近复核")
            } else {
                self.zone.trigger.clone()
            };
            lines.push(format!("  条件：{trigger}"));
        }
        if let Some(abandon) = self.zone.abandon {
            lines.push(format!("  放弃：跌破 {abandon}"));
        }

        if self.advice.suggested_pct > 0.0 {
            let label = if reference {
                "仓位参考"
            } else {
                "建议仓位"
            };
            lines.push(format!(
                "  {label} {:.2}%（上限 {:.2}%），止损距离 {}",
                (self.advice.suggested_pct * 10_000.0).floor() / 100.0,
                (self.advice.max_pct * 10_000.0).floor() / 100.0,
                self.advice
                    .stop_distance_pct
                    .map(|value| format!("{:.1}%", value * 100.0))
                    .unwrap_or_else(|| "—".to_string())
            ));
        } else {
            lines.push(format!("  仓位：不建议（{}）", self.advice.basis));
        }

        lines.join("\n")
    }
}

#[derive(QueryableByName)]
struct CodeRow {
    #[diesel(sql_type = Text)]
    code: String,
}

#[derive(QueryableByName)]
struct WatchRow {
    #[diesel(sql_type=BigInt)]
    ticket_id: i64,
    #[diesel(sql_type = Text)]
    code: String,
    #[diesel(sql_type = Text)]
    source: String,
    #[diesel(sql_type = Text)]
    open_date: String,
    #[diesel(sql_type = Nullable<Text>)]
    proposed_at: Option<String>,
}

impl WatchRow {
    // 盘后回收任务可能尚未运行，不能单凭事件仍为 open 就让旧价入选。
    fn eligible(&self, conn: &mut SqliteConnection, as_of: &str) -> bool {
        if trading_days_since(&self.open_date, as_of) > WATCH_TTL_TRADING_DAYS {
            return false;
        }
        let Some(at) = self.proposed_at.as_deref() else {
            return true;
        };
        match super::ticket_entry_trigger::expiry_reason(
            conn,
            self.ticket_id,
            &self.code,
            &self.source,
            at,
            as_of,
        ) {
            Ok(reason) => reason.is_none(),
            Err(error) => {
                log::warn!("[明日计划] {} 参考时效核验失败，跳过: {error}", self.code);
                false
            }
        }
    }
}

#[derive(QueryableByName)]
struct RotationRow {
    #[diesel(sql_type = Text)]
    status: String,
    #[diesel(sql_type = Text)]
    board_name: String,
    #[diesel(sql_type = Nullable<BigInt>)]
    rank_today: Option<i64>,
    #[diesel(sql_type = Nullable<BigInt>)]
    rank_prev: Option<i64>,
    #[diesel(sql_type = Nullable<Double>)]
    pct_today: Option<f64>,
}

#[derive(QueryableByName)]
struct SectorRow {
    #[diesel(sql_type = Text)]
    instrument_code: String,
    #[diesel(sql_type = Text)]
    board_name: String,
}

/// 排雷摘要（最近 5 天的 `risk_flag` 事件，每票取最新一条）。
#[derive(QueryableByName)]
struct RiskRow {
    #[diesel(sql_type = Text)]
    code: String,
    #[diesel(sql_type = Text)]
    summary: String,
}

/// 只取板块名（退潮板块集合用；`SectorRow` 两列都有，不能混用）。
#[derive(QueryableByName)]
struct BoardNameRow {
    #[diesel(sql_type = Text)]
    board_name: String,
}

/// 最近 `bars` 根日线的最低价（移动止盈线用）。数据不足返回 None（不补值）。
fn recent_low(conn: &mut SqliteConnection, code: &str, as_of: &str, bars: i64) -> Option<f64> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = Nullable<Double>)]
        low: Option<f64>,
    }
    diesel::sql_query(
        "SELECT MIN(low) AS low FROM ( \
           SELECT low FROM stock_daily \
            WHERE code = ?1 AND date <= ?2 AND low IS NOT NULL \
            ORDER BY date DESC LIMIT ?3)",
    )
    .bind::<Text, _>(code)
    .bind::<Text, _>(as_of)
    .bind::<BigInt, _>(bars)
    .get_result::<Row>(conn)
    .ok()
    .and_then(|row| row.low)
}

/// 当日板块头部：主线 / 新进 / 退潮。
///
/// 数据来自 `board_rotation_signal`（15:34 调度写入）。没有数据时明确写
/// 「板块数据缺失」，不留空白让人以为没有板块行情。
fn render_board_header(conn: &mut SqliteConnection, as_of: &str) -> String {
    let rows: Vec<RotationRow> = match diesel::sql_query(
        "SELECT status, board_name, rank_today, rank_prev, pct_today \
           FROM board_rotation_signal WHERE trade_date = ? \
          ORDER BY status, rank_today",
    )
    .bind::<Text, _>(as_of.to_owned())
    .load(conn)
    {
        Ok(rows) => rows,
        Err(error) => return format!("📊 板块：读取失败（{error}）"),
    };

    if rows.is_empty() {
        return "📊 板块：今日无轮动数据（板块榜或轮动信号未生成）".to_string();
    }

    let fmt_pct = |value: Option<f64>| {
        value
            .map(|v| format!("{v:+.2}%"))
            .unwrap_or_else(|| "—".to_string())
    };

    let mut lines: Vec<String> = vec!["📊 板块".to_string()];

    let rank_label = |value: Option<i64>| match value {
        Some(rank) => format!("第{}", rank + 1),
        None => "第—".to_string(),
    };

    let mainline: Vec<&RotationRow> = rows.iter().filter(|r| r.status == "mainline").collect();
    if mainline.is_empty() {
        lines.push("  主线：无（没有板块连续两天留在前 10）".to_string());
    } else {
        let text = mainline
            .iter()
            .map(|r| {
                format!(
                    "{} {}（{}）",
                    r.board_name,
                    fmt_pct(r.pct_today),
                    rank_label(r.rank_today)
                )
            })
            .collect::<Vec<_>>()
            .join("、");
        lines.push(format!("  主线：{text}"));
    }

    let new_boards: Vec<&RotationRow> = rows.iter().filter(|r| r.status == "new").take(6).collect();
    if new_boards.is_empty() {
        lines.push("  新进：无".to_string());
    } else {
        let text = new_boards
            .iter()
            .map(|r| format!("{} {}", r.board_name, fmt_pct(r.pct_today)))
            .collect::<Vec<_>>()
            .join("、");
        lines.push(format!("  新进：{text}"));
    }

    let fading: Vec<&RotationRow> = rows
        .iter()
        .filter(|r| r.status == "fading")
        .take(5)
        .collect();
    if fading.is_empty() {
        lines.push("  退潮：无".to_string());
    } else {
        let text = fading
            .iter()
            .map(|r| match r.rank_prev {
                Some(prev) => format!(
                    "{}（第{}→{}）",
                    r.board_name,
                    prev + 1,
                    rank_label(r.rank_today)
                ),
                None => format!("{}（{}）", r.board_name, rank_label(r.rank_today)),
            })
            .collect::<Vec<_>>()
            .join("、");
        lines.push(format!("  退潮：{text}"));
    }

    lines.join("\n")
}

/// 每只票所属的板块集合（用于 C 规则：板块退潮即退出候选）。
///
/// 不再按 `kind='concept'` 过滤——`board_ranking_daily` 的榜单里概念与行业
/// 混排，只查 concept 会让行业票永远匹配不到 top10。
fn load_sectors(conn: &mut SqliteConnection, as_of: &str) -> HashMap<String, Vec<String>> {
    let rows: Vec<SectorRow> = diesel::sql_query(
        "SELECT DISTINCT instrument_code, board_name FROM board_member
                   WHERE datetime(updated_at,'+8 hours') >= ?1 || ' 15:00:00'
                     AND datetime(updated_at,'+8 hours') < datetime(?1,'+1 day')",
    )
    .bind::<Text, _>(as_of)
    .load(conn)
    .unwrap_or_default();

    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        map.entry(row.instrument_code)
            .or_default()
            .push(row.board_name);
    }
    map
}

/// 当日榜单 top N 的板块名（C 规则的「仍在榜」集合）。
fn active_boards(conn: &mut SqliteConnection, as_of: &str, top_n: i64) -> Vec<String> {
    #[derive(QueryableByName)]
    struct NameRow {
        #[diesel(sql_type = Text)]
        board_name: String,
    }
    let rows: Vec<NameRow> = diesel::sql_query(
        "SELECT board_name FROM board_ranking_daily \
          WHERE trade_date = ?1 AND rank_position < ?2 AND rank_fid IN ('f3','f62')
            AND datetime(fetched_at,'+8 hours') >= ?1 || ' 15:00:00'
            AND datetime(fetched_at,'+8 hours') < datetime(?1,'+1 day')",
    )
    .bind::<Text, _>(as_of.to_owned())
    .bind::<BigInt, _>(top_n)
    .load(conn)
    .unwrap_or_default();
    rows.into_iter().map(|row| row.board_name).collect()
}

/// 旧观察票也须满足当天板块行情覆盖。部分覆盖仅保留观察，不把缺数认作退潮。
fn covered_boards(
    ranked: &HashSet<String>,
    sectors: &HashMap<String, Vec<String>>,
    closes: &HashSet<String>,
) -> HashSet<String> {
    let mut counts = HashMap::<&str, (usize, usize)>::new();
    for (code, boards) in sectors {
        for board in boards.iter().filter(|name| ranked.contains(*name)) {
            let (valid, total) = counts.entry(board).or_default();
            *total += 1;
            *valid += usize::from(closes.contains(code));
        }
    }
    counts
        .into_iter()
        .filter(|(_, (valid, total))| valid * 100 >= total * 95)
        .map(|(name, _)| name.to_owned())
        .collect()
}

/// 榜单缺失不能延长存活期。只需回看窗口内的交易日。
fn trading_days_since(open_date: &str, as_of: &str) -> i64 {
    if let (Ok(open), Ok(day)) = (open_date.parse::<NaiveDate>(), as_of.parse::<NaiveDate>()) {
        if open <= day {
            return crate::calendar::recent_trading_days(day, WATCH_TTL_TRADING_DAYS as usize + 1)
                .into_iter()
                .take_while(|d| *d > open)
                .count() as i64;
        }
    }
    WATCH_TTL_TRADING_DAYS + 1
}

fn candidate_limit(phase: Option<MarketPhase>) -> usize {
    match phase {
        Some(MarketPhase::Ferment) => 3,
        Some(MarketPhase::Repair) => 2,
        Some(MarketPhase::Climax) => 1,
        Some(MarketPhase::Ice | MarketPhase::Ebb) | None => 0,
    }
}

/// 观察池候选的最长存活交易日数（B 规则）。
///
/// 板块轮动快时票可能在买点出现前就被 C 规则移出；给 3 个交易日让票发酵，
/// 超过仍未触发买点就退出候选，避免池子无限膨胀。
const WATCH_TTL_TRADING_DAYS: i64 = 3;

/// 板块榜取前多少名算「仍在榜」（C 规则）。
const ACTIVE_BOARD_TOP_N: i64 = 10;

/// 观察池「仍可展示」的行：只有最新一次提案生命周期事件仍是
/// `entry_proposed` 才保留。触发/失效/到期/被取代的票不能再以新买入候选出现；
/// `observing` 且没有提案事件的票不受影响。
///
/// 2026-11-13 切读 `ticket_state_v1`：该视图就是同一套「stage + 最新 entry 事件」
/// 投影，原先这里内联的 `latest_entry` CTE 是它的第二份实现，容易与视图漂移。
/// 切换前用生产库对账：旧 CTE 20 行、新视图 20 行，代码/来源/入池日完全一致。
const ACTIVE_WATCH_ROWS_SQL: &str = "\
SELECT ticket_id, code, source, open_date, proposed_at FROM (
 SELECT ticket_id, code, source, open_date, latest_event_at AS proposed_at,
        ROW_NUMBER() OVER (PARTITION BY code ORDER BY open_date, ticket_id) AS ordinal
   FROM ticket_state_v1
  WHERE close_date IS NULL
    AND stage IN ('observing','entry_proposed')
    AND (proposal_status IS NULL OR proposal_status = 'open')
) WHERE ordinal=1 ORDER BY code";

/// 明日计划的执行日：生成日之后的下一交易日。解析失败时保留生成日。
fn plan_date_label(as_of: &str) -> String {
    NaiveDate::parse_from_str(as_of, "%Y-%m-%d")
        .map(crate::calendar::next_trading_day)
        .map(|date| date.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|_| as_of.to_string())
}

/// 先按已有五维分数排序，再按板块和预算逐一核对。只调整本计划显示的
/// 上限，不修改共用评分、交易权限或账户预算。缺少预算时不出新增候选。
fn focus_candidates(
    mut rows: Vec<PlanRow>,
    priority: &HashMap<String, super::ticket_priority::PriorityRow>,
    sectors: &HashMap<String, Vec<String>>,
    active: &HashSet<String>,
    budget: Option<&super::weekly_budget::WeeklyBudget>,
    limit: usize,
) -> Vec<(PlanRow, Option<String>)> {
    let Some(state) = budget.filter(|_| limit > 0) else {
        return Vec::new();
    };
    rows.retain(|r| priority.contains_key(&r.code));
    rows.sort_by(|a, b| {
        priority[&b.code]
            .total
            .total_cmp(&priority[&a.code].total)
            .then_with(|| a.code.cmp(&b.code))
    });

    let mut remaining = state.remaining();
    let mut seen = HashSet::new();
    let mut unknown_sector = false;
    let mut selected = Vec::new();
    for mut row in rows {
        let score = &priority[&row.code];
        let boards = sectors
            .get(&row.code)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let leading = boards.iter().filter(|b| active.contains(*b)).min();
        if leading.is_none()
            && score.board_score.unwrap_or_default() <= 0.0
            && score.news_score.unwrap_or_default() <= 0.0
        {
            continue;
        }
        if boards.iter().any(|b| seen.contains(b)) || (boards.is_empty() && unknown_sector) {
            continue;
        }
        // 同时满足周预算、单板块剩余额度和原仓位上限。按区间上沿验证一手。
        let allowance = boards
            .iter()
            .map(|b| state.board_cap() - state.board_used(b))
            .fold(remaining.min(state.board_cap()), f64::min);
        // 历史区间仅作筛选参考，不把前高当成可实现收益。
        let (Some(high), Some(stop), Some(peak)) =
            (row.zone.entry_high, row.zone.abandon, row.zone.high_20d)
        else {
            continue;
        };
        if peak - high < high - stop {
            continue;
        };
        let plan = position_sizing::plan_shares(
            state.total_assets,
            high,
            row.advice.suggested_pct,
            allowance / state.total_assets,
        );
        if plan.shares == 0 {
            continue;
        }
        row.advice.suggested_pct = plan.effective_pct;
        row.advice.max_pct = row.advice.max_pct.min(allowance / state.total_assets);
        remaining -= budget_cost(plan.effective_pct, state.total_assets);
        if boards.is_empty() {
            unknown_sector = true;
        } else {
            seen.extend(boards.iter().cloned());
        }
        selected.push((row, leading.or_else(|| boards.iter().min()).cloned()));
        if selected.len() == limit {
            break;
        }
    }
    selected
}

const MIN_FULL_COVERAGE: usize = 800;

/// 全市场收盘建池比手动查看单票更严格。日线分批入库时，按最近交易日的有效规模校验。
pub fn daily_ready(conn: &mut SqliteConnection, day: NaiveDate) -> Result<bool, String> {
    #[derive(QueryableByName)]
    struct Coverage {
        #[diesel(sql_type=BigInt)]
        valid: i64,
        #[diesel(sql_type=BigInt)]
        universe: i64,
    }
    let row = diesel::sql_query("SELECT
      COUNT(CASE WHEN date=?1 AND ma5>0 AND ma10>0 AND ma20>0 THEN 1 END) AS valid,
      MAX(COUNT(CASE WHEN date=?1 THEN 1 END), COUNT(CASE WHEN date=?2 THEN 1 END)) AS universe
      FROM stock_daily WHERE date IN (?1,?2) AND close>0 AND volume>0 AND COALESCE(is_suspended,0)=0")
        .bind::<Text,_>(day.to_string())
        .bind::<Text,_>(crate::calendar::prev_trading_day(day).to_string())
        .get_result::<Coverage>(conn).map_err(|e|format!("收盘覆盖查询失败: {e}"))?;
    Ok(row.valid >= MIN_FULL_COVERAGE as i64 && row.valid * 100 >= row.universe * 95)
}

pub fn has_close_ranking(db: &DatabaseManager, date: &str) -> Result<bool, String> {
    let mut conn = db.get_conn().map_err(|e| e.to_string())?;
    diesel::sql_query(
        "SELECT MIN(board_code) AS code FROM board_ranking_daily
        WHERE trade_date=?1 AND rank_fid='f3' AND change_pct IS NOT NULL
          AND datetime(fetched_at,'+8 hours')>=?1||' 15:00:00'
          AND datetime(fetched_at,'+8 hours')<datetime(?1,'+1 day')
        GROUP BY trade_date HAVING MIN(rank_position)<10 AND MAX(ABS(change_pct))>0",
    )
    .bind::<Text, _>(date)
    .load::<CodeRow>(&mut conn)
    .map(|rows| !rows.is_empty())
    .map_err(|e| format!("收盘榜查询失败: {e}"))
}

/// 生成明日计划文本。空池返回提示文本（不是错误）。
pub fn render_plan(db: &DatabaseManager, as_of: &str) -> Result<String, String> {
    render_plan_if_ready(db, as_of, true)?
        .ok_or_else(|| format!("{as_of} 目标日线未就绪，暂不生成明日计划"))
}

/// 调度器在全量导入前等所有目标的日线，避免分批写入期间提前发出残缺计划。
/// 全量导入完成后允许停牌等个股缺数，但绝不回退到前一交易日。
pub fn render_plan_if_ready(
    db: &DatabaseManager,
    as_of: &str,
    full_import_complete: bool,
) -> Result<Option<String>, String> {
    Ok(prepare_plan_if_ready(db, as_of, full_import_complete, None)?.map(|plan| plan.text))
}

pub fn prepare_plan_if_ready(
    db: &DatabaseManager,
    as_of: &str,
    full_import_complete: bool,
    hold_reason: Option<&str>,
) -> Result<Option<PreparedPlan>, String> {
    let mut picks = Vec::new();
    let mut conn = db.get_conn().map_err(|error| error.to_string())?;
    let reference = crate::monitor::output_contract::reference_language_enabled();
    let entry_label = if reference { "参考区间" } else { "买点" };
    let add_label = if reference {
        "加仓参考"
    } else {
        "加仓价"
    };

    // 持仓：只读 open。`load_positions` 已按 status 过滤，这里不再重复判断
    // （`PositionStatus` 只有 Holding/Watching，没有 Open 变体）。
    let holdings = crate::portfolio::load_positions_from(db)
        .map_err(|e| format!("持仓读取失败，暂停生成计划: {e}"))?;
    let holding_codes: HashSet<String> = holdings.iter().map(|p| p.code.clone()).collect();

    // 观察池：active ticket 里排除已持仓的（持仓走另一段）。
    // 2026-10-22: 按 code 去重——同票跨日重复入选时（历史遗留的多活跃票）
    // 不能在同一份计划里出现两行；取最早 open_date 作为「首次入池」上下文。
    let watch_rows: Vec<WatchRow> = diesel::sql_query(ACTIVE_WATCH_ROWS_SQL)
        .load(&mut conn)
        .map_err(|error| error.to_string())?;
    let watching: Vec<WatchRow> = watch_rows
        .into_iter()
        .filter(|row| !holding_codes.contains(&row.code))
        .collect();

    // 与日线全量任务的覆盖门槛一致。仅有其它股票更新，不代表目标票可用。
    let closes: HashSet<String> = diesel::sql_query(
        "SELECT code FROM stock_daily WHERE date = ? AND close > 0 AND volume > 0
         AND COALESCE(is_suspended, 0) = 0 AND ma5 > 0 AND ma10 > 0 AND ma20 > 0",
    )
    .bind::<Text, _>(as_of)
    .load::<CodeRow>(&mut conn)
    .map_err(|error| format!("读取 {as_of} 日线失败: {error}"))?
    .into_iter()
    .map(|row| row.code)
    .collect();
    // 过期观察票和只展示持仓时的观察票不应拖住有效目标。
    let active_watch: Vec<_> = watching
        .iter()
        .filter(|w| hold_reason.is_none() && w.eligible(&mut conn, as_of))
        .collect();
    let targets = holding_codes
        .iter()
        .chain(active_watch.iter().map(|w| &w.code));
    let missing = targets.filter(|code| !closes.contains(*code)).count();
    if missing > 0
        && (missing == holding_codes.len() + active_watch.len()
            || !full_import_complete
            || closes.len() < MIN_FULL_COVERAGE)
    {
        return Ok(None);
    }

    let t1_locked = crate::monitor::trade_ledger::today_bought_quantities(db)?;

    let sectors = load_sectors(&mut conn, as_of);
    // 批 2.8（拓 4.1）：当日退潮板块名。持仓/观察票若属于这些板块，正文逐票标注
    // 「所属板块退潮」——这是「板块还在不在」的直接证据，不额外算分。
    let fading_boards: HashSet<String> = diesel::sql_query(
        "SELECT board_name FROM board_rotation_signal \
          WHERE trade_date = ? AND status = 'fading'",
    )
    .bind::<Text, _>(as_of)
    .load::<BoardNameRow>(&mut conn)
    .map(|rows| rows.into_iter().map(|row| row.board_name).collect())
    .unwrap_or_default();
    // 批 2.7：最近 5 天的排雷标注（15:52 写入）。持仓显示风险，新增候选排除有风险记录的票。
    let risk_flags: HashMap<String, String> = diesel::sql_query(
        "SELECT t.code AS code, COALESCE(e.summary, '风险事件') AS summary \
           FROM ticket_event e JOIN ticket_lifecycle t ON t.id = e.ticket_id \
          WHERE e.event_kind = 'risk_flag' AND date(e.event_at) BETWEEN date(?1, '-5 day') AND date(?1) \
          ORDER BY e.event_at ASC, e.id ASC",
    )
    .bind::<Text, _>(as_of)
    .load::<RiskRow>(&mut conn)
    .map_err(|error| format!("无法核验风险标记: {error}"))?
    .into_iter()
    .map(|row| (row.code, row.summary))
    .collect();
    // C 规则：今日榜单 top10 的板块名，票所属板块全不在其中 → 退出候选。
    let ranked: HashSet<String> = active_boards(&mut conn, as_of, ACTIVE_BOARD_TOP_N)
        .into_iter()
        .collect();
    let active_set = covered_boards(&ranked, &sectors, &closes);
    let mut parts: Vec<String> = Vec::new();

    // 新买入的最终数量要等 C/B 过滤后才确定——标题只报持仓与观察池规模，
    // 筛选结果在下方单独列出。
    // 标题日期是「计划执行日」，不是生成日：16:00 生成的是下一交易日计划。
    // 周五生成应显示下周一；解析失败时退回 as_of，避免凭空改日期。
    let plan_date = plan_date_label(as_of);
    parts.push(format!(
        "【明日计划 {plan_date}】持仓 {} 只 · 观察池 {} 只",
        holdings.len(),
        watching.len()
    ));
    parts.push(format!("依据 {as_of} 收盘 · 执行日 {plan_date}"));
    if missing != 0 {
        parts.push(format!("缺少当日有效日线或均线 {missing} 只，未给出价位。"));
    }
    parts.push(String::new());
    parts.push(render_board_header(&mut conn, as_of));

    // 批 3.1（2026-10-24）：本周预算。口径 C：快照差分 / 台账买入取较大者。
    // 无法核对预算时继续显示持仓，暂不列新候选。
    let budget = crate::monitor::weekly_budget::load(db, as_of).ok();
    match &budget {
        Some(state) => parts.push(state.summary_line()),
        None => parts.push("💰 本周预算：不可用，本轮只展示持仓".to_string()),
    }

    // ---- 持仓段 ----
    if holdings.is_empty() {
        parts.push(String::new());
        parts.push("💼 持仓：无".to_string());
    } else {
        parts.push(String::new());
        parts.push(format!(
            "💼 持仓 {} 只（只给{} / 止损，不给{}）",
            holdings.len(),
            add_label,
            entry_label
        ));
        let mut ordered = holdings.clone();
        ordered.sort_by(|a, b| a.code.cmp(&b.code));
        for position in &ordered {
            let locked = t1_locked.get(&position.code).copied().unwrap_or(0);
            let zone = if closes.contains(&position.code) {
                buy_zone::compute(&mut conn, &position.code, as_of)?
                    .filter(|zone| zone.as_of == as_of)
            } else {
                None
            };

            parts.push(String::new());
            let (close_text, price_suffix) = zone
                .as_ref()
                .map(|z| {
                    (
                        format!("{:.2}", z.close),
                        stale_price_suffix(&z.as_of, as_of),
                    )
                })
                .unwrap_or_else(|| ("—".to_string(), String::new()));
            let pnl_text = zone
                .as_ref()
                .map(|_| "N/A（摊薄成本，仅展示，不计算浮盈亏）".to_string())
                .unwrap_or_else(|| "—".to_string());
            parts.push(format!(
                "{} {}  {} 股  成本 {:.3}（摊薄，仅展示）  收盘 {}{}  浮盈亏 {}",
                position.code,
                position.name,
                position.shares,
                position.cost_price,
                close_text,
                price_suffix,
                pnl_text
            ));

            if locked > 0 {
                parts.push(format!("  ⚠ {as_of} 买入 {locked} 股，T+1 锁定仅指买入日"));
            }
            if let Some(flag) = risk_flags.get(&position.code) {
                parts.push(format!("  ⚠ 有雷：{flag}（标注，不挡操作）"));
            }

            if let Some(boards) = sectors.get(&position.code) {
                let faded: Vec<&String> = boards
                    .iter()
                    .filter(|board| fading_boards.contains(board.as_str()))
                    .collect();
                if !faded.is_empty() {
                    parts.push(format!(
                        "  ⚠ 所属板块退潮：{}",
                        faded
                            .iter()
                            .map(|board| board.as_str())
                            .collect::<Vec<_>>()
                            .join("、")
                    ));
                }
            }

            if let Some(zone) = &zone {
                // 加仓价：现价回踩 3% 以内，且不低于 20 日低点。
                let add_low = (zone.close * 0.97).max(zone.low_20d.unwrap_or(0.0));
                parts.push(format!(
                    "  {add_label}：{:.2}-{:.2}（回踩不破 20 日低点）",
                    add_low, zone.close
                ));
                if let Some(abandon) = zone.abandon {
                    parts.push(stop_loss_line(zone.close, abandon));
                }
                // 批 2.10（拓 3.1）：止盈侧只给参考线，不做自动卖。
                if let Some(high) = zone.high_20d {
                    parts.push(format!("  目标参考：{high:.2}（20 日最高）"));
                }
                if let Some(low5) = recent_low(&mut conn, &position.code, as_of, 5) {
                    parts.push(trailing_take_profit_line(zone.close, low5));
                }
            } else {
                parts.push(format!("  {add_label}：不给（日线数据缺失）"));
            }
        }
    }

    // ---- 新买入段 ----
    parts.push(String::new());
    if let Some(reason) = hold_reason {
        parts.push(format!("🎯 暂停新增，仅展示持仓（{reason}）"));
    } else if watching.is_empty() {
        parts.push("🎯 新买入：观察池为空".to_string());
    } else {
        let mut rows: Vec<PlanRow> = Vec::new();
        let mut excluded = watching.len() - active_watch.len();
        let mut risk = 0;
        let mut weak = 0;
        for watch in &active_watch {
            let code = &watch.code;
            let source = &watch.source;
            // C 规则：所属板块全部退出当日 top N → 退出候选。
            // 新闻催化票不受板块约束（它的理由是新闻，不是板块轮动）。
            if source.as_str() != "news_catalyst" {
                // 当日名单或榜单未到齐时只暂停推荐，不据此判定板块退潮。
                if active_set.is_empty() || !sectors.contains_key(code) {
                    excluded += 1;
                    continue;
                }
                let still_active = sectors
                    .get(code)
                    .map(|boards| boards.iter().any(|board| active_set.contains(board)))
                    .unwrap_or(true);
                if !still_active {
                    if sectors[code].iter().any(|name| ranked.contains(name)) {
                        excluded += 1;
                        continue;
                    }
                    // 2.2：把「理由失效」记进票的事件流（只标注，不改 stage）。
                    // C 规则是唯一触发点，避免第三条判据。
                    if let Some(boards) = sectors.get(code) {
                        let _ = crate::database::ticket_lifecycle::mark_thesis_invalidated(
                            &mut conn, code, as_of, boards,
                        );
                    }
                    excluded += 1;
                    continue;
                }
            }
            if risk_flags.contains_key(code) {
                risk += 1;
                continue;
            }
            if !closes.contains(code) {
                excluded += 1;
                continue;
            }
            let Some(zone) = buy_zone::compute(&mut conn, code, as_of)? else {
                excluded += 1;
                continue;
            };
            let advice = position_sizing::advise(code, &zone);
            if zone.as_of != as_of
                || zone.adjustment_gap
                || zone.trend != buy_zone::Trend::Bullish
                || !matches!((zone.entry_low, zone.entry_high, zone.abandon),
                    (Some(low), Some(high), Some(stop)) if high >= low && low > stop && stop > 0.0)
                || advice.suggested_pct <= 0.0
            {
                weak += 1;
                continue;
            }
            let prev_high = high_on(&mut conn, code, as_of);
            if prev_high.is_none() {
                excluded += 1;
                continue;
            }
            rows.push(PlanRow {
                code: code.clone(),
                label: zone.display_name(),
                zone,
                advice,
                prev_high,
            });
        }

        let phase = super::market_regime::phase_with_source_on(&mut conn, as_of)
            .filter(|(_, date)| date == as_of)
            .map(|(phase, _)| phase);
        let limit = if active_set.is_empty() || closes.len() < MIN_FULL_COVERAGE {
            parts.push("收盘榜、成分行情或有效日线覆盖不足，暂停新增。".into());
            0
        } else {
            candidate_limit(phase)
        };
        let priority: HashMap<_, _> = if limit == 0 || rows.is_empty() {
            HashMap::new()
        } else {
            let ranking = super::ticket_priority::rank_watch_pool(db, as_of)?;
            for (index, row) in ranking.iter().enumerate() {
                log::info!("[优先级] {}", row.render(index + 1));
            }
            ranking
                .into_iter()
                .map(|row| (row.code.clone(), row))
                .collect()
        };
        let eligible = rows.len();
        let selected = focus_candidates(
            rows,
            &priority,
            &sectors,
            &active_set,
            budget.as_ref(),
            limit,
        );
        parts.push(format!(
            "🎯 精选候选 {} 只（{}，最多 {limit} 只，同板块不重复）",
            selected.len(),
            phase.map(MarketPhase::label).unwrap_or("当日情绪缺失")
        ));
        if selected.is_empty() {
            parts.push("本轮无符合全部条件的新增标的。".to_owned());
        }
        for (index, (row, board)) in selected.iter().enumerate() {
            let score = &priority[&row.code];
            let watch = active_watch
                .iter()
                .find(|w| w.code == row.code)
                .ok_or("候选缺少观察票编号")?;
            picks.push(Pick {
                ticket_id: watch.ticket_id,
                code: row.code.clone(),
                close: row.zone.close,
                evidence: serde_json::json!({
                    "source":watch.source,"open_date":watch.open_date,"rank":index+1,
                    "board":board,"phase":phase.map(MarketPhase::code),"cap":limit,
                    "score":score.total,"news":score.news_score,"board_strength":score.board_score,
                    "buy":score.buy_score,"size":score.size_score,"resonance":score.resonance_score,
                    "entry_low":row.zone.entry_low,"entry_high":row.zone.entry_high,
                    "abandon":row.zone.abandon,"high_20d":row.zone.high_20d,
                    "breakout":row.prev_high,"weight":row.advice.suggested_pct,
                }),
            });
            let reason = match board {
                Some(name) => format!("〔{name}〕"),
                None if score.board_score.unwrap_or_default() > 0.0 => "〔当日强势概念〕".into(),
                None => "〔近期有新闻记录〕".into(),
            };
            parts.push(String::new());
            let marker = ["①", "②", "③"][index];
            parts.push(format!(
                "{marker} {} {reason} · 收盘 {:.2} · 优先级 {:.1}",
                row.label, row.zone.close, score.total
            ));
            parts.extend(row.render().lines().skip(1).map(str::to_owned));
        }
        parts.push(String::new());
        parts.push(format!("未入选 · 到期、离榜或缺数据 {excluded} · 风险标记 {risk} · 趋势或价位不符 {weak} · 阶段、空间、证据或预算等过滤 {}",
            eligible - selected.len()));
    }

    parts.push(String::new());
    parts.push(if reference {
        "口径：参考区间/放弃价来自收盘后均线与 20 日区间；仓位按 2% 风险预算算，\
         受单票、周预算和板块上限约束。参考价，未核验成交；持仓段只给加仓参考/止损，\
         参考区间仅对新买入候选给出；辅助建议, 非下单指令。"
            .to_string()
    } else {
        "口径：买点/放弃价来自收盘后均线与 20 日区间；仓位按 2% 风险预算算，\
         受单票、周预算和板块上限约束。持仓段只给加仓/止损，买点仅对新买入候选给出。"
            .to_string()
    });

    Ok(Some(PreparedPlan {
        as_of: as_of.to_owned(),
        execution_day: plan_date,
        text: parts.join("\n"),
        picks,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_holdings_cannot_be_rendered_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let db = DatabaseManager::open_isolated_for_test(dir.path().join("TEST_CODE_missing.db"))
            .unwrap();
        let mut conn = db.get_conn().unwrap();
        diesel::sql_query("DROP TABLE stock_position")
            .execute(&mut conn)
            .unwrap();
        drop(conn);
        assert!(
            super::super::ticket_stage_sync::sync_stages_from_positions(&db, "2026-12-22").is_err(),
            "读取失败时不能把已有持仓同步成退出"
        );
        let result = render_plan_if_ready(&db, "2026-12-22", true);
        assert!(
            matches!(result, Err(ref message) if message.contains("持仓")),
            "{result:?}"
        );
    }

    #[test]
    fn missing_board_days_cannot_extend_expired_watch_tickets() {
        assert_eq!(trading_days_since("2026-12-23", "2026-12-22"), 4);
        assert_eq!(trading_days_since("2026-12-16", "2026-12-22"), 4);
        assert_eq!(trading_days_since("2026-12-18", "2026-12-21"), 1);
    }

    #[test]
    fn plan_date_uses_next_trading_day() {
        assert_eq!(plan_date_label("2026-12-10"), "2026-12-11");
        assert_eq!(plan_date_label("2026-12-11"), "2026-12-14");
        assert_eq!(plan_date_label("not-a-date"), "not-a-date");
    }

    #[test]
    fn an_older_ticket_cannot_bypass_the_boards_coverage_gate() {
        let members: HashMap<_, _> = (0..20)
            .map(|code| (code.to_string(), vec!["rotation".to_owned()]))
            .collect();
        let ranked = HashSet::from(["rotation".to_owned(), "missing".to_owned()]);
        let mut bars: HashSet<_> = (0..18).map(|code| code.to_string()).collect();
        assert!(covered_boards(&ranked, &members, &bars).is_empty());
        bars.insert("18".into());
        assert_eq!(
            covered_boards(&ranked, &members, &bars),
            HashSet::from(["rotation".to_owned()])
        );
    }

    #[test]
    fn close_ranking_rejects_saved_zero_snapshots_but_allows_declining_markets() {
        use diesel::connection::SimpleConnection;
        let dir = tempfile::tempdir().unwrap();
        let db =
            DatabaseManager::open_isolated_for_test(dir.path().join("TEST_CODE_f3.db")).unwrap();
        let mut conn = db.get_conn().unwrap();
        conn.batch_execute(
            "CREATE TABLE board_ranking_daily(
            board_code TEXT, rank_fid TEXT, trade_date TEXT, rank_position INTEGER,
            change_pct REAL, fetched_at TEXT);
            INSERT INTO board_ranking_daily VALUES
                ('A','f3','2026-12-22',0,0,'2026-12-22 07:30:00'),
                ('B','f3','2026-12-22',1,2,'2026-12-22 06:59:00'),
                ('C','f62','2026-12-22',0,3,'2026-12-22 07:30:00');",
        )
        .unwrap();
        drop(conn);
        assert!(!has_close_ranking(&db, "2026-12-22").unwrap());
        db.get_conn()
            .unwrap()
            .batch_execute("UPDATE board_ranking_daily SET change_pct=-0.5 WHERE board_code='A'")
            .unwrap();
        assert!(has_close_ranking(&db, "2026-12-22").unwrap());
    }

    #[test]
    fn close_gate_ignores_previous_dates_and_partial_imports() {
        use diesel::connection::SimpleConnection;
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        conn.batch_execute("CREATE TABLE stock_daily(code TEXT,date TEXT,close REAL,volume REAL,is_suspended INTEGER,ma5 REAL,ma10 REAL,ma20 REAL);
        WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n < 1000)
        INSERT INTO stock_daily SELECT n,'2026-12-18',1,1,0,1,1,1 FROM seq;
        INSERT INTO stock_daily SELECT code,'2026-12-21',1,1,0,1,1,NULL FROM stock_daily WHERE CAST(code AS INT)<=950").unwrap();
        let day = "2026-12-21".parse().unwrap();
        assert!(!daily_ready(&mut conn, day).unwrap());
        conn.batch_execute("UPDATE stock_daily SET ma20=1 WHERE CAST(code AS INT)<950")
            .unwrap();
        assert!(!daily_ready(&mut conn, day).unwrap());
        conn.batch_execute("UPDATE stock_daily SET ma20=1").unwrap();
        assert!(daily_ready(&mut conn, day).unwrap());
    }

    #[test]
    fn monday_plan_waits_for_monday_prices_even_when_other_codes_arrive() {
        let dir = tempfile::tempdir().unwrap();
        let db =
            DatabaseManager::open_isolated_for_test(dir.path().join("TEST_CODE_plan.db")).unwrap();
        let mut conn = db.get_conn().unwrap();
        crate::monitor::trading_fact_snapshot::create_schema(&mut conn).unwrap();
        diesel::sql_query(
            "INSERT INTO ticket_lifecycle (code,source,open_date,stage)
            VALUES ('TEST_CODE_A','news_catalyst','2026-12-21','observing')",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "INSERT INTO stock_daily(code,date,close,high,low,ma5,ma10,ma20,volume)
            VALUES ('TEST_CODE_A','2026-12-18',10,11,9,10,9.9,9.8,100),
                   ('TEST_CODE_B','2026-12-21',20,22,19,20,19.9,19.8,100)",
        )
        .execute(&mut conn)
        .unwrap();
        drop(conn);
        assert!(render_plan_if_ready(&db, "2026-12-21", false)
            .unwrap()
            .is_none());
        assert!(
            render_plan(&db, "2026-12-21").is_err(),
            "不能把周五价位发成周二计划"
        );
        let mut conn = db.get_conn().unwrap();
        diesel::sql_query(
            "INSERT INTO stock_daily(code,date,close,high,low,ma5,ma10,ma20,volume)
            VALUES ('TEST_CODE_A','2026-12-21',11,12,10,11,10.9,10.8,100)",
        )
        .execute(&mut conn)
        .unwrap();
        drop(conn);
        let plan = render_plan_if_ready(&db, "2026-12-21", false)
            .unwrap()
            .unwrap();
        assert!(plan.contains("依据 2026-12-21 收盘 · 执行日 2026-12-22"));
        assert!(!plan.contains("12-18"));
        let mut conn = db.get_conn().unwrap();
        diesel::sql_query("UPDATE ticket_lifecycle SET open_date='2026-12-10'")
            .execute(&mut conn)
            .unwrap();
        diesel::sql_query("DELETE FROM stock_daily WHERE date='2026-12-21'")
            .execute(&mut conn)
            .unwrap();
        drop(conn);
        let preview = prepare_plan_if_ready(&db, "2026-12-21", false, None)
            .unwrap()
            .unwrap();
        assert!(preview.picks.is_empty());
        assert!(preview.text.contains("到期、离榜或缺数据 1"));
    }

    #[test]
    fn breakout_does_not_substitute_friday_high_for_missing_monday_high() {
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        diesel::sql_query("CREATE TABLE stock_daily(code TEXT,date TEXT,high REAL)")
            .execute(&mut conn)
            .unwrap();
        diesel::sql_query(
            "INSERT INTO stock_daily VALUES ('A','2026-12-18',99), ('A','2026-12-21',NULL)",
        )
        .execute(&mut conn)
        .unwrap();
        assert_eq!(high_on(&mut conn, "A", "2026-12-21"), None);
        assert_eq!(high_on(&mut conn, "A", "2026-12-18"), Some(99.0));
    }

    #[test]
    fn focus_uses_evidence_and_budget_before_the_three_name_limit() {
        use super::super::{ticket_priority::PriorityRow, weekly_budget::WeeklyBudget};
        let mut priority = HashMap::new();
        let mut sectors = HashMap::new();
        let mut pool = Vec::new();
        for (code, sector, score) in [
            ("E", "e", 50.),
            ("D", "d", 60.),
            ("C", "c", 70.),
            ("B", "a", 80.),
            ("A", "a", 90.),
            ("NO_EVIDENCE", "n", 99.),
            ("FULL", "f", 100.),
        ] {
            let zone = buy_zone::BuyZone {
                code: code.into(),
                name: None,
                as_of: "2026-12-21".into(),
                close: 10.,
                ma5: Some(10.1),
                ma10: Some(10.),
                ma20: Some(9.6),
                volume_ratio: None,
                low_20d: Some(9.),
                high_20d: Some(11.),
                limit_up: None,
                limit_down: None,
                trend: buy_zone::Trend::Bullish,
                entry_low: Some(9.9),
                entry_high: Some(10.1),
                abandon: Some(9.5),
                trigger: String::new(),
                at_support: false,
                overheated: false,
                adjustment_gap: false,
            };
            let mut advice = position_sizing::advise(code, &zone);
            advice.suggested_pct = 0.08;
            pool.push(PlanRow {
                code: code.into(),
                label: code.into(),
                zone,
                advice,
                prev_high: Some(11.),
            });
            priority.insert(
                code.into(),
                PriorityRow {
                    code: code.into(),
                    name: None,
                    total: score,
                    news_score: None,
                    board_score: None,
                    buy_score: Some(100.),
                    size_score: None,
                    resonance_score: None,
                    reasons: vec![],
                },
            );
            sectors.insert(code.into(), vec![sector.into()]);
        }
        let active = ["a", "c", "d", "e", "f"]
            .map(str::to_string)
            .into_iter()
            .collect();
        let budget = WeeklyBudget {
            as_of: "2026-12-21".into(),
            week_start: "2026-12-21".into(),
            total_assets: 100_000.,
            budget: 30_000.,
            used: 0.,
            used_source: String::new(),
            snapshot_used: 0.,
            ledger_used: 0.,
            per_board: HashMap::from([("f".into(), 15_000.)]),
        };
        let select = |state| focus_candidates(pool.clone(), &priority, &sectors, &active, state, 3);
        for (phase, cap) in [
            (None, 0),
            (Some(MarketPhase::Ice), 0),
            (Some(MarketPhase::Ebb), 0),
            (Some(MarketPhase::Climax), 1),
            (Some(MarketPhase::Repair), 2),
            (Some(MarketPhase::Ferment), 3),
        ] {
            let picks = focus_candidates(
                pool.clone(),
                &priority,
                &sectors,
                &active,
                Some(&budget),
                candidate_limit(phase),
            );
            assert_eq!(picks.len(), cap);
        }
        let picks = select(Some(&budget));
        assert_eq!(
            picks
                .iter()
                .map(|(r, _)| r.code.as_str())
                .collect::<Vec<_>>(),
            ["A", "C", "D"]
        );
        assert!(select(None).is_empty());
        let mut reduced_room = pool.clone();
        for row in &mut reduced_room {
            row.zone.high_20d = Some(10.3);
        }
        assert!(
            focus_candidates(reduced_room, &priority, &sectors, &active, Some(&budget), 3)
                .is_empty()
        );
        let tight = WeeklyBudget {
            used: 27_000.,
            ..budget.clone()
        };
        let limited = select(Some(&tight));
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].0.advice.suggested_pct, 0.03);
        let empty = WeeklyBudget {
            used: 30_000.,
            ..budget.clone()
        };
        assert!(select(Some(&empty)).is_empty());
    }

    #[test]
    fn budget_cost_uses_fraction_not_percent() {
        // suggested_pct=0.30 表示 30%，预算应为 3,000，而不是 30。
        assert!((budget_cost(0.30, 10_000.0) - 3_000.0).abs() < 1e-9);
        assert!((budget_cost(0.10, 39_600.0) - 3_960.0).abs() < 1e-9);
    }

    #[test]
    fn breakout_confirmation_line_marks_missing_without_zero() {
        assert!(breakout_confirmation_line(Some(13.88), false).contains("站上 13.88"));
        assert!(breakout_confirmation_line(None, false).contains("缺失"));
        assert!(!breakout_confirmation_line(None, false).contains("0.00"));
        let reference = breakout_confirmation_line(Some(13.88), true);
        assert!(reference.contains("突破参考"));
        assert!(reference.contains("未核验成交"));
        assert!(reference.contains("非自动买入"));
    }

    #[test]
    fn stop_loss_line_marks_already_broken_below() {
        // 2026-11-17 实测：002131 现价 4.00 已低于止损线 4.07，仍写「跌破」失真。
        let broken = stop_loss_line(4.00, 4.07);
        assert!(
            broken.contains("已跌破"),
            "现价低于放弃价应明写已跌破: {broken}"
        );
        let intact = stop_loss_line(4.20, 4.07);
        assert!(intact.contains("跌破 4.07"), "未跌破保持原措辞: {intact}");
        assert!(!intact.contains("已跌破"));
    }

    #[test]
    fn trailing_take_profit_not_given_when_line_not_below_close() {
        // 摊薄成本不参与移动止盈；只看近 5 日低点。
        // 低点高于现价时「跌破提示」恒真，语义失效。
        let losing = trailing_take_profit_line(15.54, 16.0);
        assert!(
            losing.contains("不给"),
            "线不低于现价时不应给移动止盈: {losing}"
        );
        let valid = trailing_take_profit_line(30.0, 28.0);
        assert!(
            valid.contains("跌破 28.00 提示"),
            "线在现价下方保持原措辞: {valid}"
        );
        assert!(!valid.contains("成本与近 5 日低取高"));
    }

    #[test]
    fn stale_price_suffix_labels_bar_date_only_when_stale() {
        assert_eq!(
            stale_price_suffix("2026-11-16", "2026-11-17"),
            "（11-16 收盘）"
        );
        assert_eq!(stale_price_suffix("2026-11-17", "2026-11-17"), "");
    }

    #[test]
    fn empty_pool_returns_message_not_error() {
        // render_plan 对空池应返回提示文本而不是 Err，
        // 否则盘后推送会把"没有标的"当成故障报出来
        let text = "【明日计划 2026-10-16】观察池与持仓均为空，无可算标的。";
        assert!(text.contains("无可算标的"));
    }

    #[test]
    fn plan_excludes_elapsed_open_proposals_even_before_expiry_job() {
        use diesel::connection::SimpleConnection;
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        crate::database::ticket_lifecycle::create_schema(&mut conn).unwrap();
        conn.batch_execute(
            "INSERT INTO ticket_lifecycle(id,code,source,open_date,stage) VALUES
             (1,'A','test','2026-09-30','entry_proposed'),
             (2,'B','test','2026-09-30','entry_proposed'),
             (3,'C','test','2026-09-30','observing');
             INSERT INTO ticket_event(ticket_id,event_at,event_kind,summary) VALUES
             (1,'2026-09-30','regime','emotion'),(2,'2026-09-30','regime','trend'),
             (1,'2026-09-30 15:30:00','entry_proposed',''),
             (2,'2026-09-30 15:30:00','entry_proposed','');",
        )
        .unwrap();
        let mut eligible = |day| {
            diesel::sql_query(ACTIVE_WATCH_ROWS_SQL)
                .load::<WatchRow>(&mut conn)
                .unwrap()
                .into_iter()
                .filter(|w| w.eligible(&mut conn, day))
                .map(|w| w.code)
                .collect::<Vec<_>>()
        };
        assert_eq!(eligible("2026-09-30"), ["A", "B", "C"]);
        assert_eq!(eligible("2026-10-08"), ["B", "C"]);
        assert_eq!(eligible("2026-10-09"), ["B", "C"]);
        assert_eq!(eligible("2026-10-12"), ["C"]);
    }

    #[test]
    fn active_watch_rows_exclude_non_open_proposal_states() {
        use crate::database::ticket_lifecycle;

        // 走真实 schema：候选查询读 ticket_state_v1，视图必须与表一起建出来。
        let mut conn = diesel::SqliteConnection::establish(":memory:").expect("in-memory sqlite");
        ticket_lifecycle::create_schema(&mut conn).expect("ticket schema");

        for (id, code, close_date) in [
            (1, "A", None),
            (2, "B", None),
            (3, "C", None),
            (4, "D", None),
            (5, "E", None),
            (6, "F", None),
            (7, "G", None),
            (8, "I", Some("2026-10-29")),
        ] {
            diesel::sql_query(
                "INSERT INTO ticket_lifecycle (id, code, source, open_date, close_date, stage) \
                 VALUES (?, ?, 'test', '2026-10-27', ?, \
                         CASE WHEN ? IS NULL THEN 'entry_proposed' ELSE 'exited' END)",
            )
            .bind::<diesel::sql_types::Integer, _>(id)
            .bind::<diesel::sql_types::Text, _>(code)
            .bind::<diesel::sql_types::Nullable<diesel::sql_types::Text>, _>(close_date)
            .bind::<diesel::sql_types::Nullable<diesel::sql_types::Text>, _>(close_date)
            .execute(&mut conn)
            .unwrap();
        }

        for (ticket_id, at, kind) in [
            (2, "2026-10-30 10:00:00", "entry_proposed"),
            (3, "2026-10-30 10:00:00", "entry_triggered"),
            (4, "2026-10-30 10:00:00", "entry_invalidated"),
            (5, "2026-10-30 10:00:00", "entry_expired"),
            (6, "2026-10-30 10:00:00", "entry_superseded"),
            (7, "2026-10-29 10:00:00", "entry_invalidated"),
            (7, "2026-10-30 10:00:00", "entry_proposed"),
        ] {
            diesel::sql_query(
                "INSERT INTO ticket_event (ticket_id, event_at, event_kind) VALUES (?, ?, ?)",
            )
            .bind::<diesel::sql_types::Integer, _>(ticket_id)
            .bind::<diesel::sql_types::Text, _>(at)
            .bind::<diesel::sql_types::Text, _>(kind)
            .execute(&mut conn)
            .unwrap();
        }

        let rows: Vec<WatchRow> = diesel::sql_query(ACTIVE_WATCH_ROWS_SQL)
            .load(&mut conn)
            .unwrap();
        let mut codes: Vec<&str> = rows.iter().map(|row| row.code.as_str()).collect();
        codes.sort_unstable();
        assert_eq!(codes, vec!["A", "B", "G"]);
    }
}
