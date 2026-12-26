//! 只补本轮确认的板块或已发送计划缺行，不覆盖停牌与既有数据。
use chrono::NaiveDate;
use diesel::prelude::*;
use diesel::sql_types::{Double, Nullable, Text};
use std::path::Path;
use stock_analysis::data_gateway::external_daily_bars::{
    fetch_file_day, fetch_file_outcome, ExternalDailyBar,
};
use stock_analysis::database::DatabaseManager;

use super::board_coverage::Coverage;

pub(super) fn board_gaps(
    c: &mut SqliteConnection,
    coverage: &Coverage,
) -> Result<Vec<(String, NaiveDate)>, String> {
    #[derive(QueryableByName)]
    struct Gap {
        #[diesel(sql_type=Text)]
        code: String,
    }
    let date = coverage
        .date
        .parse::<NaiveDate>()
        .map_err(|e| e.to_string())?;
    let codes: Vec<_> = coverage.confirmed.iter().map(|(_, id, _)| id).collect();
    let rows=diesel::sql_query("SELECT DISTINCT s.instrument_code AS code
        FROM board_member_snapshot s
        WHERE s.trade_date=?1 AND s.board_code IN (SELECT value FROM json_each(?2))
        AND NOT EXISTS(SELECT 1 FROM stock_daily d WHERE d.code=s.instrument_code AND d.date=s.trade_date)
        ORDER BY code")
        .bind::<Text,_>(&coverage.date).bind::<Text,_>(serde_json::to_string(&codes).map_err(|e|e.to_string())?)
        .load::<Gap>(c).map_err(|e|e.to_string())?;
    Ok(rows.into_iter().map(|r| (r.code, date)).collect())
}

fn insert_missing(c: &mut SqliteConnection, bar: &ExternalDailyBar) -> Result<usize, String> {
    diesel::sql_query(
        "INSERT INTO stock_daily (code,date,open,high,low,close,volume,amount,pct_chg,data_source)
        VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'tdx-day-file') ON CONFLICT(code,date) DO NOTHING",
    )
    .bind::<Text, _>(&bar.code)
    .bind::<Text, _>(&bar.date)
    .bind::<Double, _>(bar.open)
    .bind::<Double, _>(bar.high)
    .bind::<Double, _>(bar.low)
    .bind::<Double, _>(bar.close)
    .bind::<Double, _>(bar.volume)
    .bind::<Nullable<Double>, _>(bar.amount)
    .bind::<Nullable<Double>, _>(bar.pct_chg)
    .execute(c)
    .map_err(|e| e.to_string())
}

/// 与同步桥相同的 20 秒总时限。独立于选股门槛，失败时原样保留缺口。
pub(super) async fn fill(
    db: &DatabaseManager,
    root: &Path,
    day: NaiveDate,
    boards: Option<&Coverage>,
) -> Result<(), String> {
    let Some(bundle) = std::env::var_os("GRPC_MARKET_CLIENT_BUNDLE").filter(|b| !b.is_empty())
    else {
        return Ok(());
    };
    let gaps = {
        let mut c = db.get_conn().map_err(|e| e.to_string())?;
        match boards {
            Some(coverage) => board_gaps(&mut c, coverage)?,
            None => stock_analysis::monitor::plan_tracking::missing_review_days(&mut c, root, day)?,
        }
    };
    if gaps.is_empty() {
        return Ok(());
    }
    let kind = if boards.is_some() {
        "板块"
    } else {
        "计划复盘"
    };
    let mut inserted = 0;
    let mut failed = 0;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    for (code, date) in &gaps {
        let request = async {
            if boards.is_some() {
                fetch_file_day(Path::new(&bundle), code, *date).await
            } else {
                fetch_file_outcome(Path::new(&bundle), code, *date)
                    .await?
                    .pop()
                    .ok_or_else(|| "复盘窗口为空".into())
            }
        };
        match tokio::time::timeout_at(deadline, request).await {
            Ok(Ok(bar)) => {
                let mut c = db.get_conn().map_err(|e| e.to_string())?;
                inserted += insert_missing(&mut c, &bar)?;
            }
            Ok(Err(error)) => {
                failed += 1;
                log::warn!("[{kind}补缺] {date} {code} {error}");
            }
            Err(_) => {
                return Err(format!(
                    "{kind}补缺总时限已到，目标 {}，写入 {inserted}，失败 {failed}",
                    gaps.len()
                ))
            }
        }
    }
    log::info!(
        "[{kind}补缺] 目标 {}，写入 {inserted}，失败 {failed}",
        gaps.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use diesel::connection::SimpleConnection;

    #[test]
    fn fills_only_confirmed_day_and_preserves_existing_rows() {
        let mut c = SqliteConnection::establish(":memory:").unwrap();
        c.batch_execute("CREATE TABLE stock_daily(code TEXT,date TEXT,open REAL,high REAL,low REAL,close REAL,volume REAL,amount REAL,pct_chg REAL,data_source TEXT,PRIMARY KEY(code,date));
            CREATE TABLE board_member_snapshot(board_code TEXT,instrument_code TEXT,trade_date TEXT);
            INSERT INTO board_member_snapshot VALUES ('BK0001','920008','2026-12-25'),('BK0001','600519','2026-12-25'),
                ('BK0002','920008','2026-12-25'),('BK0003','920001','2026-12-25'),('BK0001','000001','2026-12-24');
            INSERT INTO stock_daily(code,date,volume) VALUES ('600519','2026-12-25',0);").unwrap();
        let day = "2026-12-25";
        let coverage = Coverage {
            date: day.into(),
            total: 2,
            failed: 0,
            snapshot_rows: 4,
            confirmed: vec![
                ("a".into(), "BK0001".into(), 2),
                ("b".into(), "BK0002".into(), 1),
            ],
        };
        assert_eq!(
            board_gaps(&mut c, &coverage).unwrap(),
            vec![("920008".into(), day.parse().unwrap())]
        );
        let mut bar = ExternalDailyBar {
            code: "920008".into(),
            date: day.into(),
            open: 14.6,
            high: 14.6,
            low: 13.57,
            close: 13.62,
            volume: 4689.77,
            amount: Some(6501530.5),
            pct_chg: None,
            provider: "Tdx".into(),
        };
        assert_eq!(insert_missing(&mut c, &bar).unwrap(), 1);
        bar.close = 14.;
        assert_eq!(insert_missing(&mut c, &bar).unwrap(), 0);
        assert!(board_gaps(&mut c, &coverage).unwrap().is_empty());
        #[derive(QueryableByName)]
        struct Count {
            #[diesel(sql_type=diesel::sql_types::BigInt)]
            n: i64,
        }
        assert_eq!(diesel::sql_query("SELECT COUNT(*) n FROM stock_daily WHERE code='920008' AND close=13.62 AND volume=4689.77 AND pct_chg IS NULL AND data_source='tdx-day-file'").get_result::<Count>(&mut c).unwrap().n,1);
    }
}
