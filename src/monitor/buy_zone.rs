//! P2 可买价（按票, 2026-10-17）。
//!
//! ## 输入（全部来自已有数据，不引入新的外部依赖）
//!
//! - `stock_daily`：最近收盘、ma5/ma10/ma20、volume_ratio、最近 30 天 high/low
//! - `trading_fact_snapshot`：当日涨跌停价（仅观测快照日有值，可能为 NULL）
//!
//! ## 输出结构
//!
//! 每只票三句话：**现在什么位置** → **在什么区间买** → **什么情况放弃**。
//!
//! ## 判定规则（写死在代码里，便于复核）
//!
//! 趋势：ma5>ma10>ma20 多头 / ma5<ma10<ma20 空头 / 其余纠缠 / 缺值未知
//!
//! 买点区间：
//! - 多头：回踩 ma10 附近 `[ma10*0.99, ma10*1.01]`
//! - 空头或纠缠：`[close*0.98, min(close*1.01, ma5)]`，并要求"站上 ma5"
//! - 已跌破 ma20 且为空头排列：不给买点区间（只给"观察"）
//!
//! 放弃价：
//! - 多头：`max(ma20, 20日低)` 的 0.99 倍（破 ma20 或破平台都算错）
//! - 空头/纠缠：`20日低 * 0.99`
//! - 若有跌停价且低于上述值，取跌停价下方（跌停是理论底，破不了更不该追）
//!
//! ## 为什么不给"必买价"
//!
//! 技术指标只能给出**概率性的位置判断**，任何单一价位都不是保证。这里给的是
//! "在这个区间内、且满足触发条件时才有意义"，而不是一个精确点位。

use diesel::prelude::*;
use diesel::sql_types::{Double, Nullable, Text};

use crate::monitor::corporate_action_guard;

const LOOKBACK_DAYS: i64 = 30;
const SUPPORT_WINDOW: usize = 20;

/// 三道超买门：任一命中就不给买点（2026-10-17 由 601811 三连板暴露）。
///
/// 601811 当时 close=28.14 / ma5=24.22（偏离 +16.2%）/ 近 5 日 +34.5% / 三连板封死，
/// 原规则仍给"回踩 ma10 22.1 买" —— 等于要求等一个 22% 的崩盘，或去涨停板上追。
const MAX_DEVIATION_FROM_MA5: f64 = 0.10;
const MAX_GAIN_5D: f64 = 0.25;
const MIN_LIMIT_UP_STREAK_TO_SKIP: usize = 3;
/// 涨停判定阈值（pct_chg 是百分数）。2026-10-23 批 1.2 改按板分档：
/// 20cm 板（300/301/688/689）19.5%、其余 9.85%，与 `ticket_regime::limit_up_pct` 同源。
/// 原 9.8 会把 20cm 板 +10% 的普通上涨计成涨停，连板数虚高 → 超买门误杀。
fn limit_up_threshold(code: &str) -> f64 {
    crate::monitor::ticket_regime::limit_up_pct(code)
}

/// 单根日线是否涨停：精确涨停价优先，缺失才用 pct + 板分阈值。
fn bar_is_limit_up(
    close: Option<f64>,
    pct_chg: Option<f64>,
    limit_up_price: Option<f64>,
    threshold: f64,
) -> bool {
    match limit_up_price.filter(|value| *value > 0.0) {
        Some(limit_up) => close
            .map(|close| close >= limit_up - 0.005)
            .unwrap_or(false),
        None => pct_chg.map(|value| value >= threshold).unwrap_or(false),
    }
}

/// 从 `stock_daily` 按连续涨停重算某票在 `as_of`（含）之前的连板数。
///
/// 这是 P01 展示用的真值口径：不能读 `limit_up_pool_daily.streak`，因为那张表
/// 只是上游 `LimitPoolEntry.streak` 的转存，且按代码取最近一条会拿到断板前的
/// 陈旧值。这里只取 `as_of` 当日及之前最近的日线，遇到第一根非涨停即停止。
/// `None` 表示没有日线数据；`Some(0)` 表示有日线但当前不在连板。
pub fn limit_up_streak_before(
    conn: &mut SqliteConnection,
    code: &str,
    as_of: &str,
) -> Result<Option<u32>, String> {
    #[derive(QueryableByName)]
    struct StreakBar {
        #[diesel(sql_type = Nullable<Double>)]
        close: Option<f64>,
        #[diesel(sql_type = Nullable<Double>)]
        pct_chg: Option<f64>,
        #[diesel(sql_type = Nullable<Double>)]
        limit_up_price: Option<f64>,
    }
    let bars: Vec<StreakBar> = diesel::sql_query(
        "SELECT d.close, d.pct_chg, f.limit_up AS limit_up_price \
           FROM stock_daily d \
           LEFT JOIN trading_fact_snapshot f \
             ON f.code = d.code AND f.trade_date = d.date \
          WHERE d.code = ? AND d.date <= ? \
          ORDER BY d.date DESC LIMIT ?",
    )
    .bind::<Text, _>(code)
    .bind::<Text, _>(as_of)
    .bind::<diesel::sql_types::BigInt, _>(LOOKBACK_DAYS)
    .load(conn)
    .map_err(|e| format!("{code} 读取连板日线失败: {e}"))?;
    if bars.is_empty() {
        return Ok(None);
    }
    let threshold = limit_up_threshold(code);
    let streak = bars
        .iter()
        .take_while(|row| bar_is_limit_up(row.close, row.pct_chg, row.limit_up_price, threshold))
        .count();
    Ok(Some(streak as u32))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trend {
    Bullish,
    Bearish,
    Tangled,
    Unknown,
}

impl Trend {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Trend::Bullish => "多头排列",
            Trend::Bearish => "空头排列",
            Trend::Tangled => "均线纠缠",
            Trend::Unknown => "均线不全",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BuyZone {
    pub code: String,
    /// 股票名称。查不到就是 None —— 不编造（BR-222），显示时只出代码。
    pub name: Option<String>,
    pub as_of: String,
    pub close: f64,
    pub ma5: Option<f64>,
    pub ma10: Option<f64>,
    pub ma20: Option<f64>,
    pub volume_ratio: Option<f64>,
    pub low_20d: Option<f64>,
    pub high_20d: Option<f64>,
    pub limit_up: Option<f64>,
    pub limit_down: Option<f64>,
    pub trend: Trend,
    pub entry_low: Option<f64>,
    pub entry_high: Option<f64>,
    pub abandon: Option<f64>,
    pub trigger: String,
    /// 是否因为"已在 20 日低附近"而不给买点（区别于"数据不足"）
    pub at_support: bool,
    /// 是否因为超买/异动（连板 / 近5日涨幅 / 偏离 ma5）而不给买点
    pub overheated: bool,
    /// 回看窗口内存在公司行动；未复权 MA/ATR 可能失真。
    pub adjustment_gap: bool,
}

fn classify(ma5: Option<f64>, ma10: Option<f64>, ma20: Option<f64>) -> Trend {
    match (ma5, ma10, ma20) {
        (Some(a), Some(b), Some(c)) if a > b && b > c => Trend::Bullish,
        (Some(a), Some(b), Some(c)) if a < b && b < c => Trend::Bearish,
        (Some(_), Some(_), Some(_)) => Trend::Tangled,
        _ => Trend::Unknown,
    }
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// 查股票名称：按可信度依次查多张表，都没有就返回 None（不编造，BR-222）。
///
/// 为什么不是一个统一的股票主表：库里没有这张表。名称只散落在
/// 持仓、持仓快照、推送记录、催化剂观察里，所以按"离当前状态最近"的顺序查。
/// 2026-12-08：增 stock_name 缓存表（竞价采集写入的权威 code→name），
/// 覆盖板块轮动新票——它们不在持仓/推送/F10 里，此前突破/观察池只能显代码。
pub fn resolve_name(conn: &mut SqliteConnection, code: &str) -> Option<String> {
    const SOURCES: [&str; 5] = [
        "stock_position",
        "user_position_snapshot_item",
        "pushed_stocks",
        "stock_name",
        "catalyst_watchlist_daily",
    ];
    latest_stored_name(conn, code, &SOURCES).or_else(|| name_from_f10(conn, code))
}

/// 仅传入代码中固定的来源表，按调用方指定的优先级取最近的非空名称。
pub(super) fn latest_stored_name(
    conn: &mut SqliteConnection,
    code: &str,
    sources: &[&'static str],
) -> Option<String> {
    #[derive(QueryableByName)]
    struct NameRow {
        #[diesel(sql_type = Text)]
        name: String,
    }
    for table in sources {
        let sql = format!(
            "SELECT name FROM {table} \
             WHERE code = ? AND name IS NOT NULL AND name <> '' \
             ORDER BY rowid DESC LIMIT 1"
        );
        if let Ok(row) = diesel::sql_query(sql)
            .bind::<Text, _>(code)
            .get_result::<NameRow>(conn)
        {
            return Some(row.name);
        }
    }
    None
}

/// 缓存竞价采集的股票名称（权威 code→name），供 resolve_name 覆盖板块轮动新票。
/// 空名/名==代码 不写（不编造，BR-222）。
pub fn cache_stock_name(conn: &mut SqliteConnection, code: &str, name: &str) {
    cache_stock_names(conn, &[(code.to_owned(), name.to_owned())]);
}

/// 批量缓存名称：建表一次、单事务写入，避免 09:25 逐票 DDL/自动提交。
/// 空名/名==代码跳过（不编造，BR-222）；失败只记日志，不阻断竞价定价。
pub fn cache_stock_names(conn: &mut SqliteConnection, rows: &[(String, String)]) {
    let rows: Vec<(&str, &str)> = rows
        .iter()
        .map(|(code, name)| (code.as_str(), name.trim()))
        .filter(|(code, name)| !name.is_empty() && *name != *code)
        .collect();
    if rows.is_empty() {
        return;
    }
    if let Err(error) = diesel::sql_query(
        "CREATE TABLE IF NOT EXISTS stock_name \
         (code TEXT PRIMARY KEY, name TEXT NOT NULL, updated_at TEXT NOT NULL)",
    )
    .execute(conn)
    {
        log::warn!("[stock_name] 建表失败: {error}");
        return;
    }
    let now = chrono::Local::now().to_rfc3339();
    if let Err(error) = conn.transaction::<(), diesel::result::Error, _>(|conn| {
        for (code, name) in &rows {
            diesel::sql_query(
                "INSERT OR REPLACE INTO stock_name (code, name, updated_at) VALUES (?1, ?2, ?3)",
            )
            .bind::<Text, _>(*code)
            .bind::<Text, _>(*name)
            .bind::<Text, _>(&now)
            .execute(conn)?;
        }
        Ok(())
    }) {
        log::warn!("[stock_name] 批量缓存失败: {error}");
    }
}

/// 从 `stock_f10_profile.content` 头部解析股票名称。
///
/// 格式固定为 `◇{code} {name} 更新日期：…◇`；解析不出来就返回 None，
/// 由调用方退回「只显代码」。
fn name_from_f10(conn: &mut SqliteConnection, code: &str) -> Option<String> {
    #[derive(QueryableByName)]
    struct ContentRow {
        #[diesel(sql_type = Text)]
        content: String,
    }
    let row: ContentRow = diesel::sql_query(
        "SELECT content FROM stock_f10_profile WHERE code = ? \
         ORDER BY fetched_at DESC LIMIT 1",
    )
    .bind::<Text, _>(code)
    .get_result(conn)
    .ok()?;

    let marker = format!("◇{code} ");
    let start = row.content.find(&marker)? + marker.len();
    let rest = &row.content[start..];
    let end = rest.find(" 更新日期").or_else(|| rest.find('◇'))?;
    let name = rest[..end].trim();
    if name.is_empty() || name.len() > 12 {
        // 超过 12 字基本是解析错行（F10 正文里还有别的 ◇ 标记），宁可不填
        return None;
    }
    Some(name.to_string())
}

/// 买点计算（默认保留超买门）。
pub fn compute(
    conn: &mut SqliteConnection,
    code: &str,
    as_of: &str,
) -> Result<Option<BuyZone>, String> {
    compute_with_options(conn, code, as_of, false)
}

/// 买点计算，可指定是否豁免超买门。
///
/// `allow_overheat` 只给情绪型票用（D1，2026-11-07）：超买门命中时不清空
/// `entry_low/entry_high`，仍按趋势分支给区间；`overheated` 标记保留，便于计数。
pub fn compute_with_options(
    conn: &mut SqliteConnection,
    code: &str,
    as_of: &str,
    allow_overheat: bool,
) -> Result<Option<BuyZone>, String> {
    #[derive(QueryableByName)]
    struct BarRow {
        #[diesel(sql_type = Text)]
        date: String,
        #[diesel(sql_type = Nullable<Double>)]
        close: Option<f64>,
        #[diesel(sql_type = Nullable<Double>)]
        high: Option<f64>,
        #[diesel(sql_type = Nullable<Double>)]
        low: Option<f64>,
        #[diesel(sql_type = Nullable<Double>)]
        ma5: Option<f64>,
        #[diesel(sql_type = Nullable<Double>)]
        ma10: Option<f64>,
        #[diesel(sql_type = Nullable<Double>)]
        ma20: Option<f64>,
        #[diesel(sql_type = Nullable<Double>)]
        volume_ratio: Option<f64>,
        #[diesel(sql_type = Nullable<Double>)]
        pct_chg: Option<f64>,
        #[diesel(sql_type = Nullable<Double>)]
        limit_up_price: Option<f64>,
    }

    let bars: Vec<BarRow> = diesel::sql_query(
        "SELECT d.date, d.close, d.high, d.low, d.ma5, d.ma10, d.ma20, d.volume_ratio, \
                d.pct_chg, f.limit_up AS limit_up_price \
           FROM stock_daily d \
           LEFT JOIN trading_fact_snapshot f \
             ON f.code = d.code AND f.trade_date = d.date \
          WHERE d.code = ? AND d.date <= ? \
          ORDER BY d.date DESC LIMIT ?",
    )
    .bind::<Text, _>(code)
    .bind::<Text, _>(as_of)
    .bind::<diesel::sql_types::BigInt, _>(LOOKBACK_DAYS)
    .load(conn)
    .map_err(|e| format!("{code} 读取日线失败: {e}"))?;

    let latest = match bars.first() {
        Some(row) => row,
        None => return Ok(None),
    };
    let close = match latest.close {
        Some(value) => value,
        None => return Ok(None),
    };

    let window = &bars[..bars.len().min(SUPPORT_WINDOW)];
    let low_20d =
        window
            .iter()
            .filter_map(|row| row.low)
            .fold(None::<f64>, |acc, value| match acc {
                Some(current) => Some(current.min(value)),
                None => Some(value),
            });
    let high_20d =
        window
            .iter()
            .filter_map(|row| row.high)
            .fold(None::<f64>, |acc, value| match acc {
                Some(current) => Some(current.max(value)),
                None => Some(value),
            });

    #[derive(QueryableByName)]
    struct BandRow {
        #[diesel(sql_type = Nullable<Double>)]
        limit_up: Option<f64>,
        #[diesel(sql_type = Nullable<Double>)]
        limit_down: Option<f64>,
    }
    let band: Option<BandRow> = diesel::sql_query(
        "SELECT limit_up, limit_down FROM trading_fact_snapshot \
         WHERE code = ? AND trade_date = ?",
    )
    .bind::<Text, _>(code)
    .bind::<Text, _>(as_of)
    .get_result(conn)
    .ok();

    let trend = classify(latest.ma5, latest.ma10, latest.ma20);

    // ---- 三道超买门（2026-10-17 由 601811 三连板暴露）----
    // 连板：从最新往前数连续涨停。优先用该日精确涨停价（覆盖 ST 5%），
    // 没有该日 facts 才回退到 pct_chg + 板分阈值。
    let limit_up_gate = limit_up_threshold(code);
    let limit_up_streak = bars
        .iter()
        .take_while(|row| {
            bar_is_limit_up(row.close, row.pct_chg, row.limit_up_price, limit_up_gate)
        })
        .count();
    // 近 5 个交易日涨幅（bars[0] 为最新，bars[5] 为 5 个交易日前）
    let gain_5d = if bars.len() > 5 {
        match (bars[0].close, bars[5].close) {
            (Some(latest_close), Some(base_close)) if base_close > 0.0 => {
                Some((latest_close - base_close) / base_close)
            }
            _ => None,
        }
    } else {
        None
    };
    // 现价相对 ma5 的偏离度
    let deviation = latest.ma5.and_then(|ma5| {
        if ma5 > 0.0 {
            Some((close - ma5) / ma5)
        } else {
            None
        }
    });

    let mut overheat: Option<String> = None;
    if limit_up_streak >= MIN_LIMIT_UP_STREAK_TO_SKIP {
        overheat = Some(format!("连续 {limit_up_streak} 个涨停（封板买不进）"));
    } else if let Some(gain) = gain_5d {
        if gain > MAX_GAIN_5D {
            overheat = Some(format!("近 5 日涨幅 {:.1}% 过大", gain * 100.0));
        }
    }
    if overheat.is_none() {
        if let Some(dev) = deviation {
            if dev > MAX_DEVIATION_FROM_MA5 {
                overheat = Some(format!("现价偏离 ma5 {:.1}%", dev * 100.0));
            }
        }
    }

    let mut entry_low = None;
    let mut entry_high = None;
    let mut abandon = None;
    let mut trigger = String::new();
    let mut at_support = false;

    match trend {
        Trend::Bullish => {
            if let Some(ma10) = latest.ma10 {
                entry_low = Some(round2(ma10 * 0.99));
                entry_high = Some(round2(ma10 * 1.01));
            }
            let floor = match (latest.ma20, low_20d) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            abandon = floor.map(|value| round2(value * 0.99));
            trigger = format!(
                "回踩 ma10 {} 附近可买；量比未校验（自行确认）",
                latest.ma10.map(round2).unwrap_or_default()
            );
        }
        Trend::Bearish | Trend::Tangled => {
            // 空头/纠缠：不追高。上沿取 min(close*1.01, ma5) —— ma5 在头顶时不要越过它。
            let upper = match latest.ma5 {
                Some(ma5) => (close * 1.01).min(ma5),
                None => close * 1.01,
            };
            let floor_abandon = low_20d.map(|value| round2(value * 0.99));

            // 已在 20 日低附近时不给买点：entry_low = close*0.98 会低于 abandon = low*0.99，
            // 等于"买了就触发止损"（2026-10-17 实测 002131: 买 3.98-4.1 / 放弃 3.99）。
            // 此时只说明"跌破多少放弃"，不在支撑位上怂恿买入。
            // 浮点边界：600703 收盘 10.18 / 20日低 9.98，9.98*1.02 = 10.1796，
            // 差 0.0004 远超浮点表示误差（1e-9 无效，2026-10-17 实测）。
            // 改为按两位小数比较：round2(10.1796) = 10.18，10.18 <= 10.18 成立。
            at_support = low_20d
                .map(|value| close <= round2(value * 1.02))
                .unwrap_or(false);

            if at_support {
                abandon = floor_abandon;
                trigger = format!(
                    "已在 20 日低点 {} 附近，此处不买；跌破 {} 视为支撑失守",
                    low_20d.map(round2).unwrap_or_default(),
                    abandon.map(round2).unwrap_or_default()
                );
            } else {
                // 下沿不低于 20 日低（否则区间与放弃价交叉）
                let low = match low_20d {
                    Some(value) => (close * 0.98).max(value * 1.001),
                    None => close * 0.98,
                };
                entry_low = Some(round2(low.min(upper)));
                entry_high = Some(round2(upper));
                abandon = floor_abandon;
                trigger = format!(
                    "不追高；站上 ma5 {} 才算有效（量比未校验，自行确认）",
                    latest.ma5.map(round2).unwrap_or_default()
                );
            }
        }
        Trend::Unknown => {
            trigger = "均线数据不足（HistoricalBars 历史 < 20 个交易日），不给买点".to_string();
        }
    }

    // 三道超买门任一命中：覆盖 trend 分支给出的买点。
    // 情绪型（D1，2026-11-07）豁免：保留区间，只在 trigger 说明；overheated 仍为 true。
    if let Some(reason) = overheat.as_deref() {
        if allow_overheat {
            trigger = format!("{reason}（情绪型豁免超买门，按区间给价）");
        } else {
            entry_low = None;
            entry_high = None;
            at_support = false;
            trigger = format!("{reason}，不参与；等回踩或开板后再看");
        }
    }

    // 跌停价是理论底：放弃价不应低于它（否则永远触发不了），只作下限提示
    let limit_down = band.as_ref().and_then(|row| row.limit_down);
    if let (Some(value), Some(floor)) = (abandon, limit_down) {
        if value <= floor {
            abandon = Some(round2(floor));
            trigger.push_str(&format!(
                "；注意当日跌停价 {}，放弃价已按跌停价收敛",
                round2(floor)
            ));
        }
    }

    let adjustment_gap = match (bars.first(), bars.last()) {
        (Some(latest), Some(oldest)) => corporate_action_guard::has_corporate_action_between(
            conn,
            code,
            &oldest.date,
            &latest.date,
        ),
        _ => false,
    };

    Ok(Some(BuyZone {
        code: code.to_string(),
        name: resolve_name(conn, code),
        as_of: latest.date.clone(),
        close: round2(close),
        ma5: latest.ma5.map(round2),
        ma10: latest.ma10.map(round2),
        ma20: latest.ma20.map(round2),
        volume_ratio: latest
            .volume_ratio
            .map(|value| (value * 100.0).round() / 100.0),
        low_20d: low_20d.map(round2),
        high_20d: high_20d.map(round2),
        limit_up: band.as_ref().and_then(|row| row.limit_up),
        limit_down,
        trend,
        entry_low,
        entry_high,
        abandon,
        trigger,
        at_support,
        overheated: overheat.is_some(),
        adjustment_gap,
    }))
}

impl BuyZone {
    /// 单票一段（用户要求"按票"，信息完整不聚合）。
    /// 展示用标签：代码 + 名称。查不到名称时只出代码（不编造）。
    pub fn display_name(&self) -> String {
        match self.name.as_deref() {
            Some(name) if !name.is_empty() => format!("{} {}", self.code, name),
            _ => self.code.clone(),
        }
    }

    pub fn render(&self) -> String {
        let mut lines = Vec::new();
        lines.push(format!(
            "{}  收盘 {}（{}）",
            self.display_name(),
            self.close,
            self.as_of
        ));

        let ma_text = match (self.ma5, self.ma10, self.ma20) {
            (Some(a), Some(b), Some(c)) => format!("ma5 {a} / ma10 {b} / ma20 {c}"),
            _ => "均线不全".to_string(),
        };
        lines.push(format!("  位置：{} · {}", self.trend.label(), ma_text));

        let band_text = match (self.low_20d, self.high_20d) {
            (Some(low), Some(high)) => format!("20日区间 {low}-{high}"),
            _ => "20日区间未知".to_string(),
        };
        let volume_text = match self.volume_ratio {
            Some(value) => format!("量比(含当日) {value}"),
            None => "量比(含当日)未知".to_string(),
        };
        lines.push(format!("  参考：{band_text} · {volume_text}"));
        if self.adjustment_gap {
            lines.push("  除权窗口：指标未复权，MA/买点仅作参考".to_string());
        }

        match (self.entry_low, self.entry_high) {
            (Some(low), Some(high)) => lines.push(format!("  买点：{low}-{high}")),
            _ if self.overheated => lines.push("  买点：不给（超买/异动，不参与）".to_string()),
            _ if self.at_support => {
                lines.push("  买点：不给（已在 20 日低点附近，不追）".to_string())
            }
            _ => lines.push("  买点：不给（均线数据不足）".to_string()),
        }
        if !self.trigger.is_empty() {
            lines.push(format!("  条件：{}", self.trigger));
        }
        match self.abandon {
            Some(value) => lines.push(format!("  放弃：跌破 {value}")),
            None => lines.push("  放弃：无法判定".to_string()),
        }
        if let (Some(up), Some(down)) = (self.limit_up, self.limit_down) {
            lines.push(format!("  当日价带：涨停 {up} / 跌停 {down}"));
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_detects_bullish_and_bearish() {
        assert_eq!(classify(Some(3.0), Some(2.0), Some(1.0)), Trend::Bullish);
        assert_eq!(classify(Some(1.0), Some(2.0), Some(3.0)), Trend::Bearish);
        assert_eq!(classify(Some(2.0), Some(1.0), Some(3.0)), Trend::Tangled);
        assert_eq!(classify(Some(2.0), Some(1.0), None), Trend::Unknown);
    }

    #[test]
    fn round2_keeps_two_decimals() {
        assert_eq!(round2(10.185), 10.19);
        assert_eq!(round2(10.184), 10.18);
    }

    #[test]
    fn exact_limit_up_price_overrides_pct_fallback() {
        // ST 5% 只有精确价能识别；没有精确价时不能靠 9.85 阈值猜。
        assert!(bar_is_limit_up(Some(10.50), Some(5.0), Some(10.50), 9.85));
        assert!(!bar_is_limit_up(Some(10.50), Some(5.0), None, 9.85));
        // 有精确价时以精确价为准，即使 pct 看起来够 10cm。
        assert!(!bar_is_limit_up(Some(10.50), Some(10.0), Some(10.80), 9.85));
        assert!(bar_is_limit_up(Some(10.80), Some(10.0), Some(10.80), 9.85));
    }

    #[test]
    fn name_priority_keeps_newest_nonempty_value_from_first_available_table() {
        use diesel::connection::SimpleConnection;
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        conn.batch_execute(
            "CREATE TABLE pushed_stocks(code,name);
             INSERT INTO pushed_stocks VALUES ('A','old'),('A','latest'),('A',''),('A',NULL);
             CREATE TABLE catalyst_watchlist_daily(code,name);
             INSERT INTO catalyst_watchlist_daily VALUES ('A','fallback'),('B','second');",
        )
        .unwrap();
        assert_eq!(resolve_name(&mut conn, "A").as_deref(), Some("latest"));
        assert_eq!(resolve_name(&mut conn, "B").as_deref(), Some("second"));
        assert!(resolve_name(&mut conn, "C").is_none());
    }
    #[test]
    fn cache_stock_name_then_resolve_covers_rotation_stock() {
        // 2026-12-08 审计回归：板块轮动新票（000729）此前 5 源全空只能显代码。
        let mut conn = SqliteConnection::establish(":memory:").expect("memory db");
        cache_stock_name(&mut conn, "000729", "燕京啤酒");
        assert_eq!(
            resolve_name(&mut conn, "000729").as_deref(),
            Some("燕京啤酒")
        );
        // 空名 / 名==代码 不写（不编造，BR-222）。
        cache_stock_name(&mut conn, "000001", "");
        cache_stock_name(&mut conn, "000002", "000002");
        assert_eq!(resolve_name(&mut conn, "000001"), None);
        assert_eq!(resolve_name(&mut conn, "000002"), None);
        // 更新覆盖（INSERT OR REPLACE）。
        cache_stock_name(&mut conn, "000729", "燕京啤酒A");
        assert_eq!(
            resolve_name(&mut conn, "000729").as_deref(),
            Some("燕京啤酒A")
        );
    }

    #[test]
    fn limit_up_streak_is_recomputed_from_daily_bars() {
        use diesel::connection::SimpleConnection;
        let mut conn = SqliteConnection::establish(":memory:").expect("memory db");
        conn.batch_execute(
            "CREATE TABLE stock_daily (date TEXT, code TEXT, close REAL, pct_chg REAL);\
             CREATE TABLE trading_fact_snapshot (code TEXT, trade_date TEXT, limit_up REAL);\
             INSERT INTO stock_daily(date, code, close, pct_chg) VALUES \
               ('2026-12-01', '000001', 10.0, 10.0), \
               ('2026-12-02', '000001', 11.0, 10.0), \
               ('2026-12-03', '000001', 11.33, 3.0);",
        )
        .expect("fixture");
        // 两根连续涨停；12-03 断板后归零，不能回退到旧连板。
        assert_eq!(
            limit_up_streak_before(&mut conn, "000001", "2026-12-02").expect("streak"),
            Some(2)
        );
        assert_eq!(
            limit_up_streak_before(&mut conn, "000001", "2026-12-03").expect("streak"),
            Some(0)
        );
        assert_eq!(
            limit_up_streak_before(&mut conn, "000001", "2026-12-04").expect("streak"),
            Some(0)
        );
        assert_eq!(
            limit_up_streak_before(&mut conn, "999999", "2026-12-04").expect("streak"),
            None
        );
    }
}
