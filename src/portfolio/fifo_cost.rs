//! FIFO 批次成本（方案 B）。
//!
//! 只处理已经确认的真实成交，不读取券商摊薄成本。输出剩余批次、FIFO 单位
//! 成本和已实现盈亏；若台账无法与最新快照闭合，调用方必须 fail-closed，
//! 不能把推算值写成真实成本。

use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub struct CostTrade {
    pub code: String,
    pub direction: String,
    pub price: f64,
    pub shares: u64,
    pub fees: f64,
    pub traded_at: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FifoLot {
    pub code: String,
    pub opened_at: String,
    pub shares: u64,
    pub unit_cost: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RealizedLot {
    pub code: String,
    pub opened_at: String,
    pub closed_at: String,
    pub shares: u64,
    pub cost_unit: f64,
    pub sell_unit: f64,
    pub pnl: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FifoResult {
    pub lots: Vec<FifoLot>,
    pub realized: Vec<RealizedLot>,
    pub total_fees: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FifoError {
    InvalidTrade(String),
    SellExceedsPosition {
        code: String,
        wanted: u64,
        available: u64,
    },
    SnapshotMismatch {
        code: String,
        fifo_shares: u64,
        snapshot_shares: u64,
    },
    EmptyCode,
}

impl std::fmt::Display for FifoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for FifoError {}

impl FifoResult {
    pub fn shares_for(&self, code: &str) -> u64 {
        self.lots
            .iter()
            .filter(|lot| lot.code == code)
            .map(|lot| lot.shares)
            .sum()
    }

    /// 剩余批次加权平均成本；没有剩余返回 None。
    pub fn average_cost_for(&self, code: &str) -> Option<f64> {
        let mut shares = 0u64;
        let mut notional = 0.0;
        for lot in self.lots.iter().filter(|lot| lot.code == code) {
            shares += lot.shares;
            notional += lot.unit_cost * lot.shares as f64;
        }
        (shares > 0).then_some(notional / shares as f64)
    }

    pub fn realized_pnl_for(&self, code: &str) -> f64 {
        self.realized
            .iter()
            .filter(|lot| lot.code == code)
            .map(|lot| lot.pnl)
            .sum()
    }
}

fn validate_trade(trade: &CostTrade) -> Result<(), FifoError> {
    if trade.code.trim().is_empty() {
        return Err(FifoError::EmptyCode);
    }
    if trade.shares == 0
        || !trade.price.is_finite()
        || trade.price <= 0.0
        || !trade.fees.is_finite()
        || trade.fees < 0.0
    {
        return Err(FifoError::InvalidTrade(format!(
            "{} {} price={} shares={} fees={}",
            trade.code, trade.direction, trade.price, trade.shares, trade.fees
        )));
    }
    if !matches!(trade.direction.as_str(), "buy" | "sell") {
        return Err(FifoError::InvalidTrade(format!(
            "{} unknown direction={}",
            trade.code, trade.direction
        )));
    }
    Ok(())
}

/// Replay one code's confirmed trades in chronological order. Fees are
/// included in lot cost (buy) and realized P&L (sell), never silently dropped.
pub fn replay_fifo(code: &str, trades: &[CostTrade]) -> Result<FifoResult, FifoError> {
    replay_fifo_with_anchor(code, None, trades)
}

/// Snapshot-anchored replay: treat the last confirmed snapshot as one opening
/// lot at its broker cost, then replay only trades after that snapshot. This
/// closes current positions when pre-snapshot lot history is unavailable, but
/// the anchor cost remains a diluted broker cost and must be labelled as such.
pub fn replay_fifo_with_anchor(
    code: &str,
    anchor: Option<(&str, u64, f64)>,
    trades: &[CostTrade],
) -> Result<FifoResult, FifoError> {
    let mut ordered = trades
        .iter()
        .filter(|trade| trade.code == code)
        .cloned()
        .collect::<Vec<_>>();
    // `trades` has both `YYYY-MM-DD HH:MM:SS` and RFC3339 `T` timestamps.
    // Normalize only for ordering; the original timestamp stays in the lot.
    fn order_key(value: &str) -> String {
        value.get(0..19).unwrap_or(value).replace('T', " ")
    }
    ordered.sort_by(|left, right| {
        order_key(&left.traded_at)
            .cmp(&order_key(&right.traded_at))
            .then_with(|| left.code.cmp(&right.code))
    });
    if let Some((opened_at, shares, unit_cost)) = anchor {
        if shares == 0 || !unit_cost.is_finite() || unit_cost <= 0.0 {
            return Err(FifoError::InvalidTrade(format!(
                "{} invalid anchor shares={} cost={}",
                code, shares, unit_cost
            )));
        }
        let anchor_at = order_key(opened_at);
        ordered.retain(|trade| order_key(&trade.traded_at) > anchor_at);
        ordered.insert(
            0,
            CostTrade {
                code: code.to_owned(),
                direction: "buy".to_owned(),
                price: unit_cost,
                shares,
                fees: 0.0,
                traded_at: opened_at.to_owned(),
            },
        );
    }

    let mut lots: Vec<FifoLot> = Vec::new();
    let mut realized = Vec::new();
    let mut total_fees = 0.0;
    for trade in &ordered {
        validate_trade(trade)?;
        total_fees += trade.fees;
        if trade.direction == "buy" {
            let gross = trade.price * trade.shares as f64;
            let unit_cost = (gross + trade.fees) / trade.shares as f64;
            lots.push(FifoLot {
                code: trade.code.clone(),
                opened_at: trade.traded_at.clone(),
                shares: trade.shares,
                unit_cost,
            });
            continue;
        }

        let mut remaining = trade.shares;
        let sell_unit = trade.price;
        let mut matched = 0u64;
        while remaining > 0 {
            let Some(index) = lots.iter().position(|lot| lot.shares > 0) else {
                return Err(FifoError::SellExceedsPosition {
                    code: trade.code.clone(),
                    wanted: trade.shares,
                    available: trade.shares - remaining,
                });
            };
            let take = remaining.min(lots[index].shares);
            let lot = &mut lots[index];
            let fee_part = if trade.shares > 0 {
                trade.fees * take as f64 / trade.shares as f64
            } else {
                0.0
            };
            let pnl = (sell_unit - lot.unit_cost) * take as f64 - fee_part;
            realized.push(RealizedLot {
                code: trade.code.clone(),
                opened_at: lot.opened_at.clone(),
                closed_at: trade.traded_at.clone(),
                shares: take,
                cost_unit: lot.unit_cost,
                sell_unit,
                pnl,
            });
            lot.shares -= take;
            remaining -= take;
            matched += take;
        }
        if matched != trade.shares {
            return Err(FifoError::InvalidTrade(format!(
                "{} sell matched={} wanted={}",
                trade.code, matched, trade.shares
            )));
        }
    }
    lots.retain(|lot| lot.shares > 0);
    Ok(FifoResult {
        lots,
        realized,
        total_fees,
    })
}

/// Every code in the snapshot must close against the FIFO replay. A mismatch
/// means the trade history is incomplete (opening position or missing fills),
/// so callers must not publish a FIFO cost for that code.
pub fn reconcile_snapshot(
    result: &FifoResult,
    snapshot: &HashMap<String, u64>,
) -> Result<(), Vec<FifoError>> {
    let mut errors = Vec::new();
    for (code, snapshot_shares) in snapshot {
        let fifo_shares = result.shares_for(code);
        if fifo_shares != *snapshot_shares {
            errors.push(FifoError::SnapshotMismatch {
                code: code.clone(),
                fifo_shares,
                snapshot_shares: *snapshot_shares,
            });
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trade(code: &str, direction: &str, price: f64, shares: u64, at: &str) -> CostTrade {
        CostTrade {
            code: code.to_owned(),
            direction: direction.to_owned(),
            price,
            shares,
            fees: 0.0,
            traded_at: at.to_owned(),
        }
    }

    #[test]
    fn fifo_consumes_oldest_lot_and_reports_realized() {
        let trades = vec![
            trade("000001", "buy", 10.0, 100, "2026-01-02"),
            trade("000001", "buy", 12.0, 100, "2026-01-03"),
            trade("000001", "sell", 15.0, 150, "2026-01-04"),
        ];
        let result = replay_fifo("000001", &trades).expect("replay");
        assert_eq!(result.shares_for("000001"), 50);
        assert_eq!(result.average_cost_for("000001"), Some(12.0));
        assert_eq!(result.realized.len(), 2);
        assert!((result.realized[0].pnl - 500.0).abs() < 1e-9);
        assert!((result.realized[1].pnl - 150.0).abs() < 1e-9);
    }

    #[test]
    fn buy_fees_enter_lot_cost_and_sell_fees_reduce_pnl() {
        let mut buy = trade("000001", "buy", 10.0, 100, "2026-01-02");
        buy.fees = 5.0;
        let mut sell = trade("000001", "sell", 11.0, 100, "2026-01-03");
        sell.fees = 2.0;
        let result = replay_fifo("000001", &[buy, sell]).expect("replay");
        assert_eq!(result.shares_for("000001"), 0);
        assert!((result.realized[0].pnl - 93.0).abs() < 1e-9);
        assert!((result.total_fees - 7.0).abs() < 1e-9);
    }

    #[test]
    fn oversell_fails_closed() {
        let trades = vec![
            trade("000001", "buy", 10.0, 100, "2026-01-02"),
            trade("000001", "sell", 11.0, 200, "2026-01-03"),
        ];
        assert!(matches!(
            replay_fifo("000001", &trades),
            Err(FifoError::SellExceedsPosition {
                wanted: 200,
                available: 100,
                ..
            })
        ));
    }

    #[test]
    fn snapshot_mismatch_is_reported_per_code() {
        let trades = vec![trade("000001", "buy", 10.0, 100, "2026-01-02")];
        let result = replay_fifo("000001", &trades).expect("replay");
        let snapshot = HashMap::from([("000001".to_owned(), 1100)]);
        let errors = reconcile_snapshot(&result, &snapshot).expect_err("mismatch");
        assert_eq!(
            errors,
            vec![FifoError::SnapshotMismatch {
                code: "000001".to_owned(),
                fifo_shares: 100,
                snapshot_shares: 1100
            }]
        );
    }

    #[test]
    fn anchor_closes_current_position_and_ignores_older_trades() {
        let trades = vec![
            trade("000001", "buy", 8.0, 1000, "2026-06-01"),
            trade("000001", "sell", 9.0, 1000, "2026-06-02"),
            trade("000001", "buy", 4.8, 1000, "2026-12-09"),
        ];
        let result = replay_fifo_with_anchor(
            "000001",
            Some(("2026-12-07T17:15:48+08:00", 100, 5.37)),
            &trades,
        )
        .expect("anchor replay");
        assert_eq!(result.shares_for("000001"), 1100);
        let expected = (100.0 * 5.37 + 1000.0 * 4.8) / 1100.0;
        assert!((result.average_cost_for("000001").unwrap() - expected).abs() < 1e-9);
    }
}
