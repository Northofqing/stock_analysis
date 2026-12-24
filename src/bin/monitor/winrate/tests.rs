use super::*;
fn day(s: &str) -> NaiveDate {
    s.parse().unwrap()
}
#[test]
fn b_only_vetoes_two_strictly_weak_conditions() {
    assert_eq!(trend(9., Some(9.), Some(10.)), "weak");
    assert_eq!(trend(10., Some(9.), Some(10.)), "pass");
    assert_eq!(trend(9., Some(10.), Some(10.)), "pass");
    assert_eq!(trend(9., None, None), "history_missing");
}
#[test]
fn clock_exit_counts_trading_sessions_and_waits_until_1450() {
    let start = day("2026-12-11");
    assert!(!due(start, day("2026-12-17"), 900).unwrap());
    assert!(!due(start, day("2026-12-18"), 889).unwrap());
    assert!(due(start, day("2026-12-18"), 890).unwrap());
    assert!(due(start, day("2026-12-21"), 570).unwrap());
    assert!(!due(start, start, 890).unwrap());
}
#[test]
fn independent_accounts_net_fees_and_stress() {
    let mut s = Experiment::new(day("2026-12-11"));
    let book = &mut s.books[0];
    let at = "2026-12-11T01:31:00Z".parse().unwrap();
    book.buy("600519", "name", 100, 10., at);
    assert_eq!(book.cash, INITIAL - 1005.);
    assert_eq!(s.books[1].cash, INITIAL);
    let at = "2026-12-14T06:50:00Z".parse().unwrap();
    let book = &mut s.books[0];
    book.sell("600519", 11., at, "rule".into());
    assert!((book.cash - INITIAL - 88.9).abs() < 1e-6);
    assert!((book.closed[0].stress - 84.7).abs() < 1e-6);
    assert!(book.open.is_empty());
}

#[test]
fn fresh_quote_cannot_cross_the_open_lunch_or_use_future_prices() {
    let t: DateTime<Utc> = "2026-12-11T01:30:00Z".parse().unwrap();
    let ms = chrono::Duration::milliseconds;
    assert!(!fresh(t - ms(1), t));
    assert!(!fresh(t + ms(1), t));
    assert!(fresh(t, t + ms(5000)));
    assert!(!fresh(t, t + ms(5001)));
    assert!(!session(690));
    assert!(!session(897));
}
#[test]
fn limit_down_rejected_before_cash_or_sale() {
    let at = "2026-12-14T06:51:00Z".parse().unwrap();
    let q = ExecutionQuote {
        price: 9.,
        limit_down_price: 9.,
        limit_up_price: 11.,
        observed_at: at,
    };
    let risk = PaperRiskContext::new(
        stock_analysis::risk::action_gate::AccountMode::Normal,
        stock_analysis::monitor::data_mode::DataMode::Full,
    );
    let state = Experiment::new(day("2026-12-14"));
    assert!(check(
        &state.books[0],
        "600519",
        &q,
        100,
        Direction::Sell,
        &Ok(risk)
    )
    .unwrap_err()
    .contains("涨跌停"));
}
// integration
#[test]
fn missing_risk_never_fills_and_first_decision_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let d = day("2026-12-11");
    let mut s = Experiment::new(d);
    let at = "2026-12-11T01:31:00Z".parse().unwrap();
    let q = ExecutionQuote {
        price: 9.5,
        limit_down_price: 9.,
        limit_up_price: 11.,
        observed_at: at,
    };
    let r: inputs::Row = serde_json::from_value(json!({"code":"600519","name":"name","price":9.5,
        "gap_pct":1.,"ratio":6.,"rank":3,"batch_id":"x","reason":"qualified","ma20":9.,"ma60":10.}))
    .unwrap();
    let mut quality = inputs::Quality::default();
    quality.eligible = true;
    quality.suggested = 0.1;
    quality.cap = 0.095;
    enter(&mut s, &r, &q, quality, &Err("risk incomplete".into()), at);
    assert!(s.books.iter().all(|b| b.open.is_empty()));
    let path = dir.path().join("state.json");
    save(&path, &s).unwrap();
    let restored = Experiment::load(dir.path(), d).unwrap();
    let decision = &restored.decisions["600519"];
    assert_eq!(decision["arms"]["A"]["reason"], "risk incomplete");
    assert_eq!(decision["arms"]["B"]["reason"], "weak");
    assert_eq!(decision["arms"]["C+5"]["reason"], "weak");
    let next = Experiment::load(dir.path(), day("2026-12-14")).unwrap();
    assert!(next.decisions.is_empty());
    assert!(dir.path().join("2026-12-11-session.json").is_file());
    std::fs::write(path, "{}").unwrap();
    assert!(Experiment::load(dir.path(), d).is_err());
}
#[test]
fn c_requires_positive_flow_and_room_after_leader_and_market() {
    let mut quality = inputs::Quality::default();
    quality.evaluate(10., None);
    assert!(quality.filters.iter().any(|r| r == "board_missing"));
    assert!(quality
        .filters
        .iter()
        .any(|r| r == "flow_nonpositive_or_missing"));
    assert!(quality
        .filters
        .iter()
        .any(|r| r == "insufficient_exit_room"));
}
