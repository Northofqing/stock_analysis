//! 只读 FIFO 批次成本报告（方案 B 的数据门槛检查）。
//!
//! 先尝试完整 FIFO；若旧成交不完整，则允许用“上一份已确认快照”作为
//! opening lot 做 snapshot-anchored 回放。anchored 结果必须标 `ANCHOR`，
//! 其成本仍是券商摊薄成本，不能当精确批次成本做止损。
//!
//! 不初始化 DatabaseManager、不跑迁移、不写库。

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use stock_analysis::portfolio::fifo_cost::{
    reconcile_snapshot, replay_fifo, replay_fifo_with_anchor, CostTrade,
};

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|arg| arg == flag)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let db_path = arg_value(&args, "--db")
        .map(PathBuf::from)
        .ok_or("missing --db <stock_analysis.db>")?;
    let strict = has_flag(&args, "--strict");
    let codes_filter: Option<HashSet<String>> = arg_value(&args, "--codes").map(|value| {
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

    // The prior snapshot is the last state before the latest trades. It is an
    // anchor, not a lot-level delivery statement.
    let prior: Option<(String, String)> = conn
        .query_row(
            "SELECT snapshot_id, effective_at FROM user_position_snapshot
              ORDER BY id DESC LIMIT 1 OFFSET 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let mut anchor_items: HashMap<String, (u64, f64)> = HashMap::new();
    let mut prior_effective_at = String::new();
    if let Some((prior_id, effective_at)) = prior {
        prior_effective_at = effective_at;
        let mut stmt = conn.prepare(
            "SELECT code, quantity, cost_price FROM user_position_snapshot_item
              WHERE snapshot_id = ?1",
        )?;
        let rows = stmt.query_map([&prior_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)? as u64,
                row.get::<_, f64>(2)?,
            ))
        })?;
        for row in rows {
            let (code, quantity, cost) = row?;
            if let Some(filter) = &codes_filter {
                if !filter.contains(&code) {
                    continue;
                }
            }
            anchor_items.insert(code, (quantity, cost));
        }
    }

    println!(
        "snapshot_id={snapshot_id} codes={} anchor_snapshot_at={}",
        snapshot.len(),
        if prior_effective_at.is_empty() {
            "-"
        } else {
            &prior_effective_at
        }
    );
    let mut failed = 0usize;
    let mut estimated = 0usize;
    let mut codes: Vec<String> = snapshot.keys().cloned().collect();
    codes.sort();
    for code in codes {
        let trades = trades_by_code.get(&code).cloned().unwrap_or_default();
        let snapshot_shares = snapshot[&code];
        let single = HashMap::from([(code.clone(), snapshot_shares)]);

        let full = replay_fifo(&code, &trades);
        let full_ok = full
            .as_ref()
            .ok()
            .is_some_and(|result| reconcile_snapshot(result, &single).is_ok());

        let (result, basis, fallback_reason) = if full_ok {
            (full.expect("checked above"), "FIFO".to_owned(), None)
        } else if let Some((anchor_shares, anchor_cost)) = anchor_items.get(&code) {
            let anchor = (*anchor_shares, *anchor_cost);
            match replay_fifo_with_anchor(
                &code,
                Some((&prior_effective_at, anchor.0, anchor.1)),
                &trades,
            ) {
                Ok(result) if reconcile_snapshot(&result, &single).is_ok() => (
                    result,
                    "ANCHOR".to_owned(),
                    Some(format!(
                        "full_fifo_unclosed; anchor={}@{:.4}",
                        anchor.0, anchor.1
                    )),
                ),
                Ok(_) => {
                    failed += 1;
                    println!(
                        "{code} MISMATCH snapshot={snapshot_shares} anchor={} shares@ {:.4}",
                        anchor.0, anchor.1
                    );
                    continue;
                }
                Err(error) => {
                    failed += 1;
                    println!("{code} ERROR snapshot={snapshot_shares} anchor_error={error}");
                    continue;
                }
            }
        } else {
            failed += 1;
            println!(
                "{code} ERROR snapshot={snapshot_shares} trades={} error={:?}",
                trades.len(),
                full.err()
            );
            continue;
        };

        let fifo_shares = result.shares_for(&code);
        let avg = result
            .average_cost_for(&code)
            .map(|value| format!("{value:.4}"))
            .unwrap_or_else(|| "-".to_owned());
        let realized = result.realized_pnl_for(&code);
        if basis == "ANCHOR" {
            estimated += 1;
        }
        println!(
            "{code} OK basis={basis} shares={fifo_shares} snapshot={snapshot_shares} avg_cost={avg} realized={realized:+.2} trades={} note={}",
            trades.len(),
            fallback_reason.unwrap_or_default()
        );
    }
    if failed > 0 {
        println!("\n{failed} 个代码未闭合：不得写入 FIFO 批次成本，请补全历史交割单/成交流水。");
        std::process::exit(1);
    }
    if strict && estimated > 0 {
        println!("\n{estimated} 个代码使用 ANCHOR，--strict 下不得进入精确 FIFO 接线。");
        std::process::exit(2);
    }
    println!(
        "\n全部代码闭合：{} 个 FIFO，{} 个 ANCHOR（ANCHOR 成本仍是券商摊薄成本，不可用于成本型止损）。",
        snapshot.len() - estimated,
        estimated
    );
    Ok(())
}
