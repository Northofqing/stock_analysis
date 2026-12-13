//! 决策结果表（Phase 1/2，2026-12-05 起）。
//!
//! 买入腿先落一行；卖出腿按 lot/exit_leg>=2 单独落行。这里不是研究评估表，
//! 研究口径仍在 research 库的 ticket_outcome_eval。

use diesel::connection::SimpleConnection;
use diesel::prelude::*;
use diesel::result::QueryResult;
use diesel::sql_types::{BigInt, Double, Nullable, Text};

/// 建表（生产由 scripts/ticket_phase1_20261205.sql 迁移；测试/新库由这里兜底）。
pub fn create_schema(conn: &mut SqliteConnection) -> QueryResult<()> {
    conn.batch_execute(
        "CREATE TABLE IF NOT EXISTS decision_outcome (
            outcome_id TEXT PRIMARY KEY,
            decision_id TEXT NOT NULL,
            source TEXT NOT NULL CHECK (source IN ('real','paper','calibration')),
            lot_ref TEXT,
            exit_leg INTEGER NOT NULL DEFAULT 1,
            filled_qty INTEGER NOT NULL DEFAULT 0,
            avg_entry REAL,
            exit_kind TEXT,
            exit_price REAL,
            exit_at TIMESTAMP,
            gross_pct REAL,
            net_pct REAL,
            fees REAL,
            mfe_pct REAL,
            mae_pct REAL,
            holding_days INTEGER,
            opportunity_cost_pct REAL,
            no_fill_reason TEXT,
            evaluated_at TIMESTAMP,
            data_version TEXT,
            observed_fill_price REAL,
            modeled_slippage REAL,
            cost_model_version TEXT,
            UNIQUE (decision_id, source, lot_ref, exit_leg)
        );
        CREATE INDEX IF NOT EXISTS idx_decision_outcome_decision
          ON decision_outcome(decision_id, source);",
    )
}

/// 买入腿可选的成本/成交证据。来源未定时保持 None，不伪造费用或滑点。
#[derive(Debug, Clone, Copy)]
pub struct PaperCosts<'a> {
    pub fees: Option<f64>,
    pub observed_fill_price: Option<f64>,
    pub modeled_slippage: Option<f64>,
    pub cost_model_version: Option<&'a str>,
}

fn validate_optional_finite(label: &str, value: Option<f64>) -> Result<(), String> {
    if let Some(value) = value {
        if !value.is_finite() {
            return Err(format!("decision_outcome: {label} 必须是有限数值"));
        }
    }
    Ok(())
}

fn outcome_lot_key(lot_ref: &str) -> &str {
    lot_ref.strip_prefix("paper:").unwrap_or(lot_ref)
}

/// 写 paper 买入腿。`filled_qty=0` 表示未成交，原因必须非空。
pub fn record_paper_entry(
    conn: &mut SqliteConnection,
    decision_id: &str,
    lot_ref: &str,
    filled_qty: i64,
    avg_entry: Option<f64>,
    no_fill_reason: Option<&str>,
) -> Result<(), String> {
    record_paper_entry_with_costs(
        conn,
        decision_id,
        lot_ref,
        filled_qty,
        avg_entry,
        no_fill_reason,
        None,
    )
}

/// 写 paper 买入腿，并记录成本/成交证据。旧调用走上面的薄包装。
#[allow(clippy::too_many_arguments)]
pub fn record_paper_entry_with_costs(
    conn: &mut SqliteConnection,
    decision_id: &str,
    lot_ref: &str,
    filled_qty: i64,
    avg_entry: Option<f64>,
    no_fill_reason: Option<&str>,
    costs: Option<&PaperCosts<'_>>,
) -> Result<(), String> {
    if decision_id.trim().is_empty() || lot_ref.trim().is_empty() {
        return Err("decision_outcome: decision_id/lot_ref 不能为空".to_owned());
    }
    if filled_qty < 0 {
        return Err("decision_outcome: filled_qty 不能为负".to_owned());
    }
    if filled_qty <= 0 && no_fill_reason.unwrap_or("").trim().is_empty() {
        return Err("decision_outcome: 未成交必须给 no_fill_reason".to_owned());
    }
    validate_optional_finite("avg_entry", avg_entry)?;
    let costs = costs.copied().unwrap_or(PaperCosts {
        fees: None,
        observed_fill_price: None,
        modeled_slippage: None,
        cost_model_version: None,
    });
    validate_optional_finite("fees", costs.fees)?;
    validate_optional_finite("observed_fill_price", costs.observed_fill_price)?;
    validate_optional_finite("modeled_slippage", costs.modeled_slippage)?;

    let outcome_id = format!("{decision_id}:paper:{}:1", outcome_lot_key(lot_ref));
    let changed = diesel::sql_query(
        "INSERT INTO decision_outcome \
         (outcome_id, decision_id, source, lot_ref, exit_leg, filled_qty, avg_entry, \
          no_fill_reason, evaluated_at, fees, observed_fill_price, modeled_slippage, \
          cost_model_version) \
         VALUES (?1, ?2, 'paper', ?3, 1, ?4, ?5, ?6, CURRENT_TIMESTAMP, ?7, ?8, ?9, ?10)
         ON CONFLICT(outcome_id) DO UPDATE SET outcome_id=excluded.outcome_id
         WHERE decision_id=excluded.decision_id AND source='paper' AND lot_ref=excluded.lot_ref
           AND exit_leg=1 AND filled_qty=excluded.filled_qty AND avg_entry IS excluded.avg_entry
           AND no_fill_reason IS excluded.no_fill_reason",
    )
    .bind::<Text, _>(outcome_id)
    .bind::<Text, _>(decision_id)
    .bind::<Text, _>(lot_ref)
    .bind::<BigInt, _>(filled_qty)
    .bind::<Nullable<Double>, _>(avg_entry)
    .bind::<Nullable<Text>, _>(no_fill_reason)
    .bind::<Nullable<Double>, _>(costs.fees)
    .bind::<Nullable<Double>, _>(costs.observed_fill_price)
    .bind::<Nullable<Double>, _>(costs.modeled_slippage)
    .bind::<Nullable<Text>, _>(costs.cost_model_version)
    .execute(conn)
    .map_err(|error| format!("decision_outcome 写入失败: {error}"))?;
    if changed != 1 {
        return Err(format!("conflicting entry {decision_id} {lot_ref}"));
    }
    Ok(())
}

/// 卖出腿的输入；`filled_qty=0` 表示卖出未成交，必须给 `no_fill_reason`。
#[derive(Debug, Clone)]
pub struct PaperExit<'a> {
    pub decision_id: &'a str,
    pub lot_ref: &'a str,
    pub filled_qty: i64,
    pub avg_entry: Option<f64>,
    pub exit_kind: &'a str,
    pub exit_price: Option<f64>,
    pub exit_at: Option<&'a str>,
    pub gross_pct: Option<f64>,
    pub net_pct: Option<f64>,
    pub fees: Option<f64>,
    pub mfe_pct: Option<f64>,
    pub mae_pct: Option<f64>,
    pub holding_days: Option<i64>,
    pub opportunity_cost_pct: Option<f64>,
    pub observed_fill_price: Option<f64>,
    pub modeled_slippage: Option<f64>,
    pub cost_model_version: Option<&'a str>,
    pub no_fill_reason: Option<&'a str>,
    pub data_version: Option<&'a str>,
}

/// 写 paper 卖出腿（exit_leg=2）。与买入腿分开，幂等键为 decision+lot+leg。
pub fn record_paper_exit(conn: &mut SqliteConnection, exit: &PaperExit<'_>) -> Result<(), String> {
    record_paper_exit_for_sale(conn, exit, None)
}

/// 以真实卖出成交 ID 去重。每个买入 lot 的首次退出为 2，部分卖出按顺序追加。
pub(crate) fn record_paper_exit_for_sale(
    conn: &mut SqliteConnection,
    exit: &PaperExit<'_>,
    sale_id: Option<i64>,
) -> Result<(), String> {
    if exit.decision_id.trim().is_empty() || exit.lot_ref.trim().is_empty() {
        return Err("decision_outcome: decision_id/lot_ref 不能为空".to_owned());
    }
    if exit.exit_kind.trim().is_empty() {
        return Err("decision_outcome: exit_kind 不能为空".to_owned());
    }
    if exit.filled_qty < 0 {
        return Err("decision_outcome: filled_qty 不能为负".to_owned());
    }
    if exit.filled_qty > 0 {
        match exit.exit_price {
            Some(price) if price.is_finite() && price > 0.0 => {}
            _ => {
                return Err("decision_outcome: 有成交的卖出腿必须给正数 exit_price".to_owned());
            }
        }
    } else if exit.no_fill_reason.unwrap_or("").trim().is_empty() {
        return Err("decision_outcome: 未成交的卖出腿必须给 no_fill_reason".to_owned());
    }
    validate_optional_finite("avg_entry", exit.avg_entry)?;
    validate_optional_finite("exit_price", exit.exit_price)?;
    validate_optional_finite("gross_pct", exit.gross_pct)?;
    validate_optional_finite("net_pct", exit.net_pct)?;
    validate_optional_finite("fees", exit.fees)?;
    validate_optional_finite("mfe_pct", exit.mfe_pct)?;
    validate_optional_finite("mae_pct", exit.mae_pct)?;
    validate_optional_finite("opportunity_cost_pct", exit.opportunity_cost_pct)?;
    validate_optional_finite("observed_fill_price", exit.observed_fill_price)?;
    validate_optional_finite("modeled_slippage", exit.modeled_slippage)?;
    if exit.holding_days.is_some_and(|days| days < 0) {
        return Err("decision_outcome: holding_days 不能为负".to_owned());
    }

    let suffix = sale_id
        .map(|id| format!("sale-{id}"))
        .unwrap_or_else(|| "2".into());
    let outcome_id = format!(
        "{}:paper:{}:{suffix}",
        exit.decision_id,
        outcome_lot_key(exit.lot_ref)
    );
    let observed_fill_price = exit.observed_fill_price.or(exit.exit_price);
    let changed = diesel::sql_query(
        "INSERT INTO decision_outcome \
         (outcome_id, decision_id, source, lot_ref, exit_leg, filled_qty, avg_entry, \
          exit_kind, exit_price, exit_at, gross_pct, net_pct, fees, mfe_pct, mae_pct, \
          holding_days, opportunity_cost_pct, observed_fill_price, modeled_slippage, \
          cost_model_version, no_fill_reason, evaluated_at, data_version) \
         VALUES (?1, ?2, 'paper', ?3,
           COALESCE((SELECT MAX(exit_leg)+1 FROM decision_outcome
             WHERE decision_id=?2 AND source='paper' AND lot_ref=?3),2),
           ?4, ?5, ?6, ?7, COALESCE(?8, CURRENT_TIMESTAMP), \
                 ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, CURRENT_TIMESTAMP, ?20)
         ON CONFLICT(outcome_id) DO UPDATE SET outcome_id=excluded.outcome_id
         WHERE decision_id=excluded.decision_id AND source='paper' AND lot_ref=excluded.lot_ref
           AND filled_qty=excluded.filled_qty AND avg_entry IS excluded.avg_entry
           AND exit_price IS excluded.exit_price AND fees IS excluded.fees",
    )
    .bind::<Text, _>(outcome_id)
    .bind::<Text, _>(exit.decision_id)
    .bind::<Text, _>(exit.lot_ref)
    .bind::<BigInt, _>(exit.filled_qty)
    .bind::<Nullable<Double>, _>(exit.avg_entry)
    .bind::<Text, _>(exit.exit_kind)
    .bind::<Nullable<Double>, _>(exit.exit_price)
    .bind::<Nullable<Text>, _>(exit.exit_at)
    .bind::<Nullable<Double>, _>(exit.gross_pct)
    .bind::<Nullable<Double>, _>(exit.net_pct)
    .bind::<Nullable<Double>, _>(exit.fees)
    .bind::<Nullable<Double>, _>(exit.mfe_pct)
    .bind::<Nullable<Double>, _>(exit.mae_pct)
    .bind::<Nullable<BigInt>, _>(exit.holding_days)
    .bind::<Nullable<Double>, _>(exit.opportunity_cost_pct)
    .bind::<Nullable<Double>, _>(observed_fill_price)
    .bind::<Nullable<Double>, _>(exit.modeled_slippage)
    .bind::<Nullable<Text>, _>(exit.cost_model_version)
    .bind::<Nullable<Text>, _>(exit.no_fill_reason)
    .bind::<Nullable<Text>, _>(exit.data_version)
    .execute(conn)
    .map_err(|error| format!("decision_outcome 卖出腿写入失败: {error}"))?;
    if changed != 1 {
        return Err(format!(
            "conflicting exit {} {}",
            exit.decision_id, exit.lot_ref
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use diesel::connection::SimpleConnection;
    use diesel::Connection;

    #[test]
    fn paper_entry_and_no_fill_are_recorded_once() {
        let mut conn = SqliteConnection::establish(":memory:").expect("in-memory sqlite");
        create_schema(&mut conn).expect("schema");

        record_paper_entry(&mut conn, "td-1", "plan-1", 100, Some(10.5), None).expect("fill");
        record_paper_entry(&mut conn, "td-1", "plan-1", 100, Some(10.5), None).expect("idempotent");
        record_paper_entry(&mut conn, "td-2", "plan-2", 0, None, Some("not_touched"))
            .expect("no fill");

        #[derive(QueryableByName)]
        struct CountRow {
            #[diesel(sql_type = BigInt)]
            n: i64,
        }
        let count: CountRow = diesel::sql_query("SELECT COUNT(*) AS n FROM decision_outcome")
            .get_result(&mut conn)
            .expect("count");
        assert_eq!(count.n, 2);
    }

    #[test]
    fn no_fill_requires_reason() {
        let mut conn = SqliteConnection::establish(":memory:").expect("in-memory sqlite");
        create_schema(&mut conn).expect("schema");
        let error = record_paper_entry(&mut conn, "td-1", "plan-1", 0, None, None)
            .expect_err("must reject");
        assert!(error.contains("no_fill_reason"));
    }

    #[test]
    fn paper_entry_records_observed_fill_and_cost_version() {
        let mut conn = SqliteConnection::establish(":memory:").expect("in-memory sqlite");
        create_schema(&mut conn).expect("schema");
        let costs = PaperCosts {
            fees: Some(5.0),
            observed_fill_price: Some(10.55),
            modeled_slippage: Some(0.05),
            cost_model_version: Some("paper-trade-v1"),
        };
        record_paper_entry_with_costs(
            &mut conn,
            "td-cost",
            "plan-cost",
            100,
            Some(10.5),
            None,
            Some(&costs),
        )
        .expect("entry with costs");
        record_paper_entry_with_costs(
            &mut conn,
            "td-cost",
            "plan-cost",
            100,
            Some(10.5),
            None,
            Some(&costs),
        )
        .expect("idempotent");

        #[derive(QueryableByName)]
        struct Row {
            #[diesel(sql_type = Nullable<Double>)]
            fees: Option<f64>,
            #[diesel(sql_type = Nullable<Double>)]
            observed_fill_price: Option<f64>,
            #[diesel(sql_type = Nullable<Text>)]
            cost_model_version: Option<String>,
        }
        let row: Row = diesel::sql_query(
            "SELECT fees, observed_fill_price, cost_model_version FROM decision_outcome \
             WHERE decision_id='td-cost' AND exit_leg=1",
        )
        .get_result(&mut conn)
        .expect("cost row");
        assert_eq!(row.fees, Some(5.0));
        assert_eq!(row.observed_fill_price, Some(10.55));
        assert_eq!(row.cost_model_version.as_deref(), Some("paper-trade-v1"));
    }

    #[test]
    fn paper_exit_requires_price_and_is_idempotent() {
        let mut conn = SqliteConnection::establish(":memory:").expect("in-memory sqlite");
        create_schema(&mut conn).expect("schema");
        let exit = PaperExit {
            decision_id: "td-exit",
            lot_ref: "plan-exit",
            filled_qty: 100,
            avg_entry: Some(10.0),
            exit_kind: "trail",
            exit_price: Some(11.2),
            exit_at: Some("2026-12-07 10:00:00"),
            gross_pct: Some(12.0),
            net_pct: Some(11.5),
            fees: Some(6.0),
            mfe_pct: Some(13.0),
            mae_pct: Some(-2.0),
            holding_days: Some(3),
            opportunity_cost_pct: None,
            observed_fill_price: None,
            modeled_slippage: Some(0.01),
            cost_model_version: Some("paper-trade-v1"),
            no_fill_reason: None,
            data_version: Some("test-v1"),
        };
        record_paper_exit(&mut conn, &exit).expect("exit");
        record_paper_exit_for_sale(&mut conn, &exit, Some(123)).unwrap();
        record_paper_exit_for_sale(&mut conn, &exit, Some(123)).unwrap();
        let mut conflict = exit.clone();
        conflict.filled_qty = 200;
        assert!(record_paper_exit_for_sale(&mut conn, &conflict, Some(123)).is_err());
        record_paper_exit(&mut conn, &exit).expect("idempotent");

        #[derive(QueryableByName)]
        struct Row {
            #[diesel(sql_type = BigInt)]
            n: i64,
            #[diesel(sql_type = BigInt)]
            exit_leg: i64,
            #[diesel(sql_type = Nullable<Double>)]
            observed_fill_price: Option<f64>,
        }
        let row: Row = diesel::sql_query(
            "SELECT COUNT(*) AS n, MAX(exit_leg) AS exit_leg, MAX(observed_fill_price) AS observed_fill_price \
             FROM decision_outcome WHERE decision_id='td-exit' AND exit_leg=2",
        )
        .get_result(&mut conn)
        .expect("exit row");
        assert_eq!(row.n, 1);
        let legs: Row=diesel::sql_query("SELECT COUNT(*) AS n, MAX(exit_leg) AS exit_leg, MAX(observed_fill_price) AS observed_fill_price FROM decision_outcome WHERE decision_id='td-exit'").get_result(&mut conn).unwrap();
        assert_eq!((legs.n, legs.exit_leg), (2, 3));
        assert_eq!(row.exit_leg, 2);
        assert_eq!(row.observed_fill_price, Some(11.2));

        let no_price = PaperExit {
            exit_price: None,
            ..exit.clone()
        };
        let error = record_paper_exit(&mut conn, &no_price).expect_err("must reject");
        assert!(error.contains("exit_price"));
    }
}
