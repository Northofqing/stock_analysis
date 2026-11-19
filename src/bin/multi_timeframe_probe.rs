//! 多周期评估只读探针（2026-11-19）：验证 8 个交易日 60min 聚合后能产出评估。
//!
//!   set -a && . ./.env && set +a
//!   ./target/release/multi_timeframe_probe 600703

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db_path = std::env::var("STOCK_DB").ok().map(std::path::PathBuf::from);
    stock_analysis::database::DatabaseManager::init_retained_monitor(db_path)?;
    let code = std::env::args().nth(1).unwrap_or_else(|| "600703".to_owned());
    match stock_analysis::pipeline::multi_timeframe_assessment(&code).await {
        Ok(Some(assessment)) => {
            println!(
                "present=true code={code} hit={}/5 ready={} signals={:?} risks={:?}",
                assessment.hit_count,
                assessment.ready(),
                assessment.signals,
                assessment.risks
            );
        }
        Ok(None) => println!("present=false code={code} (bars 足够但无信号，或不足 30/20)"),
        Err(error) => println!("error code={code}: {error}"),
    }
    Ok(())
}
