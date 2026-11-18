//! op 67 QualifiedTradingFacts 探针（2026-11-18）。
//!
//!   set -a && . ./.env && set +a
//!   STOCK_DB=data/stock_analysis.db ./target/release/qualified_facts_probe 001216 2026-11-18
//!
//! 只读：走本地桥 op 67（与 trading_fact_snapshot 生产者同一条路径）。

use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let code = std::env::args().nth(1).unwrap_or_else(|| "001216".to_owned());
    let date = std::env::args().nth(2).unwrap_or_else(|| "2026-11-18".to_owned());
    let exchange = match code.chars().next() {
        Some('6') => "Shanghai",
        Some('0') | Some('3') => "Shenzhen",
        _ => "Shanghai",
    };
    let bridge = stock_analysis::data_gateway::grpc_source::bridge_for("QualifiedTradingFacts")?;
    let params = json!({
        "instruments": [{"exchange": exchange, "code": code, "asset_class": "Equity"}],
        "dates": [date],
        "include": ["lifecycle", "price_band"],
    });
    match bridge.qualified_trading_facts_async(params).await {
        Ok(result) => {
            println!("admission={:?} blocker={:?}", result.admission, result.diagnostic_blocker);
            println!("records={}", result.records.len());
            for record in result.records.iter().take(3) {
                let text = String::from_utf8_lossy(&record.data);
                println!("record={}", text.chars().take(600).collect::<String>());
            }
        }
        Err(error) => {
            eprintln!("op67 失败: {error}");
            std::process::exit(1);
        }
    }
    Ok(())
}
