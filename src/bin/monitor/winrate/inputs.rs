//! 仅使用开盘前冻结的排名、上一交易日已落地数据和本次报价。
use super::*;
use crate::board_coverage::Coverage;
use diesel::{
    prelude::*,
    sql_types::{BigInt, Double, Text},
};
use stock_analysis::{
    data_provider::{AdjustType, KlineData},
    decision::intraday_monitor::ticket_owns_buy,
    monitor::{buy_zone, market_regime},
};
#[derive(Deserialize)]
pub(super) struct Snapshot {
    date: NaiveDate,
    version: u8,
    frozen_at: DateTime<Utc>,
    received_at: DateTime<Utc>,
    requested: Vec<String>,
    verified_empty: bool,
    pub round_id: String,
    pub rows: Vec<Row>,
    parts: Vec<Part>,
}
#[derive(Deserialize)]
struct Part {
    batch_id: String,
    requested: Vec<String>,
    verified_empty: bool,
    received_at: DateTime<Utc>,
}
#[derive(Deserialize)]
pub(super) struct Row {
    pub code: String,
    pub name: Option<String>,
    pub batch_id: String,
    pub price: Option<f64>,
    pub gap_pct: Option<f64>,
    pub ratio: Option<f64>,
    pub rank: Option<usize>,
    pub reason: String,
    pub ma20: Option<f64>,
    pub ma60: Option<f64>,
    #[serde(default)]
    history: Vec<(NaiveDate, f64, String)>,
}
impl Snapshot {
    pub fn read(path: &Path, day: NaiveDate, prev: NaiveDate) -> Result<Self> {
        let data = std::fs::read(path).map_err(|e| e.to_string())?;
        let s: Self = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
        let start = day.and_hms_opt(1, 25, 0).unwrap().and_utc();
        let codes: BTreeSet<_> = s.requested.iter().collect();
        let mut last = start;
        let mut by_code = BTreeMap::new();
        for p in &s.parts {
            if p.received_at < last
                || p.received_at > s.frozen_at
                || p.batch_id.is_empty()
                || !(1..=50).contains(&p.requested.len())
                || p.verified_empty != s.verified_empty
            {
                return Err("分片时刻、数量或状态不符".into());
            }
            last = p.received_at;
            for code in &p.requested {
                by_code.insert(code, &p.batch_id);
            }
        }
        if s.version != 2
            || s.date != day
            || s.round_id != format!("{day}-{}", last.timestamp_micros())
            || s.frozen_at >= start + chrono::Duration::minutes(5)
            || last != s.received_at
            || s.requested.is_empty()
            || s.requested.len() != codes.len()
            || !s.parts.iter().flat_map(|p| &p.requested).eq(&s.requested)
            || s.verified_empty != s.rows.is_empty()
            || (!s.verified_empty
                && (s.rows.len() != codes.len()
                    || s.rows.iter().map(|r| &r.code).collect::<BTreeSet<_>>() != codes))
        {
            return Err("竞价冻结日期、覆盖或批次异常".into());
        }
        let mut last_ratio = f64::INFINITY;
        for (i, r) in s.rows.iter().enumerate() {
            if by_code.get(&r.code) != Some(&&r.batch_id)
                || r.rank.is_some() != (r.reason == "qualified")
                || r.code.len() != 6
                || !r.code.bytes().all(|c| c.is_ascii_digit())
            {
                return Err("候选批次或证券不符".into());
            }
            if let Some(rank) = r.rank {
                let ratio = r.ratio.unwrap_or(0.);
                if rank != i + 1
                    || ratio < 5.
                    || ratio > last_ratio
                    || r.price.unwrap_or(0.) <= 0.
                    || r.gap_pct.is_none()
                {
                    return Err("冻结排名或量价不符".into());
                }
                last_ratio = ratio;
                if r.ma20.is_some() || r.ma60.is_some() {
                    let mean =
                        |n: usize| r.history.iter().take(n).map(|b| b.1).sum::<f64>() / n as f64;
                    if r.history.len() != 60
                        || r.history[0].0 != prev
                        || r.history.windows(2).any(|w| w[0].0 <= w[1].0)
                        || r.history.iter().any(|b| b.1 <= 0. || b.2.is_empty())
                        || [20, 60]
                            .into_iter()
                            .zip([r.ma20, r.ma60])
                            .any(|(n, ma)| !ma.is_some_and(|v| (mean(n) - v).abs() < 1e-7))
                    {
                        return Err("冻结均线与日线不符".into());
                    }
                }
            }
        }
        Ok(s)
    }
}

#[derive(QueryableByName, Serialize)]
pub(super) struct Board {
    #[diesel(sql_type=Text)]
    name: String,
    #[diesel(sql_type=Double)]
    strength: f64,
    #[diesel(sql_type=Double)]
    change_pct: f64,
    #[diesel(sql_type=BigInt)]
    position: i64,
    #[diesel(sql_type=BigInt)]
    total: i64,
}

fn boards(
    db: &mut SqliteConnection,
    prev: &str,
    codes: &[String],
    path: &Path,
) -> Result<HashMap<String, Board>> {
    #[derive(QueryableByName)]
    struct Ranked {
        #[diesel(sql_type = Text)]
        instrument_code: String,
        #[diesel(embed)]
        board: Board,
    }

    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let cov: Coverage = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
    cov.require_ready(prev)?;
    // 先按已确认的板块查全体同业。物化一次排名，再筛候选，避免对每个榜单行重算窗口。
    let rows: Vec<Ranked> = diesel::sql_query(
        "WITH confirmed AS (
            SELECT json_extract(value,'$[0]') name,json_extract(value,'$[1]') id,
                   json_extract(value,'$[2]') expected FROM json_each(?1)
         ), members AS MATERIALIZED (
            SELECT c.name,c.id,c.expected,m.instrument_code,
                   COUNT(*) OVER (PARTITION BY c.id) recorded
            FROM confirmed c CROSS JOIN board_member_snapshot m ON m.board_code=c.id
                AND m.board_name=c.name AND m.trade_date=?2
         ), peers AS MATERIALIZED (
            SELECT m.name,m.id,m.expected,m.instrument_code,d.pct_chg,
                COUNT(*) OVER (PARTITION BY m.id) total,
                RANK() OVER (PARTITION BY m.id ORDER BY d.pct_chg DESC) position
            FROM members m CROSS JOIN stock_daily d ON d.date=?2 AND d.code=m.instrument_code
            WHERE m.recorded=m.expected
              AND d.is_suspended=0 AND d.volume>0 AND d.pct_chg IS NOT NULL)
         SELECT p.instrument_code,p.name,r.change_pct strength,p.pct_chg change_pct,p.position,p.total
         FROM peers p JOIN board_ranking_daily r ON r.trade_date=?2 AND r.board_name=p.name
         WHERE p.instrument_code IN (SELECT value FROM json_each(?3))
           AND r.rank_fid='f3' AND r.rank_position<10
           AND r.change_pct IS NOT NULL AND p.total*100>=p.expected*85
         ORDER BY r.rank_position,p.name",
    )
    .bind::<Text, _>(serde_json::to_string(&cov.confirmed).map_err(|e| e.to_string())?)
    .bind::<Text, _>(prev)
    .bind::<Text, _>(serde_json::to_string(codes).map_err(|e| e.to_string())?)
    .load(db)
    .map_err(|e| e.to_string())?;
    let mut best = HashMap::new();
    for r in rows {
        // 与逐只 ORDER BY ... LIMIT 1 的优先级一致。
        best.entry(r.instrument_code).or_insert(r.board);
    }
    Ok(best)
}

#[derive(Serialize, Default)]
pub(super) struct Quality {
    pub eligible: bool,
    pub suggested: f64,
    pub cap: f64,
    pub ticket_owned: bool,
    pub filters: Vec<String>,
    phase: Option<String>,
    board: Option<Board>,
    board_error: Option<String>,
    flow: Option<(f64, DateTime<Utc>, String)>,
    entry: Option<(f64, f64)>,
    stop: Option<f64>,
    target: Option<f64>,
    basis: String,
}
impl Quality {
    pub(super) fn load_batch(
        db: &mut SqliteConnection,
        day: NaiveDate,
        prev: &str,
        codes: &[String],
    ) -> HashMap<String, Result<Self>> {
        let mut info = HashMap::with_capacity(codes.len());
        if codes.is_empty() {
            return info;
        }
        let path = Path::new("data/board_coverage").join(format!("{prev}.json"));
        let mut ranked = boards(db, prev, codes, &path);
        let phase = market_regime::phase_with_source_on(db, prev)
            .filter(|(_, date)| date == prev)
            .map(|(phase, _)| phase.code().to_string());
        for code in codes {
            let quality = Self::load(db, day, prev, code).map(|mut q| {
                q.phase = phase.clone();
                match &mut ranked {
                    Ok(by_code) => q.board = by_code.remove(code),
                    Err(error) => q.board_error = Some(error.clone()),
                }
                q
            });
            info.insert(code.clone(), quality);
        }
        info
    }

    fn load(db: &mut SqliteConnection, day: NaiveDate, prev: &str, code: &str) -> Result<Self> {
        let mut q = Self {
            ticket_owned: ticket_owns_buy(db, code, &day.to_string())?,
            ..Self::default()
        };
        if let Some(zone) = buy_zone::compute(db, code, prev)?.filter(|z| z.as_of == prev) {
            let advice = position_sizing::advise(code, &zone);
            q.entry = zone.entry_low.zip(zone.entry_high);
            q.stop = zone.abandon;
            q.target = zone.high_20d;
            q.suggested = advice.suggested_pct;
            q.cap = advice.max_pct.min(*risk_adapter::MAX_POSITION_PCT / 100.) * 0.95;
            q.eligible = q.suggested > 0. && !zone.adjustment_gap;
            q.basis = advice.basis;
        }
        Ok(q)
    }
    pub fn evaluate(&mut self, price: f64, flow: Option<(f64, DateTime<Utc>, String)>) {
        self.flow = flow;
        if !matches!(self.phase.as_deref(), Some("repair" | "ferment" | "climax")) {
            self.filters.push("market_weak_or_missing".into())
        }
        match &self.board {
            None => self.filters.push("board_missing".into()),
            Some(b) => {
                if b.strength <= 0. {
                    self.filters.push("board_weak".into())
                }
                if b.total < 5 || b.position * 5 > b.total || b.change_pct <= b.strength {
                    self.filters.push("not_leader".into())
                }
            }
        }
        if !self.flow.as_ref().is_some_and(|f| f.0 > 0.) {
            self.filters.push("flow_nonpositive_or_missing".into())
        }
        if !self
            .entry
            .is_some_and(|(lo, hi)| lo <= price && price <= hi)
        {
            self.filters.push("outside_entry_zone".into())
        }
        if !self.stop.zip(self.target).is_some_and(|(stop, high)| {
            stop > 0. && stop < price && high - price >= 2. * (price - stop)
        }) {
            self.filters.push("insufficient_exit_room".into())
        }
    }
}

pub(super) type History = HashMap<String, Vec<KlineData>>;
pub(super) fn previous_bars(
    db: &mut SqliteConnection,
    code: &str,
    prev: &str,
) -> Result<Vec<KlineData>> {
    #[derive(QueryableByName)]
    struct Bar {
        #[diesel(sql_type=Text)]
        date: String,
        #[diesel(sql_type=Double)]
        open: f64,
        #[diesel(sql_type=Double)]
        high: f64,
        #[diesel(sql_type=Double)]
        low: f64,
        #[diesel(sql_type=Double)]
        close: f64,
        #[diesel(sql_type=Double)]
        volume: f64,
        #[diesel(sql_type=Double)]
        amount: f64,
        #[diesel(sql_type=Double)]
        pct_chg: f64,
    }
    let rows = diesel::sql_query(
        "SELECT date,open,high,low,close,volume,amount,pct_chg FROM stock_daily
        WHERE code=? AND date<=? AND volume>0 AND is_suspended=0 ORDER BY date DESC LIMIT 90",
    )
    .bind::<Text, _>(code)
    .bind::<Text, _>(prev)
    .load::<Bar>(db)
    .map_err(|e| e.to_string())?;
    if rows.len() < 20
        || rows[0].date != prev
        || rows
            .iter()
            .any(|b| b.low <= 0. || b.high < b.low || b.close <= 0.)
    {
        return Err("卖出缺少完整前日行情".into());
    }
    rows.into_iter()
        .rev()
        .map(|b| {
            Ok(KlineData {
                date: b.date.parse().map_err(|_| "日线日期无效")?,
                open: b.open,
                high: b.high,
                low: b.low,
                close: b.close,
                volume: b.volume,
                amount: b.amount,
                pct_chg: b.pct_chg,
                settled: true,
                adjust: AdjustType::None,
                intraday_price: None,
                pe_ratio: None,
                pb_ratio: None,
                turnover_rate: None,
                market_cap: None,
                circulating_cap: None,
                eps: None,
                roe: None,
                revenue_yoy: None,
                net_profit_yoy: None,
                gross_margin: None,
                net_margin: None,
                sharpe_ratio: None,
                financials_history: None,
                valuation_history: None,
                consensus: None,
                industry: None,
                is_limit_up: false,
                is_limit_down: false,
                is_suspended: false,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rank_full_board_before_filtering_candidates_and_keep_best_board() {
        use diesel::connection::SimpleConnection;
        let mut db = SqliteConnection::establish(":memory:").unwrap();
        db.batch_execute(
            "CREATE TABLE board_member_snapshot(board_code,board_name,trade_date,instrument_code);
             CREATE TABLE stock_daily(date,code,pct_chg,volume,is_suspended);
             CREATE TABLE board_ranking_daily(trade_date,board_name,rank_fid,rank_position,change_pct);
             INSERT INTO stock_daily VALUES
                ('2026-12-25','A',3.,1,0),('2026-12-25','B',5.,1,0),
                ('2026-12-25','C',3.,1,0),('2026-12-25','D',7.,1,1),
                ('2026-12-26','A',8.,1,0);
             INSERT INTO board_member_snapshot VALUES
                ('BK1','一','2026-12-25','A'),('BK1','一','2026-12-25','B'),
                ('BK1','一','2026-12-25','C'),('BK2','二','2026-12-25','A'),
                ('BK3','三','2026-12-25','D');
             INSERT INTO board_ranking_daily VALUES
                ('2026-12-25','二','f3',1,9.),('2026-12-25','一','f3',0,2.);",
        )
        .unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut confirmed = vec![("一", "BK1", 3), ("二", "BK2", 1), ("三", "BK3", 1)];
        for (name, id) in [
            ("四", "BK4"),
            ("五", "BK5"),
            ("六", "BK6"),
            ("七", "BK7"),
            ("八", "BK8"),
            ("九", "BK9"),
        ] {
            confirmed.push((name, id, 1));
            diesel::sql_query("INSERT INTO board_member_snapshot VALUES(?1,?2,'2026-12-25','B')")
                .bind::<Text, _>(id)
                .bind::<Text, _>(name)
                .execute(&mut db)
                .unwrap();
        }
        let day = "2026-12-25";
        let manifest = json!({"date": day, "confirmed": confirmed, "total": 10,
                              "failed": 1, "snapshot_rows": 11});
        std::fs::write(file.path(), manifest.to_string()).unwrap();
        let codes = ["A", "C", "D", "missing"].map(str::to_owned);
        let found = boards(&mut db, day, &codes, file.path()).unwrap();
        assert_eq!(found.len(), 2);
        for code in ["A", "C"] {
            let row = &found[code];
            assert_eq!(row.name, "一");
            assert_eq!((row.position, row.total), (2, 3));
            assert_eq!((row.strength, row.change_pct), (2., 3.));
        }
        assert!(boards(&mut db, "2026-12-24", &codes, file.path()).is_err());

        // 多出的成分即使停牌也说明快照与本轮清单不一致，只排除该板块。
        db.batch_execute("INSERT INTO board_member_snapshot VALUES('BK1','一','2026-12-25','D')")
            .unwrap();
        let found = boards(&mut db, day, &codes, file.path()).unwrap();
        assert_eq!(found["A"].name, "二");
        assert!(!found.contains_key("C"));
    }

    #[test]
    fn six_independent_books_at_rank_three_and_no_rechasing() {
        use stock_analysis::{monitor::data_mode::DataMode, risk::action_gate::AccountMode};
        let risk = Ok(PaperRiskContext::new(AccountMode::Normal, DataMode::Full));
        let at: DateTime<Utc> = "2026-12-11T01:35:00Z".parse().unwrap();
        let q = ExecutionQuote {
            price: 10.,
            limit_down_price: 9.,
            limit_up_price: 11.,
            observed_at: at,
        };
        let mut row: Row =
            serde_json::from_value(json!({"code":"TEST_CODE_600001","name":"fixture",
            "rank":3,"reason":"qualified","batch_id":"native","price":10.,"ratio":6.,
            "gap_pct":1.,"ma20":9.8,"ma60":10.1}))
            .unwrap();
        let context = |inflow: f64| {
            let mut facts = Quality {
                eligible: true,
                suggested: 0.1,
                cap: 0.095,
                phase: Some("repair".into()),
                board: Some(Board {
                    name: "fixture".into(),
                    strength: 2.,
                    change_pct: 3.,
                    position: 2,
                    total: 10,
                }),
                entry: Some((9.8, 10.1)),
                stop: Some(9.),
                target: Some(12.),
                ..Quality::default()
            };
            facts.evaluate(q.price, Some((inflow, at, "flow".into())));
            facts
        };
        let mut s = Experiment::new(at.date_naive());
        enter(&mut s, &row, &q, context(1.), &risk, at);
        assert_eq!(
            s.books.iter().map(|b| b.open.len()).collect::<Vec<_>>(),
            [1, 0, 0, 1, 0, 0]
        );
        row.ma20 = Some(10.1);
        enter(&mut s, &row, &q, context(1.), &risk, at);
        assert!(s.books[1].open.is_empty());
        row.code = "TEST_CODE_600002".into();
        enter(&mut s, &row, &q, context(-1.), &risk, at);
        assert_eq!(
            s.books.iter().map(|b| b.open.len()).collect::<Vec<_>>(),
            [2, 1, 0, 2, 1, 0]
        );
        row.code = "TEST_CODE_600003".into();
        enter(&mut s, &row, &q, context(1.), &risk, at);
        assert_eq!(
            s.books.iter().map(|b| b.open.len()).collect::<Vec<_>>(),
            [3, 2, 1, 3, 2, 1]
        );
        assert!(s.books[0].cash < s.books[1].cash && s.books[1].cash < s.books[2].cash);
    }
}
