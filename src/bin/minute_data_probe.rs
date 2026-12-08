//! 分钟线探针（2026-11-17 新增）。
//!
//! 直接走 monitor 生产路径 `MarketCapabilitiesGateway::minute_data`（外部路由默认
//! ExternalV1），用来验证 7.4 的选源/合同是否真的把请求发出去。
//!
//!     set -a && . ./.env && set +a
//!     cargo run --bin minute_data_probe -- 600703 2026-11-16
//!     cargo run --bin minute_data_probe -- 600703            # 当日
//!
//! 只读，不落库。

use stock_analysis::data_gateway::MarketCapabilitiesGateway;
use chrono::NaiveDate;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = std::env::args().collect::<Vec<_>>();
    let code = args.get(1).cloned().unwrap_or_else(|| "600703".to_owned());
    let date = match args.get(2) {
        Some(raw) => Some(NaiveDate::parse_from_str(raw, "%Y-%m-%d")?),
        None => None,
    };
    let json_output = args.get(3).is_some_and(|arg| arg == "--json");

    println!("[MinuteProbe] code={code} date={date:?}");
    let db_path = std::env::var("STOCK_DB").ok().map(std::path::PathBuf::from);
    stock_analysis::database::DatabaseManager::init_retained_monitor(db_path)?;
    let gateway = MarketCapabilitiesGateway::new();
    match gateway.minute_data(&code, date).await {
        Ok(batch) => {
            let records = batch.records();
            if json_output {
                let rows: Vec<_> = records
                    .iter()
                    .map(|point| {
                        serde_json::json!({
                            "code": point.code,
                            "minute_at": point.minute_at,
                            "price": point.price,
                            "cumulative_quantity": point.cumulative_quantity,
                            "cumulative_amount": point.cumulative_amount,
                            "provider": format!("{:?}", point.provider),
                            "batch_id": point.batch_id,
                            "source_at": point.source_at,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string(&rows)?);
            } else {
                println!("[MinuteProbe] records={}", records.len());
                if let Some(first) = records.first() {
                    println!("[MinuteProbe] first={:?}", first.minute_at);
                }
                if let Some(last) = records.last() {
                    println!("[MinuteProbe] last={:?}", last.minute_at);
                }
                let evidence = batch.evidence();
                println!(
                    "[MinuteProbe] provider={:?} batch={} source_at={:?}",
                    evidence.provider, evidence.batch_id, evidence.source_at
                );
            }
        }
        Err(error) => {
            eprintln!("[MinuteProbe] 失败: {error}");
            std::process::exit(1);
        }
    }
    Ok(())
}
