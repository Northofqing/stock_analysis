//! 仅使用开盘前冻结的排名、上一交易日已落地数据和本次报价。
use super::*;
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

#[derive(Deserialize)]
struct Coverage {
    date: NaiveDate,
    total: usize,
    snapshot_rows: usize,
    confirmed: Vec<(String, String, usize)>,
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
fn board(db: &mut SqliteConnection, prev: &str, code: &str) -> Result<Option<Board>> {
    let path = format!("data/board_coverage/{prev}.json");
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let cov: Coverage = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
    if cov.date.to_string() != prev
        || cov.snapshot_rows == 0
        || cov.total < 10
        || cov.confirmed.len() * 100 < cov.total * 85
    {
        return Err("板块覆盖不足".into());
    }
    diesel::sql_query(
        "WITH confirmed AS (
            SELECT json_extract(value,'$[0]') name,json_extract(value,'$[1]') id,
                   json_extract(value,'$[2]') expected FROM json_each(?1)
         ), peers AS (
            SELECT c.name,c.id,c.expected,m.instrument_code,d.pct_chg,
                COUNT(*) OVER (PARTITION BY c.id) total,
                RANK() OVER (PARTITION BY c.id ORDER BY d.pct_chg DESC) position
            FROM confirmed c JOIN board_member_snapshot m ON m.board_code=c.id
                AND m.board_name=c.name AND m.trade_date=?2
            JOIN stock_daily d ON d.date=?2 AND d.code=m.instrument_code
            WHERE d.is_suspended=0 AND d.volume>0 AND d.pct_chg IS NOT NULL)
         SELECT p.name,r.change_pct strength,p.pct_chg change_pct,p.position,p.total
         FROM peers p JOIN board_ranking_daily r ON r.trade_date=?2 AND r.board_name=p.name
         WHERE p.instrument_code=?3 AND r.rank_fid='f3' AND r.rank_position<10
           AND r.change_pct IS NOT NULL AND p.total*100>=p.expected*85
         ORDER BY r.rank_position,p.name LIMIT 1",
    )
    .bind::<Text, _>(json!(cov.confirmed).to_string())
    .bind::<Text, _>(prev)
    .bind::<Text, _>(code)
    .get_result(db)
    .optional()
    .map_err(|e| e.to_string())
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
    pub fn load(db: &mut SqliteConnection, day: NaiveDate, prev: &str, code: &str) -> Result<Self> {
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
        q.phase = market_regime::phase_with_source_on(db, prev)
            .filter(|(_, date)| date == prev)
            .map(|(phase, _)| phase.code().to_string());
        match board(db, prev, code) {
            Ok(info) => q.board = info,
            Err(e) => q.board_error = Some(e),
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
