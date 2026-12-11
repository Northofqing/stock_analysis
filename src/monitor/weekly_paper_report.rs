//! 每周五收盘后的虚拟盘周报。
//!
//! 只读 PaperLedger 的账户/批次投影与 `paper_trades` 本周成交；不初始化或修改
//! 账本。报告在 monitor 的 15:05 收盘处理里生成，走现有飞书文本通道。
//!
//! 周收益必须有上周最后一个交易日的账户收盘基准；拿不到基准就明确写
//! “不可用”，不用启用日权益或成本反推。

use std::collections::BTreeMap;

use chrono::{Datelike, Duration, NaiveDate, Utc};
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Double, Nullable, Text};

use crate::database::DatabaseManager;
use crate::trading::paper_ledger::{AccountBinding, PaperLedger};
use crate::trading::paper_ledger_runtime::active_binding;

#[derive(QueryableByName)]
struct FillRow {
    #[diesel(sql_type = Text)]
    code: String,
    #[diesel(sql_type = Text)]
    name: String,
    #[diesel(sql_type = Text)]
    direction: String,
    #[diesel(sql_type = Nullable<Double>)]
    fill_price: Option<f64>,
    #[diesel(sql_type = BigInt)]
    quantity: i64,
    #[diesel(sql_type = Text)]
    ts: String,
}

/// 生成指定周五的虚拟盘周报。`week_end` 是交易日，窗口为本周一至 week_end。
pub fn render(db: &DatabaseManager, week_end: &str) -> Result<String, String> {
    let week_end_date = NaiveDate::parse_from_str(week_end, "%Y-%m-%d")
        .map_err(|e| format!("周报日期非法: {e}"))?;
    let week_start =
        week_end_date - Duration::days(i64::from(week_end_date.weekday().num_days_from_monday()));
    let week_start_text = week_start.format("%Y-%m-%d").to_string();
    let week_end_text = week_end_date.format("%Y-%m-%d").to_string();
    let baseline_date = crate::calendar::prev_trading_day(week_start);

    let binding: AccountBinding = active_binding()?;
    let clock = Utc::now;
    let ledger = PaperLedger::open(db, &clock);
    let view = ledger.read(&binding).map_err(|e| e.to_string())?;
    if !view.closes.contains_key(&week_end_date) {
        return Err(format!(
            "{week_end_date} 虚拟盘收盘估值尚未结算（需等 15:35 paper close 完成）"
        ));
    }

    let cash = view.cash.cny();
    let equity = view.equity().map_err(|e| e.to_string())?.cny();
    let market_value = equity - cash;
    let realized = view.realized_pnl.cny();
    let unrealized = view.unrealized_pnl().map_err(|e| e.to_string())?.cny();

    let mut holdings: BTreeMap<String, (String, i64, f64, f64, f64)> = BTreeMap::new();
    for lot in &view.lots {
        let mark = view
            .marks
            .get(&lot.code)
            .ok_or_else(|| format!("持仓 {} 缺少估值", lot.code))?;
        let qty = i64::from(lot.quantity);
        let cost = lot.basis_price.cny();
        let price = mark.price.cny();
        let entry = holdings
            .entry(lot.code.clone())
            .or_insert_with(|| (lot.name.clone(), 0, 0.0, price, 0.0));
        entry.1 += qty;
        entry.2 += cost * qty as f64;
        entry.4 += (price - cost) * qty as f64;
    }

    let mut conn = db.get_conn().map_err(|e| e.to_string())?;
    let fills: Vec<FillRow> = diesel::sql_query(
        "SELECT code, name, direction, fill_price, quantity, ts \
           FROM paper_trades \
          WHERE status = 'Filled' AND date(ts) >= ?1 AND date(ts) <= ?2 \
          ORDER BY ts, id",
    )
    .bind::<Text, _>(&week_start_text)
    .bind::<Text, _>(&week_end_text)
    .load(&mut conn)
    .map_err(|e| format!("读取本周虚拟盘成交失败: {e}"))?;

    let mut buy_n = 0usize;
    let mut sell_n = 0usize;
    let mut buy_amount = 0.0;
    let mut sell_amount = 0.0;
    let mut recent = Vec::new();
    for fill in &fills {
        let Some(price) = fill.fill_price.filter(|p| p.is_finite() && *p > 0.0) else {
            continue;
        };
        let amount = price * fill.quantity as f64;
        match fill.direction.as_str() {
            "buy" => {
                buy_n += 1;
                buy_amount += amount;
            }
            "sell" => {
                sell_n += 1;
                sell_amount += amount;
            }
            _ => continue,
        }
        recent.push(format!(
            "{} {} {} {:.2}×{}",
            fill.ts.get(0..16).unwrap_or(&fill.ts),
            fill.name,
            if fill.direction == "buy" {
                "买"
            } else {
                "卖"
            },
            price,
            fill.quantity
        ));
    }

    let weekly_return = view
        .closes
        .get(&baseline_date)
        .copied()
        .filter(|baseline| baseline.cny() > 0.0)
        .map(|baseline| (equity / baseline.cny() - 1.0) * 100.0);

    let mut out = String::new();
    out.push_str(&format!(
        "【虚拟盘周报 {week_start_text}~{week_end_text}】\n"
    ));
    out.push_str(&format!(
        "账户：总资产 {:.2}｜现金 {:.2}｜持仓市值 {:.2}\n",
        equity, cash, market_value
    ));
    match weekly_return {
        Some(value) => out.push_str(&format!(
            "本周收益：{:+.2}%（基准 {} 收盘权益）\n",
            value,
            baseline_date.format("%m-%d")
        )),
        None => out.push_str(&format!(
            "本周收益：不可用（缺少 {} 收盘权益基准）\n",
            baseline_date.format("%m-%d")
        )),
    }
    out.push_str(&format!(
        "本周成交：买入 {} 笔 / {:.2} 元，卖出 {} 笔 / {:.2} 元\n",
        buy_n, buy_amount, sell_n, sell_amount
    ));
    out.push_str(&format!(
        "累计：已实现 {:+.2}｜当前浮盈亏 {:+.2}｜估值截至 {}\n",
        realized,
        unrealized,
        view.as_of
            .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
            .format("%m-%d %H:%M")
    ));

    out.push_str(&format!("\n持仓 {} 只：\n", holdings.len()));
    for (code, (name, qty, cost, mark, pnl)) in &holdings {
        let cost_per_share = if *qty > 0 { *cost / *qty as f64 } else { 0.0 };
        out.push_str(&format!(
            "· {} {} {}股 成本{:.3} 现价{:.3} 浮盈亏{:+.2}\n",
            code, name, qty, cost_per_share, mark, pnl
        ));
    }
    if holdings.is_empty() {
        out.push_str("· 无持仓\n");
    }
    if !recent.is_empty() {
        out.push_str("\n本周最近成交：\n");
        for line in recent.iter().rev().take(5) {
            out.push_str(&format!("· {line}\n"));
        }
    }
    out.push_str("\n口径：PaperLedger 账户与本周 Filled 成交；非真实账户，不含未成交委托。");
    Ok(out)
}
