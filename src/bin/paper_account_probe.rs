//! 独立模拟账本账户指标探针（2026-11-18）。
//!
//! 用法：
//!   set -a && . ./.env && set +a
//!   STOCK_DB=data/stock_analysis.db ./target/release/paper_account_probe
//!
//! 只读：调用 monitor 生产同一函数 `paper_ledger_runtime::account_metrics()`，
//! 打印 BR-134 需要的四项以及 pnl 基准来源，用于定位“哪项缺”。

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db_path = std::env::var("STOCK_DB").ok().map(std::path::PathBuf::from);
    stock_analysis::database::DatabaseManager::init_retained_monitor(db_path)?;
    stock_analysis::broker::detect_and_register()?;

    match stock_analysis::trading::paper_ledger_runtime::account_metrics() {
        Ok(paper) => {
            println!("epoch={} version={}", paper.binding.epoch_id, paper.version);
            println!(
                "cash={:.2} market={:.2} equity={:.2} effective_at={}",
                paper.cash, paper.market_value, paper.total_assets, paper.effective_at
            );
            println!(
                "valuation_source={} pnl_period={:?}",
                paper.valuation_source, paper.pnl_period
            );
            println!(
                "today_pnl_pct={:?} consecutive_stop_loss_n={:?} total_pos_cheng={:?}",
                paper.metrics.today_pnl_pct,
                paper.metrics.consecutive_stop_loss_n,
                paper.metrics.total_pos_cheng
            );
            println!("metrics_complete={}", paper.metrics.is_complete());
        }
        Err(error) => {
            eprintln!("account_metrics 失败: {error}");
            std::process::exit(1);
        }
    }
    Ok(())
}
