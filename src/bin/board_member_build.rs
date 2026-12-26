//! 板块成分反查表构建。
//!
//!     STOCK_DB=<path> GRPC_MARKET_CLIENT_BUNDLE=<绝对目录> \
//!       board_member_build                 # 全市场（stock_concepts 里的 6 位代码）
//!     ... board_member_build --codes 600396,000338
//!     ... board_member_build --limit 100    # 先跑一小批验证
//!     ... board_member_build --from-ranking --date 2026-12-25 --coverage-dir data/board_coverage
//! 补归档只允许最近已收盘交易日，须两榜前十、完整成分及同日来源。
//!
//! 数据源只给「票 → 板块」，这里反向落成 `board_member`，
//! 供 P5 板块轮动做「板块 → 成分股」。

#[path = "monitor/board_coverage.rs"]
mod board_coverage;
use std::path::PathBuf;

use diesel::prelude::*;
use diesel::sql_types::Text;

use stock_analysis::database::DatabaseManager;
use stock_analysis::monitor::board_member;

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn require_archive_ranks(conn: &mut SqliteConnection, date: &str) -> Result<(), String> {
    #[derive(QueryableByName)]
    struct Count {
        #[diesel(sql_type=diesel::sql_types::BigInt)]
        n: i64,
    }
    let count = diesel::sql_query(
        "SELECT COUNT(*) n FROM (
        SELECT rank_fid FROM board_ranking_daily
        WHERE trade_date=?1 AND rank_fid IN ('f3','f62') AND rank_position BETWEEN 0 AND 9
            AND board_code GLOB 'BK[0-9][0-9][0-9][0-9]'
        GROUP BY rank_fid HAVING COUNT(DISTINCT rank_position)=10 AND COUNT(DISTINCT board_code)=10
    )",
    )
    .bind::<Text, _>(date)
    .get_result::<Count>(conn)
    .map_err(|e| e.to_string())?;
    if count.n != 2 {
        return Err("补归档需要涨幅和资金两份行业榜的完整前十，请先重建指定日榜单".into());
    }
    Ok(())
}

#[test]
fn archive_needs_both_rankings_even_when_one_has_ten_boards() {
    use diesel::connection::SimpleConnection;
    let mut c = SqliteConnection::establish(":memory:").unwrap();
    c.batch_execute("CREATE TABLE board_ranking_daily(trade_date TEXT,rank_fid TEXT,rank_position INTEGER,board_code TEXT);
        WITH RECURSIVE ranks(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM ranks WHERE i<9)
        INSERT INTO board_ranking_daily SELECT '2026-12-25','f3',i,printf('BK%04d',i) FROM ranks").unwrap();
    assert!(require_archive_ranks(&mut c, "2026-12-25").is_err());
    c.batch_execute("INSERT INTO board_ranking_daily SELECT trade_date,'f62',rank_position,board_code FROM board_ranking_daily").unwrap();
    require_archive_ranks(&mut c, "2026-12-25").unwrap();
    assert!(require_archive_ranks(&mut c, "2026-12-24").is_err());
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args: Vec<String> = std::env::args().collect();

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

    let coverage_dir = arg_value(&args, "--coverage-dir").map(PathBuf::from);
    if args.iter().any(|a| a == "--coverage-dir")
        && (coverage_dir.is_none() || !args.iter().any(|a| a == "--from-ranking"))
    {
        return Err("--coverage-dir 需要目录和 --from-ranking".into());
    }
    if let Err(error) = DatabaseManager::init(db_path) {
        eprintln!("数据库初始化失败: {error}");
        std::process::exit(1);
    }
    let db = match DatabaseManager::try_get() {
        Some(db) => db,
        None => {
            eprintln!("数据库未初始化");
            std::process::exit(1);
        }
    };

    // 榜单模式：当日板块榜 top N → 成分股 → board_member（P5 选票入口用）。
    if args.iter().any(|arg| arg == "--from-ranking") {
        let date = arg_value(&args, "--date").unwrap_or_else(|| {
            chrono::Local::now()
                .date_naive()
                .format("%Y-%m-%d")
                .to_string()
        });
        let top = arg_value(&args, "--top")
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(10);
        let per_board_limit = arg_value(&args, "--per-board-limit")
            .and_then(|raw| raw.parse::<u32>().ok())
            .unwrap_or(10_000);
        if coverage_dir.is_some() {
            let now =
                chrono::Utc::now().with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap());
            if top != 10
                || date
                    != stock_analysis::calendar::latest_completed_trading_day_at(now.naive_local())
                        .to_string()
            {
                return Err("补归档仅支持最近已收盘交易日，要求 --top 10".into());
            }
            let mut conn = db.get_conn()?;
            require_archive_ranks(&mut conn, &date)?;
        }
        println!("[板块成分] 榜单模式 date={date} top={top} limit={per_board_limit}");
        match board_member::build_from_ranking(db, &date, top, per_board_limit).await {
            Ok(report) => {
                report.log();
                println!(
                    "\n汇总: boards={} ok={} failed={} rows={}",
                    report.boards_total, report.boards_ok, report.boards_failed, report.rows
                );
                for (name, code, count) in &report.per_board {
                    println!("  {name} → {code} {count} 只");
                }
                for failure in &report.failures {
                    println!("  ! {failure}");
                }
                if !report.failures.is_empty() {
                    return Err(format!("榜单构建有 {} 项失败", report.failures.len()).into());
                }
                if let Some(dir) = coverage_dir {
                    let manifest = board_coverage::Coverage::from_report(&date, report);
                    manifest.require_ready(&date)?;
                    std::fs::create_dir_all(&dir)?;
                    let path = dir.join(format!("{date}.json"));
                    let tmp = dir.join(format!(".{date}.{}.tmp", std::process::id()));
                    let mut f = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&tmp)?;
                    serde_json::to_writer(&mut f, &manifest)?;
                    f.sync_all()?;
                    std::fs::rename(&tmp, &path)?;
                    println!(
                        "已补归档 {}，确认 {}/{}",
                        path.display(),
                        manifest.confirmed.len(),
                        manifest.total
                    );
                }
            }
            Err(error) => {
                eprintln!("[板块成分] 榜单模式失败: {error}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }

    let mut codes: Vec<String> = match arg_value(&args, "--codes") {
        Some(raw) => raw
            .split(',')
            .map(|item| item.trim().to_owned())
            .filter(|item| !item.is_empty())
            .collect(),
        None => {
            let mut conn = db.get_conn()?;
            #[derive(QueryableByName)]
            struct CodeRow {
                #[diesel(sql_type = Text)]
                code: String,
            }
            diesel::sql_query(
                "SELECT DISTINCT code FROM stock_concepts \
                  WHERE code GLOB '[0-9][0-9][0-9][0-9][0-9][0-9]' ORDER BY code",
            )
            .load::<CodeRow>(&mut conn)?
            .into_iter()
            .map(|row| row.code)
            .collect()
        }
    };

    if let Some(limit) = arg_value(&args, "--limit").and_then(|raw| raw.parse::<usize>().ok()) {
        codes.truncate(limit);
    }
    if let Some(offset) = arg_value(&args, "--offset").and_then(|raw| raw.parse::<usize>().ok()) {
        if offset >= codes.len() {
            println!(
                "[板块成分] offset={offset} 超出总数 {}，无事可做",
                codes.len()
            );
            return Ok(());
        }
        codes.drain(..offset);
    }

    let chunk = arg_value(&args, "--chunk")
        .and_then(|raw| raw.parse::<usize>().ok())
        .unwrap_or(50);

    println!("[板块成分] 目标 {} 只，每批 {chunk} 只", codes.len());

    match board_member::build(db, &codes, chunk).await {
        Ok(report) => {
            report.log();
            println!(
                "\n汇总: requested={} fetched={} empty={} failed={} rows={} boards={}",
                report.requested,
                report.fetched,
                report.empty,
                report.failed,
                report.rows,
                report.boards
            );
            if report.failed > 0 {
                return Err(format!("{} 只证券取数失败", report.failed).into());
            }
        }
        Err(error) => {
            eprintln!("[板块成分] 失败: {error}");
            std::process::exit(1);
        }
    }

    Ok(())
}
