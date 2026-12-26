//! ExternalV1（Windows gRPC）日线补缺工具。
//!
//! 本机桥 `HistoricalBars` 四路 provider 全挂时，用它从 Windows 侧的
//! ExternalV1 取日线。**只补缺，不覆盖**：目标 `(code,date)` 已存在则跳过，
//! 避免把 `tdx_day` 的成交额和来源标记冲掉（数据合同第 3 条第 4/5 款）。
//!
//! 用法：
//!   external_bars_import --codes 000001,600519 --date 2026-10-23 --window-days 10
//!   external_bars_import --missing-for-date 2026-10-23 --db <path>
//!   external_bars_import --codes 000001 --date 2026-10-23 --dry-run
//!
//! `--missing-for-date` 用库内 universe（`stock_daily` 全部 code）减去该日已有行，
//! 得到需要补的代码；文件同步失败后的兜底就走这条。
//!
//! 退出码：0 全部成功；2 有失败（明细已打印）；3 参数错误。

use std::path::PathBuf;
use std::time::Duration;

use stock_analysis::data_gateway::external_daily_bars::{
    exchange_for_code, fetch_daily_bars_window, ExternalDailyBar,
};

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

/// 数据来源标签：必须如实反映实际 provider，不能一律写 tencent-web。
fn source_label_for(provider: &str) -> String {
    match provider {
        "Tonghuashun" | "HithinkFinance" => "hithink-web".to_owned(),
        "Tencent" => "tencent-web".to_owned(),
        other if other.is_empty() => "external-web".to_owned(),
        other => format!("{}-web", other.to_ascii_lowercase()),
    }
}

/// 该日缺失的代码：库内 universe − 已有行。
fn missing_codes_for_date(db: &std::path::Path, date: &str) -> Result<Vec<String>, String> {
    let connection =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| format!("打开数据库失败: {error}"))?;
    let mut stmt = connection
        .prepare("SELECT code FROM stock_daily EXCEPT SELECT code FROM stock_daily WHERE date = ?1 ORDER BY code")
        .map_err(|e| format!("缺失代码查询失败: {e}"))?;
    let rows = stmt
        .query_map([date], |row| row.get::<_, String>(0))
        .map_err(|e| format!("缺失代码读取失败: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("缺失代码解码失败: {e}"))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let db_path = arg_value(&args, "--db")
        .map(PathBuf::from)
        .or_else(|| std::env::var("STOCK_DB").ok().map(PathBuf::from));
    let missing_for = arg_value(&args, "--missing-for-date");
    let target_date = match arg_value(&args, "--date").or_else(|| missing_for.clone()) {
        Some(raw) => raw,
        None => {
            eprintln!("缺少 --date 或 --missing-for-date（目标交易日 YYYY-MM-DD）");
            std::process::exit(3);
        }
    };
    let target = match chrono::NaiveDate::parse_from_str(&target_date, "%Y-%m-%d") {
        Ok(date) => date,
        Err(error) => {
            eprintln!("日期解析失败: {error}");
            std::process::exit(3);
        }
    };
    if target.to_string() != target_date || missing_for.as_ref().is_some_and(|d| d != &target_date)
    {
        eprintln!("交易日必须一致并使用 YYYY-MM-DD 格式");
        std::process::exit(3);
    }
    let codes: Vec<String> = match &missing_for {
        Some(date) => {
            let Some(db) = db_path.as_deref() else {
                eprintln!("--missing-for-date 需要 --db 或 STOCK_DB");
                std::process::exit(3);
            };
            match missing_codes_for_date(db, date) {
                Ok(codes) => codes,
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(3);
                }
            }
        }
        None => match arg_value(&args, "--codes") {
            Some(raw) => raw
                .split(',')
                .map(str::trim)
                .filter(|code| !code.is_empty())
                .map(str::to_owned)
                .collect(),
            None => {
                eprintln!("缺少 --codes 或 --missing-for-date");
                std::process::exit(3);
            }
        },
    };
    if codes.is_empty() {
        println!("done targets=0 fetched=0 inserted=0 existing=0 failed=0（该日无缺失）");
        return;
    }

    let Ok(limit) = arg_value(&args, "--limit")
        .as_deref()
        .unwrap_or("15")
        .parse::<u32>()
    else {
        eprintln!("--limit 需要正整数");
        std::process::exit(3);
    };
    let start = arg_value(&args, "--window-days")
        .as_deref()
        .unwrap_or("10")
        .parse::<u64>()
        .ok()
        .and_then(|days| target.checked_sub_days(chrono::Days::new(days)));
    let Some(start) = start.filter(|_| limit > 0) else {
        eprintln!("--window-days 超出范围或 --limit 为零");
        std::process::exit(3);
    };
    let dry_run = args.iter().any(|arg| arg == "--dry-run");
    let bundle = arg_value(&args, "--bundle")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("GRPC_MARKET_CLIENT_BUNDLE").map(PathBuf::from))
        .or_else(|| {
            let candidate = std::env::current_dir().ok()?.join("client-bundle");
            candidate.exists().then_some(candidate)
        });
    let bundle = match bundle {
        Some(path) => path,
        None => {
            eprintln!("找不到 client-bundle：请用 --bundle 或 GRPC_MARKET_CLIENT_BUNDLE");
            std::process::exit(3);
        }
    };

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("tokio runtime 失败: {error}");
            std::process::exit(3);
        }
    };

    let mut fetched = 0usize;
    let mut inserted = 0usize;
    let mut existing = 0usize;
    let mut failed: Vec<(String, String)> = Vec::new();
    let mut rows: Vec<ExternalDailyBar> = Vec::new();

    for (index, code) in codes.iter().enumerate() {
        let Some(exchange) = exchange_for_code(code) else {
            failed.push((code.clone(), "ExternalV1 不覆盖（非沪深股票）".to_owned()));
            continue;
        };
        match runtime.block_on(fetch_daily_bars_window(
            &bundle, exchange, code, start, target, limit,
        )) {
            Ok(bars) => match bars.into_iter().find(|bar| bar.date == target_date) {
                Some(bar) => {
                    fetched += 1;
                    rows.push(bar);
                }
                None => failed.push((code.clone(), format!("缺少目标日 {target_date} 的日线"))),
            },
            Err(error) => failed.push((code.clone(), error)),
        }
        if index % 200 == 199 {
            println!(
                "progress {}/{} fetched={} failed={}",
                index + 1,
                codes.len(),
                fetched,
                failed.len()
            );
        }
    }

    if dry_run {
        for bar in &rows {
            println!(
                "{} {} O={:.2} H={:.2} L={:.2} C={:.2} vol={:.0} amount={:?} provider={}",
                bar.code,
                bar.date,
                bar.open,
                bar.high,
                bar.low,
                bar.close,
                bar.volume,
                bar.amount,
                bar.provider
            );
        }
        println!(
            "dry_run targets={} fetched={} failed={}",
            codes.len(),
            fetched,
            failed.len()
        );
        for (code, error) in &failed {
            println!("  ! {code}: {error}");
        }
        if !failed.is_empty() {
            std::process::exit(2);
        }
        return;
    }

    let db_path = match db_path {
        Some(path) => path,
        None => {
            eprintln!("缺少 --db 或 STOCK_DB");
            std::process::exit(3);
        }
    };
    let connection = match rusqlite::Connection::open(&db_path) {
        Ok(connection) => connection,
        Err(error) => {
            eprintln!("打开数据库失败: {error}");
            std::process::exit(3);
        }
    };
    let _ = connection.busy_timeout(Duration::from_secs(30));

    for bar in &rows {
        // 只补缺：已存在的 (code,date) 一律跳过，保留既有来源与成交额。
        let source_label = source_label_for(&bar.provider);
        let changed = connection.execute(
            "INSERT INTO stock_daily (code, date, open, high, low, close, volume, amount, pct_chg, data_source) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
             ON CONFLICT(code, date) DO NOTHING",
            rusqlite::params![
                bar.code,
                bar.date,
                bar.open,
                bar.high,
                bar.low,
                bar.close,
                bar.volume,
                bar.amount,
                bar.pct_chg,
                source_label,
            ],
        );
        match changed {
            Ok(1) => inserted += 1,
            Ok(_) => existing += 1,
            Err(error) => failed.push((format!("{} {}", bar.code, bar.date), error.to_string())),
        }
    }

    println!(
        "done targets={} fetched={} inserted={} existing={} failed={}",
        codes.len(),
        fetched,
        inserted,
        existing,
        failed.len()
    );
    for (code, error) in &failed {
        println!("  ! {code}: {error}");
    }
    if !failed.is_empty() {
        std::process::exit(2);
    }
}
