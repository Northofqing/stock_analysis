//! 盘中观察池独立计时，避免被盘后分支或耗时的持仓扫描挡住。
use chrono::{Local, NaiveDate, NaiveDateTime};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;
use stock_analysis::calendar::{self, MarketSession};
use stock_analysis::database::DatabaseManager;
use stock_analysis::monitor::watch_pool_intraday;

fn in_window(now: NaiveDateTime) -> bool {
    watch_pool_intraday::selection_window(now.time())
        && calendar::session_at(now) == MarketSession::Afternoon
}

// 先占用当天的标记，再取数。失败或进程中断也算已尝试，重启不重复建票或推送。
fn claim(dir: &Path, day: NaiveDate) -> io::Result<Option<File>> {
    fs::create_dir_all(dir)?;
    match File::create_new(dir.join(day.to_string())) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) async fn scheduler() {
    let dir = Path::new("data/watch_pool_intraday");
    let mut ticks = tokio::time::interval(Duration::from_secs(30));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    log::info!("[盘中选票] 独立调度启动，交易日 14:50 至 15:00 前每日一次");
    loop {
        ticks.tick().await;
        let now = Local::now().naive_local();
        if !in_window(now) {
            continue;
        }
        let Some(db) = DatabaseManager::try_get() else {
            log::warn!("[盘中选票] 数据库不可用，本轮跳过");
            continue;
        };
        let date = now.date();
        let mut marker = match claim(dir, date) {
            Ok(Some(file)) => file,
            Ok(None) => continue,
            Err(error) => {
                log::warn!("[盘中选票] 无法登记当日任务，暂停执行 date={date}: {error}");
                continue;
            }
        };
        log::info!("[盘中选票] 开始采集 date={date}");
        let outcome = match watch_pool_intraday::run(db, &date.to_string()).await {
            Ok(report) => {
                log::info!("{}", report.summary_line());
                let text = watch_pool_intraday::render_push(db, &report);
                if !text.is_empty() {
                    if crate::notify::push_wechat(&text).await {
                        log::info!("[盘中选票] 已推送 {} 只", report.picks.len());
                    } else {
                        log::warn!("[盘中选票] 推送失败（票已入池）");
                    }
                }
                format!(
                    "boards={} members={} quoted={} candidates={} opened={}",
                    report.boards,
                    report.member_codes,
                    report.quoted,
                    report.candidates,
                    report.opened
                )
            }
            Err(error) => {
                log::warn!("[盘中选票] 失败, 今日不再重试 date={date}: {error}");
                "failed".to_owned()
            }
        };
        if let Err(error) = marker.write_all(outcome.as_bytes()) {
            log::warn!("[盘中选票] 当日结果写入失败 date={date}: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_ten_minutes_before_close_on_trading_days() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
        let weekend = NaiveDate::from_ymd_opt(2026, 12, 26).unwrap();
        for second in 0..86_400 {
            let time = chrono::NaiveTime::from_num_seconds_from_midnight_opt(second, 0).unwrap();
            let expected = (14 * 3600 + 50 * 60..15 * 3600).contains(&second);
            assert_eq!(in_window(day.and_time(time)), expected, "{time}");
            assert!(!in_window(weekend.and_time(time)), "{time}");
        }
    }

    #[test]
    fn restart_does_not_repeat_an_incomplete_or_finished_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
        let first = claim(dir.path(), day).unwrap().unwrap();
        assert!(claim(dir.path(), day).unwrap().is_none());
        drop(first);
        assert!(claim(dir.path(), day).unwrap().is_none());
        for result in [
            "failed",
            "boards=172 members=10 quoted=10 candidates=0 opened=0",
        ] {
            let path = dir.path().join(day.to_string());
            fs::write(&path, result).unwrap();
            assert!(claim(dir.path(), day).unwrap().is_none());
            assert_eq!(fs::read_to_string(path).unwrap(), result);
        }
        assert!(claim(dir.path(), day.succ_opt().unwrap())
            .unwrap()
            .is_some());
    }

    #[test]
    fn marker_io_failure_is_not_treated_as_a_claim() {
        let not_a_dir = tempfile::NamedTempFile::new().unwrap();
        assert!(claim(
            not_a_dir.path(),
            NaiveDate::from_ymd_opt(2026, 12, 23).unwrap()
        )
        .is_err());
    }
}
