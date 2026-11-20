//! 建议结果回填 (2026-10-16).
//!
//! 读 `advice_outcome_tracking` 的未回填行 → 以推送日 (`business_date`) 收盘为
//! 基准, 读 `stock_daily` 的 T+1/T+3/T+5 收盘 + 观察窗 high/low → 算
//! `change_t1/t3/t5` + `mfe/mae` → 写回表.
//!
//! 口径: "假设执行"的建议质量 (入场 → 后续 N 个交易日), **不是用户真实收益**.
//!       入场优先取当日 `paper_trades` 已成交买入的加权价（真实触发价），没有成交
//!       则退回推送日收盘并在 note 标注 `entry=close_basis`。所有 change/mfe/mae
//!       扣一次往返成本 `ROUND_TRIP_COST_PCT`（佣金双边 + 卖出印花税），note 标注
//!       `net_of_cost`。停牌日不参与 (`stock_daily.is_suspended = 0`).
//!
//! 数据缺失的处理 (BR-222: 不补 0):
//!   - 观察窗 (T+5) 还没走完           → 本轮跳过, 下轮再算 (滚动回填)
//!   - 观察窗已走完但 high/low 无数据   → 同上; 若基准日距今超过 `VOID_AFTER_DAYS`
//!     自然日仍无数据, 标记作废 (只写说明, 数值列保持 NULL), 不再重扫
//!   - 基准日当日本身无收盘 (停牌/未采集) → 同上超期规则
//!   - 单个期数 (如 T+3) 缺收盘         → 该期记 NULL, 不阻碍整行写回
//!
//! 注意: `qualified_daily_trading_status` 只覆盖数百只票 / 每日十几行 (窄集合),
//!       因此本模块只依赖 `stock_daily.is_suspended` —— 那是行情源的真实字段,
//!       且覆盖全量已采集票.

use crate::database::advice_outcome_tracking::{
    apply_outcome, apply_partial_outcome, load_pending_outcomes, mark_outcome_void, FilledOutcome,
};
use crate::database::DatabaseManager;
use chrono::NaiveDate;
use diesel::{OptionalExtension, RunQueryDsl};
use stock_analysis::calendar::verified_next_a_share_trading_day;

/// 单轮扫描上限 (防止一次回填拖太久).
const BACKFILL_BATCH_LIMIT: i64 = 500;
/// 扣往返成本后的收益率（百分点）。
fn net_pct(gross: f64) -> f64 {
    gross - ROUND_TRIP_COST_PCT
}

/// 读同一天该票的虚拟盘买入成交加权价（真实触发价）；无成交 → None.
fn read_paper_entry(db: &DatabaseManager, code: &str, date: &str) -> Result<Option<f64>, String> {
    #[derive(diesel::QueryableByName)]
    struct Avg {
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Double>)]
        price: Option<f64>,
    }
    let mut conn = db.get_conn().map_err(|e| e.to_string())?;
    let row: Option<Avg> = diesel::sql_query(
        "SELECT SUM(COALESCE(fill_price, price) * quantity) / NULLIF(SUM(quantity), 0) AS price \
         FROM paper_trades WHERE code = ? AND direction = 'buy' AND status = 'Filled' \
         AND date(ts) = ?",
    )
    .bind::<diesel::sql_types::Text, _>(code)
    .bind::<diesel::sql_types::Text, _>(date)
    .get_result(&mut *conn)
    .optional()
    .map_err(|e| format!("paper entry query failed: {e}"))?;
    Ok(row.and_then(|value| value.price).filter(|price| *price > 0.0))
}

/// 观察窗止于 T+5.
const HORIZON_DAYS: u32 = 5;
/// 基准日距今超过这么多自然日仍取不到数据 → 标记作废, 不再重扫.
const VOID_AFTER_DAYS: i64 = 30;
/// 往返成本：佣金万三双边 + 卖出印花税万五（不含最低 5 元，百分比口径无法体现）。
const COMMISSION_RATE: f64 = 0.0003;
const STAMP_DUTY_RATE: f64 = 0.0005;
const ROUND_TRIP_COST_PCT: f64 = (COMMISSION_RATE * 2.0 + STAMP_DUTY_RATE) * 100.0;

#[derive(Debug, Clone, Default)]
pub struct BackfillReport {
    /// 本轮取出的待回填行数
    pub scanned: usize,
    /// 成功写回的行数
    pub filled: usize,
    /// 只写回 T+1/T+3、仍在等 T+5 的行数
    pub partial: usize,
    /// 观察窗未走完或数据未到 (滚动下轮再算)
    pub not_mature: usize,
    /// 超期无数据, 已标记作废 (数值列仍为 NULL)
    pub voided: usize,
    pub errors: Vec<String>,
}

impl BackfillReport {
    pub fn log(&self) {
        if self.scanned == 0 {
            log::info!("[建议回填] 无待回填行");
            return;
        }
        log::info!(
            "[建议回填] scanned={} filled={} partial={} not_mature={} voided={}",
            self.scanned,
            self.filled,
            self.partial,
            self.not_mature,
            self.voided
        );
        for error in &self.errors {
            log::warn!("[建议回填] {error}");
        }
    }
}

/// 读指定日的收盘价; 停牌或无记录 → None.
fn read_close(db: &DatabaseManager, code: &str, date: &str) -> Result<Option<f64>, String> {
    #[derive(diesel::QueryableByName)]
    struct Close {
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Double>)]
        close: Option<f64>,
    }
    let mut conn = db.get_conn().map_err(|e| e.to_string())?;
    let row = diesel::sql_query(
        "SELECT close FROM stock_daily \
         WHERE code = ?1 AND date = ?2 AND is_suspended = 0 LIMIT 1",
    )
    .bind::<diesel::sql_types::Text, _>(code)
    .bind::<diesel::sql_types::Text, _>(date)
    .get_result::<Close>(&mut *conn)
    .optional()
    .map_err(|e| format!("close read failed ({code} {date}): {e}"))?;
    Ok(row
        .and_then(|r| r.close)
        .filter(|c| c.is_finite() && *c > 0.))
}

/// 读区间 [from, to] 的最高/最低价 (仅非停牌行); 无数据 → None.
fn read_high_low(
    db: &DatabaseManager,
    code: &str,
    from: &str,
    to: &str,
) -> Result<Option<(f64, f64, i64)>, String> {
    #[derive(diesel::QueryableByName)]
    struct Hl {
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Double>)]
        hi: Option<f64>,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Double>)]
        lo: Option<f64>,
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        n: i64,
    }
    let mut conn = db.get_conn().map_err(|e| e.to_string())?;
    let row = diesel::sql_query(
        "SELECT MAX(high) AS hi, MIN(low) AS lo, COUNT(*) AS n FROM stock_daily \
         WHERE code = ?1 AND date >= ?2 AND date <= ?3 AND is_suspended = 0",
    )
    .bind::<diesel::sql_types::Text, _>(code)
    .bind::<diesel::sql_types::Text, _>(from)
    .bind::<diesel::sql_types::Text, _>(to)
    .get_result::<Hl>(&mut *conn)
    .optional()
    .map_err(|e| format!("high/low read failed ({code} {from}..{to}): {e}"))?;
    match row {
        Some(Hl {
            hi: Some(hi),
            lo: Some(lo),
            n,
        }) if hi.is_finite() && lo.is_finite() && lo > 0. && n > 0 => Ok(Some((hi, lo, n))),
        _ => Ok(None),
    }
}

/// 从 `from` 起推进 `steps` 个交易日; 日历数据不足 → None.
fn advance_trading_days(from: NaiveDate, steps: u32) -> Result<Option<NaiveDate>, String> {
    let mut cursor = from;
    for _ in 0..steps {
        match verified_next_a_share_trading_day(cursor) {
            Ok(next) => cursor = next,
            Err(_) => return Ok(None),
        }
    }
    Ok(Some(cursor))
}

/// 相对基准的百分比涨跌.
fn pct_from(base: f64, value: f64) -> f64 {
    (value - base) / base * 100.
}

/// 读取某个 horizon 的收盘涨跌；目标日尚未到 as_of 时返回 None.
fn read_change_as_of(
    db: &DatabaseManager,
    code: &str,
    base_date: NaiveDate,
    base_close: f64,
    horizon: u32,
    as_of: NaiveDate,
) -> Result<Option<f64>, String> {
    match advance_trading_days(base_date, horizon)? {
        Some(target) if target <= as_of => {
            let day = target.format("%Y-%m-%d").to_string();
            Ok(read_close(db, code, &day)?.map(|close| pct_from(base_close, close)))
        }
        _ => Ok(None),
    }
}

/// 回填一轮: 取未回填行, 能算的算完写回.
pub fn backfill_advice_outcomes(
    db: &DatabaseManager,
    as_of: NaiveDate,
) -> Result<BackfillReport, String> {
    let mut report = BackfillReport::default();
    let pending = {
        let mut conn = db.get_conn().map_err(|e| e.to_string())?;
        load_pending_outcomes(&mut *conn, BACKFILL_BATCH_LIMIT)?
    };
    report.scanned = pending.len();
    if pending.is_empty() {
        return Ok(report);
    }

    for row in pending {
        let base_date = match NaiveDate::parse_from_str(&row.business_date, "%Y-%m-%d") {
            Ok(date) => date,
            Err(error) => {
                let mut conn = db.get_conn().map_err(|e| e.to_string())?;
                let _ = mark_outcome_void(&mut *conn, row.id, "business_date_invalid");
                report.voided += 1;
                report
                    .errors
                    .push(format!("id={} business_date 非法: {error}", row.id));
                continue;
            }
        };
        let overdue = (as_of - base_date).num_days() > VOID_AFTER_DAYS;

        // 基准日收盘 —— 回填的锚点, 没有它整行无从算起.
        let Some(base_close) = read_close(db, &row.code, &row.business_date)? else {
            if overdue {
                let mut conn = db.get_conn().map_err(|e| e.to_string())?;
                let _ = mark_outcome_void(&mut *conn, row.id, "base_close_missing");
                report.voided += 1;
                report.errors.push(format!(
                    "id={} {} 基准日 {} 无收盘, 已作废",
                    row.id, row.code, row.business_date
                ));
            } else {
                report.not_mature += 1;
            }
            continue;
        };

        // 入场：只有买入型建议（EntryProposal）才用当日虚拟盘成交价；
        // 持仓/做T 建议衡量的是推送后的价格变化，仍以推送日收盘为基准。
        let paper_entry = if row.push_kind == "EntryProposal" {
            read_paper_entry(db, &row.code, &row.business_date)?
        } else {
            None
        };
        let entry_price = paper_entry.unwrap_or(base_close);
        let entry_basis = if paper_entry.is_some() { "paper_fill" } else { "close_basis" };

        // 先写已经成熟的 T+1/T+3，不阻塞在 T+5 观察窗上；T+5 走完后再由
        // 下面的完整回填覆盖。outcome_filled_at 保持 NULL，确保下一轮继续扫。
        let partial_t1 = read_change_as_of(db, &row.code, base_date, entry_price, 1, as_of)?;
        let partial_t3 = read_change_as_of(db, &row.code, base_date, entry_price, 3, as_of)?;
        if partial_t1.is_some() || partial_t3.is_some() {
            let mut conn = db.get_conn().map_err(|e| e.to_string())?;
            match apply_partial_outcome(
                &mut *conn,
                row.id,
                entry_price,
                partial_t1.map(net_pct),
                partial_t3.map(net_pct),
            ) {
                Ok(()) => report.partial += 1,
                Err(error) => report
                    .errors
                    .push(format!("id={} 部分回填写回失败: {error}", row.id)),
            }
        }

        // 观察窗终点: T+5. 日历数据不足时先推迟, 超期则作废.
        let Some(window_end) = advance_trading_days(base_date, HORIZON_DAYS)? else {
            if overdue {
                let mut conn = db.get_conn().map_err(|e| e.to_string())?;
                let _ = mark_outcome_void(&mut *conn, row.id, "trading_calendar_unavailable");
                report.voided += 1;
            } else {
                report.not_mature += 1;
            }
            continue;
        };
        if window_end > as_of {
            report.not_mature += 1;
            continue;
        }

        // 观察窗内的极值 —— 没有它就不写回 (不补 0).
        let Some(window_start) = advance_trading_days(base_date, 1)? else {
            report.not_mature += 1;
            continue;
        };
        let from = window_start.format("%Y-%m-%d").to_string();
        let to = window_end.format("%Y-%m-%d").to_string();
        let Some((hi, lo, traded_days)) = read_high_low(db, &row.code, &from, &to)? else {
            if overdue {
                let mut conn = db.get_conn().map_err(|e| e.to_string())?;
                let _ = mark_outcome_void(&mut *conn, row.id, "window_no_data");
                report.voided += 1;
                report.errors.push(format!(
                    "id={} {} 观察窗 {}..{} 无行情, 已作废",
                    row.id, row.code, from, to
                ));
            } else {
                report.not_mature += 1;
            }
            continue;
        };

        // 各期收盘: 缺哪期就记 NULL, 不阻碍整行写回。
        let change_t1 = partial_t1;
        let change_t3 = partial_t3;
        let change_t5 = read_change_as_of(db, &row.code, base_date, entry_price, 5, as_of)?;
        let net = net_pct;

        let note = format!(
            "entry={entry_basis};net_of_cost={ROUND_TRIP_COST_PCT:.2}%{}",
            if traded_days < HORIZON_DAYS as i64 {
                format!(
                    ";window_partial: {traded_days}/{} trading days with data",
                    HORIZON_DAYS
                )
            } else {
                String::new()
            }
        );

        let filled = FilledOutcome {
            expected_price: entry_price,
            change_t1: change_t1.map(net),
            change_t3: change_t3.map(net),
            change_t5: change_t5.map(net),
            mfe: net(pct_from(entry_price, hi)),
            mae: net(pct_from(entry_price, lo)),
        };
        let mut conn = db.get_conn().map_err(|e| e.to_string())?;
        match apply_outcome(&mut *conn, row.id, &filled, Some(&note)) {
            Ok(()) => report.filled += 1,
            Err(error) => {
                report
                    .errors
                    .push(format!("id={} 写回失败: {error}", row.id));
            }
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_cost_is_commission_both_sides_plus_sell_stamp() {
        assert!((ROUND_TRIP_COST_PCT - 0.11).abs() < 1e-9);
    }

    #[test]
    fn net_pct_deducts_round_trip_cost() {
        assert!((net_pct(1.0) - 0.89).abs() < 1e-9);
        assert!((net_pct(-3.0) + 3.11).abs() < 1e-9);
    }
}
