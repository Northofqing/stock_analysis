//! 仅评估已发送计划里的候选。冻结依据，避免事后重选或把触发当成交。
use crate::calendar::{next_trading_day, prev_trading_day, recent_trading_days};
use chrono::NaiveDate;
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Double, Text};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Serialize, Deserialize)]
pub struct Pick {
    pub ticket_id: i64,
    pub code: String,
    pub close: f64,
    pub evidence: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PreparedPlan {
    pub as_of: String,
    pub execution_day: String,
    pub text: String,
    pub picks: Vec<Pick>,
}

/// 归档早于实际推送。盘中提醒和复盘都只认已发送且执行日匹配的计划。
pub(super) fn sent_plan(root: &Path, day: NaiveDate) -> Result<Option<PreparedPlan>, String> {
    let date = day.to_string();
    let path = root.join("buy_zone_archive").join(format!("{date}.json"));
    if !root.join("buy_zone_pushed").join(&date).is_file() || !path.is_file() {
        return Ok(None);
    }
    let plan: PreparedPlan =
        serde_json::from_slice(&std::fs::read(&path).map_err(|e| e.to_string())?)
            .map_err(|e| format!("{date} 计划归档无效: {e}"))?;
    let next = next_trading_day(day);
    if plan.as_of != date || plan.execution_day != next.to_string() {
        return Err(format!("{date} 计划日期不一致"));
    }
    Ok(Some(plan))
}

#[derive(QueryableByName)]
struct Count {
    #[diesel(sql_type=BigInt)]
    n: i64,
}

/// 仅记录同日同代码的外部成交证据，不推断下单动机或盈亏。
fn buying(
    c: &mut SqliteConnection,
    pick: &Pick,
    day: &str,
    has_receipts: bool,
) -> QueryResult<&'static str> {
    let filter = " FROM trades t WHERE t.code=?1 AND substr(t.traded_at,1,10)=?2
                  AND t.direction='buy' AND t.source='manual_broker' AND t.shares>0 AND t.amount>0";
    let total = diesel::sql_query(format!("SELECT COUNT(*) AS n{filter}"))
        .bind::<Text, _>(&pick.code)
        .bind::<Text, _>(day)
        .get_result::<Count>(c)?
        .n;
    if total == 0 {
        return Ok("无券商买入记录");
    }
    if has_receipts {
        #[derive(QueryableByName)]
        struct Fee {
            #[diesel(sql_type=Text)]
            fees: String,
        }
        let checked=diesel::sql_query(format!("SELECT s.fees AS fees FROM broker_fill_settlement s
            WHERE trim(s.receipt_id)<>'' AND EXISTS (SELECT 1{filter}
              AND t.id=s.trade_id AND t.code=s.code AND t.direction=s.direction AND t.traded_at=s.traded_at
              AND t.shares=s.shares AND printf('%.2f',t.amount)=s.amount)"))
            .bind::<Text,_>(&pick.code).bind::<Text,_>(day).load::<Fee>(c)?;
        if checked.len() == total as usize
            && checked.iter().all(|row| {
                row.fees
                    .parse::<f64>()
                    .is_ok_and(|v| v.is_finite() && v >= 0.)
            })
        {
            return Ok("同日买入已核对");
        }
    }
    Ok("待核交割单")
}

fn review_days(day: NaiveDate) -> [NaiveDate; 3] {
    let first = next_trading_day(day);
    let third = next_trading_day(next_trading_day(first));
    [first, third, next_trading_day(next_trading_day(third))]
}

/// 仅补已推送计划中已到期且完全缺行的交易日。停牌、零成交或已有异常行都不覆盖。
pub fn missing_review_days(
    c: &mut SqliteConnection,
    root: &Path,
    as_of: NaiveDate,
) -> Result<Vec<(String, NaiveDate)>, String> {
    let mut missing = std::collections::BTreeSet::new();
    for day in recent_trading_days(prev_trading_day(as_of), 20) {
        let Some(plan) = sent_plan(root, day)? else {
            continue;
        };
        for target in review_days(day).into_iter().filter(|d| *d <= as_of) {
            for pick in &plan.picks {
                let exists = diesel::sql_query(
                    "SELECT EXISTS(SELECT 1 FROM stock_daily WHERE code=?1 AND date=?2) AS n",
                )
                .bind::<Text, _>(&pick.code)
                .bind::<Text, _>(target.to_string())
                .get_result::<Count>(c)
                .map_err(|e| e.to_string())?
                .n;
                if exists == 0 {
                    missing.insert((pick.code.clone(), target));
                }
            }
        }
    }
    Ok(missing.into_iter().collect())
}

/// 回看前 20 个交易日。归档逐日留存，汇总滚动更新，缺失和未到期都不计入涨跌分母。
pub fn review(c: &mut SqliteConnection, root: &Path, as_of: NaiveDate) -> Result<String, String> {
    #[derive(QueryableByName)]
    struct Price {
        #[diesel(sql_type=Double)]
        close: f64,
    }
    let has_receipts=diesel::sql_query("SELECT COUNT(*) AS n FROM sqlite_master WHERE type='table' AND name='broker_fill_settlement'")
        .get_result::<Count>(c).map_err(|e|e.to_string())?.n>0;
    let mut stats = [(0, 0); 3];
    let mut rows = Vec::new();
    let mut triggers = 0;
    let horizons = [1, 3, 5];
    for day in recent_trading_days(prev_trading_day(as_of), 20) {
        let Some(plan) = sent_plan(root, day)? else {
            continue;
        };
        let date = day.to_string();
        let dates = review_days(day);
        for pick in &plan.picks {
            if !pick.close.is_finite() || pick.close <= 0. {
                return Err(format!("{date} {} 收盘价无效", pick.code));
            }
            let hit = diesel::sql_query(
                "SELECT COUNT(*) AS n FROM ticket_event WHERE ticket_id=?1
              AND event_kind='entry_triggered' AND substr(event_at,1,10)=?2",
            )
            .bind::<BigInt, _>(pick.ticket_id)
            .bind::<Text, _>(&plan.execution_day)
            .get_result::<Count>(c)
            .map_err(|e| e.to_string())?
            .n > 0;
            let event = if hit {
                triggers += 1;
                "已触发"
            } else {
                "无触发记录"
            };
            let receipt =
                buying(c, pick, &plan.execution_day, has_receipts).map_err(|e| e.to_string())?;
            let mut line = format!("{date} {} {event} · {receipt}", pick.code);
            for (i, target) in dates.into_iter().enumerate() {
                let value = if target > as_of {
                    "未到期".into()
                } else {
                    let bar = diesel::sql_query(
                        "SELECT close FROM stock_daily WHERE code=?1 AND date=?2
                        AND close>0 AND volume>0 AND COALESCE(is_suspended,0)=0",
                    )
                    .bind::<Text, _>(&pick.code)
                    .bind::<Text, _>(target.to_string())
                    .get_result::<Price>(c)
                    .optional()
                    .map_err(|e| e.to_string())?;
                    if let Some(bar) = bar {
                        stats[i].1 += 1;
                        if bar.close > pick.close {
                            stats[i].0 += 1;
                        }
                        format!("{:+.2}%", 100. * (bar.close / pick.close - 1.))
                    } else {
                        "缺数".into()
                    }
                };
                line.push_str(&format!(" · D+{} {value}", horizons[i]));
            }
            rows.push(line);
        }
    }
    let mut output = format!(
        "截至 {as_of} · 前 20 个交易日已推送候选 {} 条 · 执行日同票触发 {triggers} 条\n",
        rows.len()
    );
    for (h, (up, total)) in horizons.into_iter().zip(stats) {
        output.push_str(&format!("D+{h} 上涨 {up}/{total}  "));
    }
    output.push_str("\n按计划日收盘至指定交易日收盘计算，未复权，缺数和未到期不计入分母。触发与同日买入分列，不能据此认定成交归属或净收益。\n");
    output.push_str(&rows.join("\n"));
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use diesel::connection::SimpleConnection;

    #[test]
    fn review_uses_only_sent_picks_exact_ticket_and_exact_trading_dates() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut c = SqliteConnection::establish(":memory:").unwrap();
        c.batch_execute("CREATE TABLE stock_daily(code TEXT,date TEXT,close REAL,volume INTEGER,is_suspended INTEGER);
            CREATE TABLE ticket_event(ticket_id INTEGER,event_kind TEXT,event_at TEXT);
            CREATE TABLE trades(id INTEGER,source TEXT,code TEXT,traded_at TEXT,direction TEXT,amount REAL,shares INTEGER);
            INSERT INTO stock_daily VALUES ('A','2026-12-21',11,100,0),('A','2026-12-22',12,100,0),('A','2026-12-23',13,0,1),('A','2026-12-25',9,100,0);
            INSERT INTO ticket_event VALUES (99,'entry_triggered','2026-12-21'),(1,'entry_triggered','2026-12-22');
            INSERT INTO trades VALUES (1,'snapshot_inferred','A','2026-12-21','buy',1000,100);").unwrap();
        let plan = PreparedPlan {
            as_of: "2026-12-18".into(),
            execution_day: "2026-12-21".into(),
            text: "sample".into(),
            picks: vec![Pick {
                code: "A".into(),
                ticket_id: 1,
                close: 10.,
                evidence: serde_json::json!({}),
            }],
        };
        for dir in ["buy_zone_archive", "buy_zone_pushed"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("buy_zone_archive/2026-12-18.json"),
            serde_json::to_vec(&plan).unwrap(),
        )
        .unwrap();
        let day = "2026-12-25".parse().unwrap();
        assert!(!review(&mut c, root, day).unwrap().contains(" A "));
        assert!(missing_review_days(&mut c, root, day).unwrap().is_empty());
        std::fs::write(root.join("buy_zone_pushed/2026-12-18"), "6").unwrap();
        assert!(
            missing_review_days(&mut c, root, day).unwrap().is_empty(),
            "停牌日不能补"
        );
        c.batch_execute("DELETE FROM stock_daily WHERE date='2026-12-25'")
            .unwrap();
        assert!(
            missing_review_days(&mut c, root, "2026-12-24".parse().unwrap())
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            missing_review_days(&mut c, root, day).unwrap(),
            vec![("A".to_string(), day)]
        );
        c.batch_execute("INSERT INTO stock_daily VALUES ('A','2026-12-25',9,100,0)")
            .unwrap();
        let text = review(&mut c, root, day).unwrap();
        assert!(text.contains(" A 无触发记录 · 无券商买入记录"), "{text}");
        assert!(text.contains("D+1 +10.00% · D+3 缺数 · D+5 -10.00%"));
        c.batch_execute("INSERT INTO ticket_event VALUES (1,'entry_triggered','2026-12-21');
            INSERT INTO trades VALUES (2,'manual_broker','A','2026-12-21 10:01:02','buy',1000,100);").unwrap();
        let monday = review(&mut c, root, "2026-12-21".parse().unwrap()).unwrap();
        assert!(monday.contains(" A 已触发 · 待核交割单"), "{monday}");
        assert!(monday.contains("D+5 未到期"));
        c.batch_execute("CREATE TABLE broker_fill_settlement(trade_id INTEGER,code TEXT,traded_at TEXT,direction TEXT,amount TEXT,shares INTEGER,receipt_id TEXT,fees TEXT);
            INSERT INTO broker_fill_settlement VALUES(2,'A','2026-12-21 10:01:02','buy','1000.00',200,'id','1.50');").unwrap();
        assert!(review(&mut c, root, day).unwrap().contains("待核交割单"));
        c.batch_execute("UPDATE broker_fill_settlement SET shares=100")
            .unwrap();
        let checked = review(&mut c, root, day).unwrap();
        assert!(checked.contains("同日买入已核对"));
        assert!(checked.contains("D+3 上涨 0/0"));
        assert!(checked.contains("D+5 上涨 0/1"));
        assert!(!checked.contains("实盘胜率"));
    }
}
