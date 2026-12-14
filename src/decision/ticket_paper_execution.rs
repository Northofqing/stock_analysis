//! Ticket decision -> PaperLedger 的直连执行器（Phase 1）。
//!
//! 与旧推送分开：本模块只消费 `ticket_paper_intent`，
//! 用 decision_id 派生 plan_id，成交后直接写 `paper_trade_decision` 和
//! `decision_outcome(exit_leg=1)`，不再按 code+date 事后猜。

use crate::database::{decision_outcome, ticket_paper_intent as queue, DatabaseManager};
use crate::trading::paper_ledger::{AccountBinding, LedgerStatus, Money, OrderFact, PaperLedger};
use crate::trading::paper_ledger_runtime;
use crate::trading::paper_trade::{Direction, PaperRiskContext, PaperSignal};
use chrono::{DateTime, Local, Utc};
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Text};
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
    let expired = queue::expire_before(&mut conn, &today)?;
    let pending = queue::pending_with_time(&mut conn, &today)?;
    let mut report = TicketPaperReport {
        seen: pending.len(),
        expired,
        ..Default::default()
    };
    drop(conn);
    // Keep the queue's original order. Only reads can be shared, never claims.
    for chunk in pending.chunks(50) {
        let mut codes: Vec<_> = chunk.iter().map(|row| row.intent.code.clone()).collect();
        codes.sort_unstable();
        codes.dedup();
        let mut quotes = match crate::broker::quote_provider() {
            Ok(provider) => crate::broker::ticket::TicketQuotes::new(provider, &codes),
            Err(error) => {
                log::warn!("[ticket-paper] pending without provider: {error}");
                report.errors += chunk.len();
                continue;
            }
        };
        for row in chunk {
            let intent = &row.intent;
            let decision_id = &intent.decision_id;
            let created = match row.created_at.parse::<DateTime<Utc>>() {
                Ok(created) => created,
                Err(error) => {
                    log::warn!("[ticket-paper] invalid ticket time {decision_id}: {error}");
                    report.errors += 1;
                    continue;
                }
            };
            // A refresh may have crossed a session boundary. Recheck before claim.
            let quote = same_execution_session(created, Utc::now())
                .then(|| quotes.take(&intent.code, created, Utc::now))
                .filter(|_| same_execution_session(created, Utc::now()));
            let quote = match quote {
                Some(Ok(quote)) if quote.price <= intent.limit_price + f64::EPSILON => quote,
                other => {
                    let (status, reason) = match other {
                        None => (
                            queue::STATUS_EXPIRED,
                            "execution session elapsed".to_owned(),
                        ),
                        Some(Err(error)) => (
                            queue::STATUS_REJECTED,
                            format!("quote unavailable: {error}"),
                        ),
                        Some(Ok(q)) => (
                            queue::STATUS_REJECTED,
                            format!("price {:.4} above limit {:.4}", q.price, intent.limit_price),
                        ),
                    };
                    let mut conn = db.get_conn().map_err(|e| e.to_string())?;
                    match queue::mark_terminal(
                        &mut conn,
                        decision_id,
                        status,
                        None,
                        None,
                        Some(&reason),
                    ) {
                        Ok(()) if status == queue::STATUS_EXPIRED => report.expired += 1,
                        Ok(()) => report.rejected += 1,
                        Err(error) => {
                            report.errors += 1;
                            log::warn!("[ticket-paper] decision={decision_id} {status}: {error}");
                        }
                    }
                    continue;
                }
            };
            let plan_id = format!("ticket-buy-v1:{decision_id}");
            let qualified = format!("paper:{}:{plan_id}", binding.epoch_id);
            let quantity =
                u32::try_from(intent.qty).map_err(|_| format!("invalid qty {decision_id}"))?;
            {
                let mut conn = db.get_conn().map_err(|e| e.to_string())?;
                match claim_for_execution(&mut conn, intent, &qualified, &binding.epoch_id, &today)
                {
                    Ok(true) => {}
                    Ok(false) => {
                        report.rejected += 1;
                        continue;
                    }
                    Err(error) => {
                        report.errors += 1;
                        log::warn!("[ticket-paper] claim {decision_id}: {error}");
                        continue;
                    }
                }
            }
            let (is_limit_up, is_limit_down) = (
                quote.price >= quote.limit_up_price,
                quote.price <= quote.limit_down_price,
            );
            let signal = PaperSignal {
                plan_id,
                code: intent.code.clone(),
                name: intent.name.clone(),
                direction: Direction::Buy,
                price: intent.limit_price,
                quantity,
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

            // Err 既可能是风控拒单，也可能发生在提交后。只按已验证账本事实收口。
            if let Err(error) =
                paper_ledger_runtime::execute(binding, &signal, &quote, &AtomicBool::new(false))
            {
                log::warn!("[ticket-paper] decision={decision_id} checking receipt after: {error}");
            }
        }
    }
    reconcile_submitted(db, binding, &mut report)?;
    Ok(report)
}

/// 报价期间可能已关票，或旧推送先成交。领取前用同一写事务确认归属。
pub(crate) fn claim_for_execution(
    conn: &mut SqliteConnection,
    intent: &queue::TicketPaperIntent,
    plan: &str,
    epoch: &str,
    today: &str,
) -> Result<bool, String> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type=BigInt)]
        active: i64,
        #[diesel(sql_type=BigInt)]
        legacy: i64,
    }
    conn.immediate_transaction::<_, Box<dyn std::error::Error>, _>(|conn| {
        let row = diesel::sql_query(
            "SELECT EXISTS(
                SELECT 1 FROM ticket_decision d JOIN ticket_lifecycle t ON t.id=d.ticket_id
                JOIN ticket_event e ON e.ticket_id=t.id AND e.occurrence_identity=d.decision_id
                WHERE d.decision_id=?1 AND d.ticket_id=?2 AND d.code=?3 AND t.code=d.code
                  AND t.close_date IS NULL AND t.stage='entry_proposed'
                  AND e.event_kind='entry_triggered' AND d.proposal_status='triggered'
                  AND d.output_kind='executable' AND d.qty=?4 AND d.as_of<=?5 AND d.valid_until>=?5
            ) AS active, EXISTS(
                SELECT 1 FROM paper_trades WHERE code=?3 AND direction='buy' AND status='Filled'
                AND substr(ts,1,10)=?5 AND instr(plan_id,?6)=1
            ) AS legacy",
        )
        .bind::<Text, _>(&intent.decision_id)
        .bind::<BigInt, _>(intent.ticket_id)
        .bind::<Text, _>(&intent.code)
        .bind::<BigInt, _>(intent.qty)
        .bind::<Text, _>(today)
        .bind::<Text, _>(format!("paper:{epoch}:pushed-stock-buy-v1:"))
        .get_result::<Row>(conn)?;
        if row.active == 0 || row.legacy != 0 {
            let reason = if row.active == 0 {
                "ticket no longer executable"
            } else {
                "legacy candidate already filled"
            };
            queue::mark_terminal(
                conn,
                &intent.decision_id,
                queue::STATUS_REJECTED,
                None,
                None,
                Some(reason),
            )?;
            return Ok(false);
        }
        queue::mark_submitted(conn, &intent.decision_id, plan)?;
        Ok(true)
    })
    .map_err(|e| e.to_string())
}

/// 只查原账户 epoch 的完整 plan。无回执的 submitted 保留待核对，不重发、不伪造拒单。
pub(crate) fn reconcile_submitted(
    db: &DatabaseManager,
    binding: &AccountBinding,
    report: &mut TicketPaperReport,
) -> Result<(), String> {
    let submitted = {
        let mut conn = db.get_conn().map_err(|e| e.to_string())?;
        queue::load_submitted(&mut conn)?
    };
    if submitted.is_empty() {
        return Ok(());
    }
    let plans = submitted
        .iter()
        .filter_map(|row| row.paper_plan_id.as_deref())
        .collect();
    let orders = PaperLedger::open(db, &Utc::now)
        .ticket_orders(binding, &plans)
        .map_err(|e| e.to_string())?;
    let mut conn = db.get_conn().map_err(|e| e.to_string())?;
    for row in submitted {
        let intent = row.intent;
        let id = &intent.decision_id;
        let plan = format!("paper:{}:ticket-buy-v1:{id}", binding.epoch_id);
        let Some(order) = orders
            .get(&plan)
            .filter(|_| row.paper_plan_id.as_deref() == Some(&plan))
        else {
            report.errors += 1;
            log::warn!("[ticket-paper] decision={id} submitted 无匹配账本回执，保留待核对");
            continue;
        };
        if let Err(error) = persist_result(&mut conn, &intent, order) {
            report.errors += 1;
            log::warn!("[ticket-paper] decision={id} 保留待对账: {error}");
            continue;
        }
        match order.status {
            LedgerStatus::Filled => report.filled += 1,
            LedgerStatus::Rejected => report.rejected += 1,
            _ => report.not_filled += 1,
        }
    }
    Ok(())
}

fn persist_result(
    conn: &mut SqliteConnection,
    intent: &queue::TicketPaperIntent,
    order: &OrderFact,
) -> Result<(), String> {
    let id = &intent.decision_id;
    let plan = &order.plan_id;
    if order.code != intent.code
        || order.direction != "buy"
        || i64::from(order.quantity) != intent.qty
        || Money::from_cny(intent.limit_price).map_err(|e| e.to_string())? != order.requested_price
    {
        return Err(format!("ledger intent mismatch {id}"));
    }
    let (status, trade_status) = match order.status {
        LedgerStatus::Rejected => {
            return queue::mark_terminal(
                conn,
                id,
                queue::STATUS_REJECTED,
                Some(plan),
                None,
                order.reason.as_deref(),
            )
        }
        LedgerStatus::Filled => (queue::STATUS_FILLED, "Filled"),
        LedgerStatus::NotFilled => (queue::STATUS_NOT_FILLED, "NotFilled"),
        LedgerStatus::Invalidated => (queue::STATUS_NOT_FILLED, "Invalidated"),
        _ => return Err("unexpected ledger fact".into()),
    };
    let trade_id = order.paper_trade_id.ok_or("missing paper trade id")?;
    let filled = order.status == LedgerStatus::Filled;
    let price = filled.then(|| order.requested_price.cny());
    conn.immediate_transaction::<_,Box<dyn std::error::Error>,_>(|conn| {
        queue::mark_terminal(conn,id,status,Some(plan),Some(trade_id),order.reason.as_deref())?;
        let linked=diesel::sql_query(
            "INSERT INTO paper_trade_decision(plan_id,decision_id)
             SELECT plan_id,?1 FROM paper_trades
             WHERE id=?2 AND plan_id=?3 AND code=?4 AND direction='buy' AND quantity=?5 AND status=?6
               AND fill_price IS ?7
             ON CONFLICT(plan_id) DO UPDATE SET decision_id=excluded.decision_id
             WHERE paper_trade_decision.decision_id=excluded.decision_id")
            .bind::<Text,_>(id).bind::<BigInt,_>(trade_id).bind::<Text,_>(plan)
            .bind::<Text,_>(&intent.code).bind::<BigInt,_>(intent.qty).bind::<Text,_>(trade_status)
            .bind::<diesel::sql_types::Nullable<diesel::sql_types::Double>,_>(price)
            .execute(conn)?;
        if linked!=1 {return Err(format!("trade or decision conflict {plan}").into());}
        let costs=decision_outcome::PaperCosts{
            fees:filled.then(||order.commission.cny()+order.stamp.cny()),
            observed_fill_price:price,modeled_slippage:None,
            cost_model_version:filled.then_some("paper_ledger_v1"),
        };
        decision_outcome::record_paper_entry_with_costs(conn,id,plan,if filled{intent.qty}else{0},price,order.reason.as_deref(),Some(&costs))?;
        Ok(())
    }).map_err(|e|e.to_string())
}

fn same_execution_session(created: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    let shanghai = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    let start = created.with_timezone(&shanghai).naive_local();
    let end = now.with_timezone(&shanghai).naive_local();
    let session = crate::calendar::session_at(end);
    start <= end
        && start.date() == end.date()
        && session.is_trading()
        && crate::calendar::session_at(start) == session
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_day_proposal_cannot_replay_a_morning_trigger_after_lunch() {
        let at = |t: &str| {
            format!("2026-12-14T{t}+08:00")
                .parse::<DateTime<Utc>>()
                .unwrap()
        };
        let morning = at("09:31:00");
        assert!(same_execution_session(morning, at("09:35:00")));
        assert!(!same_execution_session(morning, at("09:30:00")));
        assert!(!same_execution_session(morning, at("11:30:00")));
        assert!(!same_execution_session(morning, at("13:00:00")));
        assert!(!same_execution_session(
            morning,
            morning + chrono::Duration::days(1)
        ));
    }
}
