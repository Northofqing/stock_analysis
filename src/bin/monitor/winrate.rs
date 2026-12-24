//! P-02 前瞻对照。仅本地原子快照，无订单、推送或候选消费权限。
use chrono::{DateTime, Local, NaiveDate, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
    time::Duration,
};
use stock_analysis::{
    broker::{execution_quotes, ExecutionQuote},
    calendar,
    database::DatabaseManager,
    monitor::position_sizing,
    strategy::v16_4::{Strategy, StrategyInput, VolumeSurgeStrategy},
    trading::{
        paper_sell,
        paper_trade::{Direction, PaperRiskContext, PaperSignal},
        risk_adapter,
    },
};

mod inputs;
#[cfg(test)]
mod tests;

const INITIAL: f64 = 100_000.;
const VERSION: &str = "p02-forward-1";
const ARMS: [&str; 6] = ["A", "B", "C", "A+5", "B+5", "C+5"];
type Result<T> = std::result::Result<T, String>;

#[derive(Serialize, Deserialize)]
struct Lot {
    name: String,
    entry: DateTime<Utc>,
    price: f64,
    shares: u32,
    fee: f64,
}
#[derive(Serialize, Deserialize)]
struct Closed {
    code: String,
    lot: Lot,
    exit: DateTime<Utc>,
    price: f64,
    fee: f64,
    net: f64,
    stress: f64,
    reason: String,
}
#[derive(Serialize, Deserialize)]
struct Book {
    arm: String,
    cash: f64,
    open: BTreeMap<String, Lot>,
    closed: Vec<Closed>,
    peak: f64,
    max_drawdown_pct: f64,
    equity: Option<f64>,
}
fn commission(amount: f64) -> f64 {
    (amount * 0.0003).max(5.)
}
impl Book {
    fn buy(&mut self, code: &str, name: &str, shares: u32, price: f64, entry: DateTime<Utc>) {
        let cost = price * f64::from(shares);
        let fee = commission(cost);
        self.cash -= cost + fee;
        self.open.insert(
            code.into(),
            Lot {
                name: name.into(),
                entry,
                price,
                shares,
                fee,
            },
        );
    }
    fn sell(&mut self, code: &str, price: f64, exit: DateTime<Utc>, reason: String) {
        let lot = self.open.remove(code).expect("checked open lot");
        let paid = lot.price * f64::from(lot.shares);
        let sold = price * f64::from(lot.shares);
        let fee = commission(sold) + sold * 0.001;
        self.cash += sold - fee;
        let net = sold - paid - lot.fee - fee;
        self.closed.push(Closed {
            code: code.into(),
            lot,
            exit,
            price,
            fee,
            net,
            stress: net - (paid + sold) * 0.002,
            reason,
        });
    }
    fn mark(&mut self, quotes: &HashMap<String, ExecutionQuote>) {
        self.equity = self.open.iter().try_fold(self.cash, |sum, (code, lot)| {
            Some(sum + quotes.get(code)?.price * f64::from(lot.shares))
        });
        if let Some(nav) = self.equity {
            self.peak = self.peak.max(nav);
            self.max_drawdown_pct = self.max_drawdown_pct.max((1. - nav / self.peak) * 100.);
        }
    }
}
#[derive(Serialize, Deserialize)]
struct Experiment {
    version: String,
    day: NaiveDate,
    policy: [f64; 3],
    round_id: Option<String>,
    books: Vec<Book>,
    decisions: BTreeMap<String, Value>,
    attempts: Vec<Value>,
    last_tick: Option<DateTime<Utc>>,
    session_count: usize,
}
fn policy() -> [f64; 3] {
    [
        *risk_adapter::MAX_POSITION_PCT,
        *risk_adapter::MAX_SLIPPAGE_PCT,
        *risk_adapter::CASH_FLOOR_PCT,
    ]
}
impl Experiment {
    fn new(day: NaiveDate) -> Self {
        Self {
            version: VERSION.into(),
            day,
            policy: policy(),
            round_id: None,
            books: ARMS
                .iter()
                .map(|arm| Book {
                    arm: arm.to_string(),
                    cash: INITIAL,
                    open: BTreeMap::new(),
                    closed: vec![],
                    peak: INITIAL,
                    max_drawdown_pct: 0.,
                    equity: Some(INITIAL),
                })
                .collect(),
            decisions: BTreeMap::new(),
            attempts: vec![],
            last_tick: None,
            session_count: 1,
        }
    }
    fn load(root: &Path, day: NaiveDate) -> Result<Self> {
        let path = root.join("state.json");
        let mut s: Self = match std::fs::read(&path) {
            Ok(content) => serde_json::from_slice(&content).map_err(|e| e.to_string())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if root.exists()
                    && std::fs::read_dir(root)
                        .map_err(|e| e.to_string())?
                        .next()
                        .is_some()
                {
                    return Err("对照账户状态缺失，禁止重置资金".into());
                }
                return Ok(Self::new(day));
            }
            Err(e) => return Err(e.to_string()),
        };
        if s.version != VERSION
            || s.day > day
            || s.policy != policy()
            || !s.books.iter().map(|b| b.arm.as_str()).eq(ARMS)
        {
            return Err("对照版本、日期或风控参数不一致".into());
        }
        if s.day < day {
            let archive = root.join(format!("{}-session.json", s.day));
            save(&archive, &s)?;
            s.day = day;
            s.round_id = None;
            s.decisions.clear();
            s.attempts.clear();
            s.last_tick = None;
            s.session_count += 1;
            for book in &mut s.books {
                if !book.open.is_empty() {
                    book.equity = None;
                }
            }
        }
        Ok(s)
    }
}
fn save(path: &Path, object: &impl Serialize) -> Result<()> {
    crate::close_selection::save(
        path,
        &serde_json::to_vec(object).map_err(|e| e.to_string())?,
    )
}

fn trend(price: f64, ma20: Option<f64>, ma60: Option<f64>) -> &'static str {
    match (ma20, ma60) {
        (Some(a), Some(b)) if a > 0. && b > 0. => {
            if price < b && a < b {
                "weak"
            } else {
                "pass"
            }
        }
        _ => "history_missing",
    }
}
fn due(entry: NaiveDate, day: NaiveDate, minute: u32) -> Result<bool> {
    let mut d = entry;
    for _ in 0..5 {
        if d >= day {
            return Ok(false);
        }
        d = calendar::verified_next_a_share_trading_day(d)?;
    }
    Ok(d < day || (d == day && minute >= 890))
}

fn check(
    book: &Book,
    code: &str,
    quote: &ExecutionQuote,
    qty: u32,
    side: Direction,
    risk: &Result<PaperRiskContext>,
) -> Result<()> {
    let signal = PaperSignal {
        plan_id: format!("{VERSION}-{}-{code}", book.arm),
        code: code.into(),
        name: code.into(),
        direction: side,
        price: quote.price,
        quantity: qty,
        virtual_reason: VERSION.into(),
        is_limit_up: quote.price >= quote.limit_up_price,
        is_limit_down: quote.price <= quote.limit_down_price,
        is_suspended: false,
        limit_down_price: Some(quote.limit_down_price),
        limit_up_price: Some(quote.limit_up_price),
        secondary_confirmed: false,
        quote_observed_at: quote.observed_at,
        risk_context: risk.clone()?,
    };
    if (side == Direction::Buy && signal.is_limit_up)
        || (side == Direction::Sell && signal.is_limit_down)
    {
        return Err("涨跌停无可成交证据".into());
    }
    let equity = book.equity.ok_or("账户缺持仓报价")?;
    risk_adapter::pre_trade_check(&signal, quote.price, book.cash, equity, 0.)
}

fn enter(
    s: &mut Experiment,
    row: &inputs::Row,
    quote: &ExecutionQuote,
    context: inputs::Quality,
    risk: &Result<PaperRiskContext>,
    now: DateTime<Utc>,
) {
    if s.decisions.contains_key(&row.code) {
        return;
    }
    let price = quote.price;
    let score = VolumeSurgeStrategy
        .score(&StrategyInput {
            code: row.code.clone(),
            push_kind: "P-02".into(),
            push_price: row.price.unwrap_or_default(),
            metric_json: json!({"vol_ratio":row.ratio,
            "price_chg_pct":row.gap_pct,"push_subkind":"AuctionVolume"})
            .to_string(),
            now: now.with_timezone(&Local),
        })
        .map(|out| out.score);
    let trend = trend(price, row.ma20, row.ma60);
    let mut results = BTreeMap::new();
    for book in &mut s.books {
        let arm = book.arm.as_str();
        let reason = if !score.is_some_and(|v| v >= 6.) {
            "score"
        } else if arm.starts_with(['B', 'C']) && trend != "pass" {
            trend
        } else if arm.starts_with('C') && !context.filters.is_empty() {
            context.filters[0].as_str()
        } else if book.open.contains_key(&row.code) {
            "already_open"
        } else if context.ticket_owned {
            "ticket_owns_buy"
        } else if !context.eligible {
            "no_risk_budget"
        } else {
            ""
        };
        let quantity = position_sizing::plan_shares(
            book.equity.unwrap_or(0.),
            price,
            context.suggested,
            context.cap,
        )
        .shares;
        let decision = if !reason.is_empty() {
            Err(reason.to_string())
        } else if quantity == 0 {
            Err("不足一手".into())
        } else {
            check(book, &row.code, quote, quantity, Direction::Buy, risk)
        };
        let result = match decision {
            Ok(()) => {
                book.buy(
                    &row.code,
                    row.name.as_deref().unwrap_or(&row.code),
                    quantity,
                    price,
                    now,
                );
                book.equity = book
                    .equity
                    .map(|v| v - commission(price * f64::from(quantity)));
                json!({"status":"filled","shares":quantity,"fee":commission(price*f64::from(quantity))})
            }
            Err(why) => json!({"status":"rejected","reason":why,"planned_shares":quantity}),
        };
        results.insert(book.arm.clone(), result);
    }
    s.decisions.insert(row.code.clone(),json!({"price":price,"observed_at":quote.observed_at,"batch_id":row.batch_id,
        "decided_at":now,"rank":row.rank,"ratio":row.ratio,"score":score,"trend":trend,
        "ma20":row.ma20,"ma60":row.ma60,"quality":context,"risk":format!("{risk:?}"),"arms":results}));
}

fn exit(
    s: &mut Experiment,
    quotes: &HashMap<String, ExecutionQuote>,
    bars: &inputs::History,
    risk: &Result<PaperRiskContext>,
    now: DateTime<Utc>,
    minute: u32,
) -> Result<()> {
    for b in &mut s.books {
        b.mark(quotes);
        let codes: Vec<_> = b.open.keys().cloned().collect();
        for code in codes {
            let lot = &b.open[&code];
            let entry = lot.entry.with_timezone(&Local).date_naive();
            if entry >= s.day {
                continue;
            }
            let timed = b.arm.ends_with("+5") && due(entry, s.day, minute)?;
            let (Some(q), Some(daily)) = (quotes.get(&code), bars.get(&code)) else {
                s.attempts.push(json!({"at":now,"code":code,"arm":b.arm,"timed":timed,"reason":"缺当时报价或日线，继续持有"}));
                continue;
            };
            let quote_minute = q.observed_at.hour() * 60 + q.observed_at.minute() + 480;
            let paid = lot.price * f64::from(lot.shares) + lot.fee;
            let sold = q.price * f64::from(lot.shares);
            let pct = ((sold - commission(sold) - sold * 0.001) / paid - 1.) * 100.;
            let reason = paper_sell::shadow_exit_reason(
                &code,
                &lot.name,
                (entry, lot.price, lot.shares),
                (s.day, q.price),
                pct,
                daily,
            )
            .or_else(|| {
                (timed && (quote_minute >= 890 || minute != 890)).then(|| "T+5 14:50".to_owned())
            });
            if let Some(why) = reason {
                let decision = check(b, &code, q, lot.shares, Direction::Sell, risk);
                s.attempts.push(
                    json!({"at":now,"code":code,"arm":b.arm,"observed_at":q.observed_at,
                    "price":q.price,"reason":why,"error":decision.as_ref().err()}),
                );
                if decision.is_ok() {
                    b.sell(&code, q.price, now, why);
                    b.mark(quotes);
                }
            }
        }
    }
    Ok(())
}

pub(super) async fn scheduler() {
    loop {
        if stock_analysis::risk::env_guard::current_env()
            != stock_analysis::risk::env_guard::TradingEnv::Test
        {
            match tokio::task::spawn_blocking(tick).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => log::warn!("[胜率对照] {e}"),
                Err(e) => log::error!("[胜率对照] 任务失败 {e}"),
            }
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

fn session(minute: u32) -> bool {
    (570..690).contains(&minute) || (780..897).contains(&minute)
}
fn fresh(observed: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    let age = now - observed;
    age >= chrono::Duration::zero()
        && age <= chrono::Duration::seconds(5)
        && observed.date_naive() == now.date_naive()
        && session(observed.hour() * 60 + observed.minute() + 480)
}
fn report(root: &Path, db: &Path, state: &Experiment, minute: u32) -> Result<()> {
    let day = state.day;
    let close = root.join(format!("{day}-close.json"));
    if !close.exists() {
        save(&root.join("state.json"), state)?;
        save(&close, state)?;
    }
    let slot = if minute >= 1310 { "final" } else { "review" };
    let path = root.join(format!("{day}-{slot}.json"));
    if path.exists() {
        return Ok(());
    }
    let prev = calendar::verified_prev_a_share_trading_day(day)?;
    let mut fifth = prev;
    for _ in 1..5 {
        fifth = calendar::verified_prev_a_share_trading_day(fifth)?;
    }
    // 固定脚本随二进制构建。只读打开账户，子进程只能经 stdout 返回日报。
    let output = std::process::Command::new("python3")
        .args([
            "-I",
            "-B",
            "-c",
            include_str!("../../../scripts/winrate_live.py"),
            "--db",
        ])
        .arg(db)
        .arg("--daily")
        .arg(&close)
        .args(["--sessions", &prev.to_string(), &fifth.to_string()])
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "只读日报失败 {} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(300)
                .collect::<String>()
        ));
    }
    let result: Value = serde_json::from_slice(&output.stdout).map_err(|e| e.to_string())?;
    save(&path, &result)?;
    log::info!(
        "[胜率对照] 日报 {} status={} live={}",
        path.display(),
        result["status"],
        result["live"]["status"]
    );
    Ok(())
}

fn tick() -> Result<()> {
    let start = Local::now();
    let day = start.date_naive();
    let minute = start.hour() * 60 + start.minute();
    if !session(minute) && !(905..1380).contains(&minute) {
        return Ok(());
    }
    if !calendar::verified_a_share_trading_day(day)? {
        return Ok(());
    }
    let root = Path::new("data/winrate").join(VERSION);
    let mut state = Experiment::load(&root, day)?;
    if minute >= 905 {
        return report(&root, Path::new("data/stock_analysis.db"), &state, minute);
    }
    let previous_round = state.round_id.clone();
    if state
        .last_tick
        .is_some_and(|last| start.timestamp() / 60 <= last.timestamp() / 60)
    {
        return Ok(());
    }
    let prev = calendar::verified_prev_a_share_trading_day(day)?;
    let prev_date = prev.to_string();
    let mut rows = vec![];
    if minute < 690 {
        let source = crate::auction_selection::snapshot_path(day);
        if source.exists() {
            match inputs::Snapshot::read(&source, day, prev) {
                Ok(snap)
                    if state
                        .round_id
                        .as_ref()
                        .is_none_or(|id| *id == snap.round_id) =>
                {
                    state.round_id = Some(snap.round_id);
                    for r in snap.rows {
                        if state.decisions.contains_key(&r.code) {
                            continue;
                        }
                        if r.rank.is_none() {
                            state
                                .decisions
                                .insert(r.code, json!({"excluded":r.reason,"ratio":r.ratio}));
                        } else {
                            rows.push(r)
                        }
                    }
                }
                result => log::warn!("[胜率对照] 冻结不可用 {:?}", result.err()),
            }
        }
    }
    let held: BTreeSet<_> = state
        .books
        .iter()
        .flat_map(|b| b.open.keys().cloned())
        .collect();
    let mut codes = held.clone();
    codes.extend(rows.iter().map(|r| r.code.clone()));
    let prior = state.last_tick;
    state.last_tick = Some(start.with_timezone(&Utc));
    if codes.is_empty() {
        if prior.is_none() || previous_round != state.round_id {
            save(&root.join("state.json"), &state)?;
        }
        return Ok(());
    }
    let mut info = HashMap::new();
    let mut bars = HashMap::new();
    {
        let mut db = DatabaseManager::try_get()
            .ok_or("DB not initialized")?
            .get_conn()
            .map_err(|e| e.to_string())?;
        for code in &held {
            match inputs::previous_bars(&mut db, code, &prev_date) {
                Ok(daily) => {
                    bars.insert(code.clone(), daily);
                }
                Err(e) => log::warn!("[胜率对照] {code} {e}"),
            }
        }
        for r in &rows {
            info.insert(
                r.code.clone(),
                inputs::Quality::load(&mut db, day, &prev_date, &r.code),
            );
        }
    }
    let mut flows = HashMap::new();
    if !rows.is_empty() {
        let requested: Vec<_> = rows.iter().map(|r| r.code.clone()).collect();
        match stock_analysis::data_gateway::grpc_source::bridge_for("MoneyFlows")
            .and_then(|b| b.money_flows(&requested))
        {
            Ok(batch) => {
                for f in batch.records() {
                    flows.insert(
                        f.code.clone(),
                        (f.main_net, f.source_at, f.batch_id.clone()),
                    );
                }
            }
            Err(e) => log::warn!("[胜率对照] C 缺资金流 {e}"),
        }
    }
    let risk = crate::current_banner()
        .and_then(|b| crate::push_templates::paper_risk_context_from_banner(&b));
    let mut quotes = HashMap::new();
    // 已持仓和新股分开请求。新股缺数不能连带阻断退出。
    for requested in [
        codes.difference(&held).cloned().collect::<Vec<_>>(),
        held.into_iter().collect(),
    ] {
        for batch in requested.chunks(50) {
            match execution_quotes(batch) {
                Ok(values) => quotes.extend(values),
                Err(e) => state
                    .attempts
                    .push(json!({"at":start,"requested":batch,"error":e})),
            }
        }
    }
    let now = Utc::now();
    let local = now.with_timezone(&Local);
    if local.date_naive() != day || local.hour() * 60 + local.minute() != minute {
        state
            .attempts
            .push(json!({"at":start,"finished":now,"error":"crossed_minute"}));
        save(&root.join("state.json"), &state)?;
        return Err("取数跨分钟，丢弃过期决策".into());
    }
    quotes.retain(|_, q| fresh(q.observed_at, now));
    let missed: Vec<_> = codes
        .iter()
        .filter(|code| !quotes.contains_key(*code))
        .collect();
    if !missed.is_empty() {
        state
            .attempts
            .push(json!({"at":now,"missing_or_stale":missed}));
    }
    exit(&mut state, &quotes, &bars, &risk, now, minute)?;
    for row in rows {
        let Some(q) = quotes.get(&row.code) else {
            continue;
        };
        let mut quality = match info.remove(&row.code).unwrap() {
            Ok(v) => v,
            Err(e) => {
                state.decisions.insert(
                    row.code,
                    json!({"observed_at":q.observed_at,"price":q.price,"excluded":e}),
                );
                continue;
            }
        };
        let flow = flows.remove(&row.code).filter(|f| fresh(f.1, now));
        quality.evaluate(q.price, flow);
        enter(&mut state, &row, q, quality, &risk, now);
    }
    for book in &mut state.books {
        book.mark(&quotes);
    }
    save(&root.join("state.json"), &state)
}
