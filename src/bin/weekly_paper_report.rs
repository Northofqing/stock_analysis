//! 虚拟盘周报预览：只读生产账本，输出到 stdout，不推送、不写 marker。
//!
//! 用法（在运行根执行，确保 .env 与 data/stock_analysis.db 正确）：
//!   STOCK_DB=<path> weekly_paper_report --date 2026-12-11

use std::path::PathBuf;

use stock_analysis::database::DatabaseManager;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut date = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--date" {
            date = args.next();
        }
    }
    let date = date.ok_or("用法: weekly_paper_report --date YYYY-MM-DD")?;

    let db_path = std::env::var("STOCK_DB")
        .ok()
        .map(PathBuf::from)
        .or_else(|| {
            let runtime = std::env::var("HOME").ok().map(|home| {
                PathBuf::from(home)
                    .join(".local/share/stock-analysis-runtime/data/stock_analysis.db")
            })?;
            runtime.exists().then_some(runtime)
        });
    DatabaseManager::init(db_path)?;
    let db = DatabaseManager::try_get().ok_or("数据库未初始化")?;
    println!(
        "{}",
        stock_analysis::monitor::weekly_paper_report::render(db, &date)?
    );
    Ok(())
}
