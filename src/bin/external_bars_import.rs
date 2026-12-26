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
//!   external_bars_import --codes 920522 --date 2026-12-25 --source tdx-day --dry-run
//!   external_bars_import --codes 600519 --date 2026-12-25 --source tdx-outcome --dry-run
//! 默认 hithink 保留区间语义。两种 TDX 模式只写目标日，文件由 Windows 读取。
//!
//! `--missing-for-date` 从日线历史和当日板块快照中的北交所代码里扣除已有行。
//! 只写来源提供的涨跌幅，缺失值保持 NULL。
//!
//! 退出码：0 全部成功；2 有失败（明细已打印）；3 参数错误。

use std::path::PathBuf;
use std::time::Duration;

use stock_analysis::data_gateway::external_daily_bars::{
    exchange_for_code, fetch_daily_bars_window, fetch_file_day, fetch_file_outcome,
    ExternalDailyBar,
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
        "Tdx" => "tdx-day-file".to_owned(),
        "Tencent" => "tencent-web".to_owned(),
        other if other.is_empty() => "external-web".to_owned(),
        other => format!("{}-web", other.to_ascii_lowercase()),
    }
}

/// 北交所标的可能从未入过日线库。仅从同日快照补充，兼容没有快照表的旧库。
fn missing_codes_for_date(db: &std::path::Path, date: &str) -> Result<Vec<String>, String> {
    let connection =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| format!("打开数据库失败: {error}"))?;
    let has_snapshot: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='board_member_snapshot')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("板块快照表检查失败: {e}"))?;
    let members = if has_snapshot {
        "UNION SELECT instrument_code FROM board_member_snapshot
         WHERE trade_date = ?1 AND instrument_code GLOB '92[0-9][0-9][0-9][0-9]'"
    } else {
        ""
    };
    // 先按代码索引去重，避免把同一证券多年的日线逐条送入 UNION。
    let mut stmt = connection
        .prepare(&format!(
            "SELECT DISTINCT code FROM stock_daily {members}
             EXCEPT SELECT code FROM stock_daily WHERE date = ?1 ORDER BY code"
        ))
        .map_err(|e| format!("缺失代码查询失败: {e}"))?;
    let rows = stmt
        .query_map([date], |row| row.get::<_, String>(0))
        .map_err(|e| format!("缺失代码读取失败: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("缺失代码解码失败: {e}"))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let source = arg_value(&args, "--source");
    let source = match source.as_deref() {
        None if !args.iter().any(|a| a == "--source") => "hithink",
        Some("hithink") => "hithink",
        Some(s @ ("tdx-day" | "tdx-outcome"))
            if !args
                .iter()
                .any(|a| matches!(a.as_str(), "--limit" | "--window-days")) =>
        {
            s
        }
        _ => {
            eprintln!("--source 仅接受 hithink、tdx-day 或 tdx-outcome，TDX 不接受 --limit 或 --window-days");
            std::process::exit(3);
        }
    };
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
            failed.push((code.clone(), "无法识别为当前沪深北 A 股代码".to_owned()));
            continue;
        };
        let result = match source {
            "tdx-day" => runtime
                .block_on(fetch_file_day(&bundle, code, target))
                .map(|bar| vec![bar]),
            "tdx-outcome" => runtime.block_on(fetch_file_outcome(&bundle, code, target)),
            _ => runtime.block_on(fetch_daily_bars_window(
                &bundle, exchange, code, start, target, limit,
            )),
        };
        match result {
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
                "{} {} O={:.2} H={:.2} L={:.2} C={:.2} vol={:.2} amount={:?} provider={}",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_source_never_claims_to_be_local_or_web() {
        assert_eq!(source_label_for("Tdx"), "tdx-day-file");
        assert_eq!(source_label_for("Tonghuashun"), "hithink-web");
    }

    #[test]
    fn missing_codes_include_only_same_day_new_members_once_and_keep_legacy_databases() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = rusqlite::Connection::open(file.path()).unwrap();
        db.execute_batch(
            "CREATE TABLE stock_daily(code TEXT, date TEXT);
             INSERT INTO stock_daily VALUES
               ('600519','2026-12-23'), ('600519','2026-12-24'), ('920523','2026-12-25');",
        )
        .unwrap();
        let missing = || missing_codes_for_date(file.path(), "2026-12-25").unwrap();
        assert_eq!(missing(), ["600519"]);

        db.execute_batch(
            "CREATE TABLE board_member_snapshot(instrument_code TEXT, trade_date TEXT);
             INSERT INTO board_member_snapshot VALUES
               ('920522','2026-12-25'), ('920522','2026-12-25'),
               ('920523','2026-12-25'), ('920524','2026-12-24'),
               ('920525','2026-12-28'), ('830799','2026-12-25'),
               ('92oops','2026-12-25'), ('000001','2026-12-25');",
        )
        .unwrap();
        assert_eq!(missing(), ["600519", "920522"]);
    }
}
