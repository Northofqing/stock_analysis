//! 只读 FIFO 批次成本报告（方案 B 的数据门槛检查）。
//!
//! 不初始化 DatabaseManager，不跑迁移、不写库。它只回答：
//! - 已确认成交按 FIFO 回放后，剩余多少股、批次成本多少；
//! - 是否与最新用户持仓快照闭合；
//! - 不闭合的票，差多少股，必须先补交割单/历史流水。
//!
//! 用法：
//!   cargo run --bin fifo_cost_report -- --db <path>
//!   cargo run --bin fifo_cost_report -- --db <path> --codes 001216,002131

use rusqlite::{Connection, OpenFlags};
use std::collections::HashMap;
use std::path::PathBuf;
use stock_analysis::portfolio::fifo_cost::{reconcile_snapshot, replay_fifo, CostTrade, FifoError};

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let db_path = arg_value(&args, "--db")
        .map(PathBuf::from)
        .ok_or("missing --db <stock_analysis.db>")?;
    let codes_filter: Option<std::collections::HashSet<String>> =
        arg_value(&args, "--codes").map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|code| !code.is_empty())
                .map(str::to_owned)
                .collect()
        });
    let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;

    let mut stmt = conn.prepare(
        "SELECT code, direction, price, shares,
                COALESCE(commission_amount,0) + COALESCE(stamp_tax_amount,0) + COALESCE(slippage_amount,0),
                traded_at
           FROM trades
          WHERE source IN ('manual_broker','manual')
            AND COALESCE(reason,'') <> 'virtual'
          ORDER BY code, traded_at, id",
    )?;
    let mut trades_by_code: HashMap<String, Vec<CostTrade>> = HashMap::new();
    let rows = stmt.query_map([], |row| {
        Ok(CostTrade {
            code: row.get(0)?,
            direction: row.get(1)?,
            price: row.get(2)?,
            shares: row.get::<_, i64>(3)? as u64,
            fees: row.get(4)?,
            traded_at: row.get(5)?,
        })
    })?;
    for row in rows {
        let trade = row?;
        if let Some(filter) = &codes_filter {
            if !filter.contains(&trade.code) {
                continue;
            }
        }
        trades_by_code
            .entry(trade.code.clone())
            .or_default()
            .push(trade);
    }

    let snapshot_id: String = conn.query_row(
        "SELECT snapshot_id FROM user_position_snapshot ORDER BY id DESC LIMIT 1",
        [],
        |row| row.get(0),
    )?;
    let mut snapshot = HashMap::new();
    let mut stmt = conn
        .prepare("SELECT code, quantity FROM user_position_snapshot_item WHERE snapshot_id = ?1")?;
    let rows = stmt.query_map([&snapshot_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
    })?;
    for row in rows {
        let (code, quantity) = row?;
        if let Some(filter) = &codes_filter {
            if !filter.contains(&code) {
                continue;
            }
        }
        snapshot.insert(code, quantity);
    }

    println!("snapshot_id={snapshot_id} codes={}", snapshot.len());
    let mut failed = 0usize;
    let mut codes: Vec<String> = snapshot.keys().cloned().collect();
    codes.sort();
    for code in codes {
        let trades = trades_by_code.get(&code).cloned().unwrap_or_default();
        let snapshot_shares = snapshot[&code];
        match replay_fifo(&code, &trades) {
            Ok(result) => {
                let fifo_shares = result.shares_for(&code);
                let avg = result
                    .average_cost_for(&code)
                    .map(|value| format!("{value:.4}"))
                    .unwrap_or_else(|| "-".to_owned());
                let realized = result.realized_pnl_for(&code);
                let single = HashMap::from([(code.clone(), snapshot_shares)]);
                match reconcile_snapshot(&result, &single) {
                    Ok(()) => println!(
                        "{code} OK fifo_shares={fifo_shares} snapshot={snapshot_shares} avg_cost={avg} realized={realized:+.2} trades={}",
                        trades.len()
                    ),
                    Err(errors) => {
                        failed += 1;
                        println!(
                            "{code} MISMATCH fifo_shares={fifo_shares} snapshot={snapshot_shares} delta={:+} avg_cost={avg} errors={errors:?}",
                            snapshot_shares as i64 - fifo_shares as i64
                        );
                    }
                }
            }
            Err(error) => {
                failed += 1;
                println!(
                    "{code} ERROR snapshot={snapshot_shares} trades={} error={error}",
                    trades.len()
                );
                if matches!(error, FifoError::SellExceedsPosition { .. }) {
                    println!("  -> 台账卖出超过买入，历史成交不完整，不能做 FIFO");
                }
            }
        }
    }
    if failed > 0 {
        println!("\n{failed} 个代码未闭合：不得写入 FIFO 批次成本，请补全历史交割单/成交流水。");
        std::process::exit(1);
    }
    println!("\n全部代码闭合：可以进入 FIFO 批次成本接线。");
    Ok(())
}
