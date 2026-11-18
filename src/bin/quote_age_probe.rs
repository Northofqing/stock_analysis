//! 实时行情时延探针（2026-11-18）：打印 source_at 与本地时钟的差值。
//!
//!   set -a && . ./.env && set +a
//!   ./target/release/quote_age_probe 001216 002131 002421 600396 600667 600703

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db_path = std::env::var("STOCK_DB").ok().map(std::path::PathBuf::from);
    stock_analysis::database::DatabaseManager::init_retained_monitor(db_path)?;
    let codes: Vec<String> = std::env::args().skip(1).collect();
    let codes = if codes.is_empty() {
        vec!["600703".to_owned()]
    } else {
        codes
    };
    for round in 0..3 {
        let batch = stock_analysis::data_gateway::MarketDataGateway::new()
            .realtime_quote_coverage(&codes)
            .require_complete();
        match batch {
            Ok(batch) => {
                for quote in batch.records() {
                    let age = chrono::Utc::now()
                        .signed_duration_since(quote.source_at)
                        .num_milliseconds();
                    println!(
                        "round={round} {} price={} age_ms={age} source_at={} provider={:?}",
                        quote.code, quote.price, quote.source_at, quote.provider
                    );
                }
            }
            Err(error) => println!("round={round} batch error: {error}"),
        }
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    }
    Ok(())
}
