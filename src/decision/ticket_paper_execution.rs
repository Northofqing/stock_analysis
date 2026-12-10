//! Ticket decision -> PaperLedger 的直连执行器（Phase 1）。
//!
//! 与旧的 `pushed_stocks` 路径并行：本模块只消费 `ticket_paper_intent`，
//! 用 decision_id 派生 plan_id，成交后直接写 `paper_trade_decision` 和
//! `decision_outcome(exit_leg=1)`，不再按 code+date 事后猜。

use crate::database::{decision_outcome, ticket_paper_intent, DatabaseManager};
use crate::trading::paper_ledger::AccountBinding;
use crate::trading::paper_ledger_runtime;
use crate::trading::paper_trade::{
    self, Direction, PaperOutcome, PaperRiskContext, PaperSignal, PaperTradeStatus,
};
use chrono::{DateTime, Local};
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Nullable, Text};
use std::sync::atomic::AtomicBool;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TicketPaperReport {
    pub seen: usize,
    pub filled: usize,
    pub not_filled: usize,
    pub rejected: usize,
    pub expired: usize,
    pub errors: usize,
}

/// Run once per intraday tick. A ticket intent is never allowed to fall back
/// to the legacy pushed_stocks path; failures are explicit per-intent.
pub fn execute_pending_ticket_intents(
    binding: &AccountBinding,
    risk_context: PaperRiskContext,
    now: DateTime<Local>,
) -> Result<TicketPaperReport, String> {
    let db = DatabaseManager::get();
    let mut conn = db.get_conn().map_err(|error| error.to_string())?;
    let today = now.format("%Y-%m-%d").to_string();
    let expired = ticket_paper_intent::expire_before(&mut conn, &today)?;
    let pending = ticket_paper_intent::load_pending(&mut conn, &today)?;
    let mut report = TicketPaperReport {
        seen: pending.len(),
        expired,
        ..Default::default()
    };
    drop(conn);

    for intent in pending {
        let quote = match crate::broker::execution_quote(&intent.code) {
            Ok(quote) => quote,
            Err(error) => {
                report.rejected += 1;
                mark_rejected(&intent.decision_id, &format!("quote unavailable: {error}"));
                continue;
            }
        };
        let plan_id = format!("ticket-buy-v1:{}", intent.decision_id);
        {
            let mut conn = db.get_conn().map_err(|error| error.to_string())?;
            if let Err(error) =
                ticket_paper_intent::mark_submitted(&mut conn, &intent.decision_id, &plan_id)
            {
                report.errors += 1;
                log::warn!(
                    "[ticket-paper] decision={} mark submitted failed: {error}",
                    intent.decision_id
                );
                continue;
            }
        }

        if quote.price > intent.limit_price + f64::EPSILON {
            report.rejected += 1;
            mark_rejected(
                &intent.decision_id,
                &format!(
                    "price {:.4} above limit {:.4}",
                    quote.price, intent.limit_price
                ),
            );
            continue;
        }

        let (is_limit_up, is_limit_down) = (
            quote.price >= quote.limit_up_price,
            quote.price <= quote.limit_down_price,
        );
        let signal = PaperSignal {
            plan_id: plan_id.clone(),
            code: intent.code.clone(),
            name: intent.name.clone(),
            direction: Direction::Buy,
            price: intent.limit_price,
            quantity: u32::try_from(intent.qty).unwrap_or(0),
            virtual_reason: "ticket_decision".to_owned(),
            is_limit_up,
            is_limit_down,
            is_suspended: false,
            limit_up_price: Some(quote.limit_up_price),
            limit_down_price: Some(quote.limit_down_price),
            secondary_confirmed: false,
            quote_observed_at: quote.observed_at,
            risk_context,
        };

        let outcome = match paper_ledger_runtime::execute(
            binding,
            &signal,
            &quote,
            &AtomicBool::new(false),
        ) {
            Ok(outcome) => outcome,
            Err(error) => {
                report.rejected += 1;
                mark_rejected(
                    &intent.decision_id,
                    &format!("paper execute failed: {error}"),
                );
                continue;
            }
        };
        let actual_plan_id = outcome
            .terminal_receipt
            .as_ref()
            .map(|receipt| receipt.plan_id.clone())
            .unwrap_or_else(|| format!("paper:{}:{plan_id}", binding.epoch_id));

        if let Err(error) = persist_result(&db, &intent.decision_id, &actual_plan_id, &outcome) {
            report.errors += 1;
            log::warn!(
                "[ticket-paper] decision={} plan={actual_plan_id} persist result failed: {error}",
                intent.decision_id
            );
            mark_rejected(
                &intent.decision_id,
                &format!("persist result failed: {error}"),
            );
            continue;
        }

        match outcome.result.status {
            PaperTradeStatus::Filled => report.filled += 1,
            PaperTradeStatus::NotFilled | PaperTradeStatus::Invalidated => report.not_filled += 1,
            PaperTradeStatus::SignalTriggered => report.errors += 1,
        }
    }
    Ok(report)
}

fn mark_rejected(decision_id: &str, reason: &str) {
    if let Some(db) = DatabaseManager::try_get() {
        if let Ok(mut conn) = db.get_conn() {
            if let Err(error) = ticket_paper_intent::mark_terminal(
                &mut conn,
                decision_id,
                ticket_paper_intent::STATUS_REJECTED,
                None,
                None,
                Some(reason),
            ) {
                log::warn!("[ticket-paper] decision={decision_id} mark rejected failed: {error}");
            }
        }
    }
}

fn persist_result(
    db: &DatabaseManager,
    decision_id: &str,
    plan_id: &str,
    outcome: &PaperOutcome,
) -> Result<(), String> {
    let mut conn = db.get_conn().map_err(|error| error.to_string())?;
    // The side table is the only allowed decision link; paper_trades is frozen.
    diesel::sql_query(
        "INSERT OR IGNORE INTO paper_trade_decision(plan_id, decision_id) VALUES (?1, ?2)",
    )
    .bind::<Text, _>(plan_id)
    .bind::<Text, _>(decision_id)
    .execute(&mut conn)
    .map_err(|error| format!("paper_trade_decision insert: {error}"))?;

    let (filled_qty, avg_entry, no_fill_reason) =
        if outcome.result.status == PaperTradeStatus::Filled {
            (
            i64::from(
                diesel::sql_query(
                    "SELECT COALESCE(quantity,0) AS quantity FROM paper_trades WHERE plan_id = ?1",
                )
                .bind::<Text, _>(plan_id)
                .get_result::<QtyRow>(&mut conn)
                .map(|row| row.quantity)
                .unwrap_or(0),
            ),
            outcome.result.fill_price,
            None,
        )
        } else {
            (
                0,
                None,
                Some(
                    outcome
                        .result
                        .not_fill_reason
                        .clone()
                        .unwrap_or_else(|| "not_filled".to_owned()),
                ),
            )
        };
    #[derive(diesel::QueryableByName)]
    struct QtyRow {
        #[diesel(sql_type = BigInt)]
        quantity: i64,
    }
    let costs = decision_outcome::PaperCosts {
        fees: None,
        observed_fill_price: avg_entry,
        modeled_slippage: None,
        cost_model_version: avg_entry.map(|_| "paper_ticket_execute_v1"),
    };
    decision_outcome::record_paper_entry_with_costs(
        &mut conn,
        decision_id,
        plan_id,
        filled_qty,
        avg_entry,
        no_fill_reason.as_deref(),
        Some(&costs),
    )?;

    let status = if outcome.result.status == PaperTradeStatus::Filled {
        ticket_paper_intent::STATUS_FILLED
    } else {
        ticket_paper_intent::STATUS_NOT_FILLED
    };
    let paper_trade_id = if filled_qty > 0 {
        diesel::sql_query("SELECT id FROM paper_trades WHERE plan_id = ?1")
            .bind::<Text, _>(plan_id)
            .get_result::<TradeIdRow>(&mut conn)
            .ok()
            .map(|row| row.id)
    } else {
        None
    };
    #[derive(diesel::QueryableByName)]
    struct TradeIdRow {
        #[diesel(sql_type = BigInt)]
        id: i64,
    }
    ticket_paper_intent::mark_terminal(
        &mut conn,
        decision_id,
        status,
        Some(plan_id),
        paper_trade_id,
        no_fill_reason.as_deref(),
    )?;
    Ok(())
}
