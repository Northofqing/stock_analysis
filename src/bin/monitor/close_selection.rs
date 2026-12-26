//! 收盘数据晚到时从未完成的阶段继续。推送成功标记仍由外层调度器维护。
use chrono::NaiveDate;
use std::path::Path;
use stock_analysis::database::DatabaseManager;
use stock_analysis::monitor::{
    board_member, buy_zone_dispatch, market_regime, ticket_entry_proposal, ticket_regime,
    ticket_risk_flag, ticket_stage_sync, ticket_watch_pool, watch_pool_intraday,
};

pub(super) fn save(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建 {} 失败: {e}", dir.display()))?;
    }
    super::atomic_write_virtual_snapshot(path, bytes)
}

fn pool_complete(path: &Path) -> bool {
    // 旧版 marker 即使在收盘行情未到时也会写，不能视作已完成。
    std::fs::read_to_string(path).is_ok_and(|line| line.starts_with("close-v2 "))
}

pub(super) fn ready_for_selection(db: &DatabaseManager, day: NaiveDate) -> Result<bool, String> {
    let mut conn = db.get_conn().map_err(|e| e.to_string())?;
    buy_zone_dispatch::daily_ready(&mut conn, day)
}

pub(super) async fn prepare(db: &DatabaseManager, day: NaiveDate) -> Result<(), String> {
    let date = day.to_string();
    let marker = Path::new("data/watch_pool").join(&date);
    if pool_complete(&marker) {
        return Ok(());
    }

    if !buy_zone_dispatch::has_close_ranking(db, &date)? {
        return Err("当日收盘涨幅榜未就绪".into());
    }
    let limits = market_regime::refresh_after_close(db, day)?.ok_or("缺少当日收盘涨停池")?;
    let members = board_member::build_from_ranking(db, &date, 10, 10_000).await?;
    members.log();
    let manifest = super::board_coverage::Coverage::from_report(&date, members);
    // 缺口也归档，供巡检解释本轮为什么没有建池。
    save(
        &Path::new("data/board_coverage").join(format!("{date}.json")),
        &serde_json::to_vec(&manifest).map_err(|e| e.to_string())?,
    )?;
    manifest.require_ready(&date)?;
    if let Err(error) = super::close_daily::fill(db, Path::new("data"), day, Some(&manifest)).await
    {
        log::warn!("[观察池] 板块日线补缺未完成，沿用现有有效行情: {error}");
    }
    super::refresh_attribution_benchmark_if_needed(&date);
    let leaders = watch_pool_intraday::collect_leader_codes().await;
    if chrono::Local::now().date_naive() != day {
        return Err("已跨日，停止建池".into());
    }
    let stages = ticket_stage_sync::sync_stages_from_positions(db, &date)?;
    stages.log();
    if !stages.errors.is_empty() {
        return Err(stages.errors.join("；"));
    }
    let pool = ticket_watch_pool::build_watch_pool(
        db,
        &date,
        None,
        false,
        &limits,
        &leaders,
        &Default::default(),
        None,
    )?;
    if !pool.errors.is_empty() {
        return Err(pool.errors.join("；"));
    }
    if pool.opened > 0 {
        if let Some(text) = ticket_watch_pool::render_selection_notice(db, &date)? {
            let archive = Path::new("data/watch_pool_selection").join(format!("{date}.txt"));
            save(&archive, text.as_bytes())?;
            if !crate::notify::push_wechat(&text).await {
                log::warn!("[观察池] 入选推送失败，已归档 date={date}");
            }
        }
    }
    let regimes = ticket_regime::recompute_active(db, &date)?;
    regimes.log();
    if !regimes.errors.is_empty() {
        return Err(regimes.errors.join("；"));
    }
    let proposals = ticket_entry_proposal::propose_for_observing(db, &date)?;
    log::info!("{}", proposals.summary_line());
    if !proposals.errors.is_empty() {
        return Err(proposals.errors.join("；"));
    }
    let text = format!(
        "close-v2 news_candidates={} board_candidates={} total={} opened={} appended={}",
        pool.news_candidates, pool.board_candidates, pool.candidates, pool.opened, pool.appended
    );
    save(&marker, text.as_bytes())
}

/// 原有 15:52 扫描覆盖已有持仓。建池晚到时在计划前再查一次，只对新增事件发提醒。
pub(super) async fn check_risk(db: &DatabaseManager, date: &str) -> Result<(), String> {
    let report = ticket_risk_flag::scan(db, date)?;
    report.log();
    if report.written > 0 {
        if let Some(text) = report.render(date) {
            if !crate::notify::push_wechat(&text).await {
                log::warn!("[排雷] 推送失败（事件已记账）");
            }
        }
    }
    if !report.errors.is_empty() {
        return Err(report.errors.join("；"));
    }
    Ok(())
}

pub(super) fn archive(
    root: &Path,
    plan: &stock_analysis::monitor::plan_tracking::PreparedPlan,
) -> Result<(), String> {
    let dir = root.join("buy_zone_archive");
    let bytes = serde_json::to_vec_pretty(plan).map_err(|e| e.to_string())?;
    save(&dir.join(format!("{}.json", plan.as_of)), &bytes)?;
    save(
        &dir.join(format!("{}.txt", plan.as_of)),
        plan.text.as_bytes(),
    )?;
    std::fs::create_dir_all(root.join("buy_zone_pushed")).map_err(|e| e.to_string())
}

pub(super) async fn review(db: &DatabaseManager, day: NaiveDate) -> Result<(), String> {
    let root = Path::new("data");
    if let Err(error) = super::close_daily::fill(db, root, day, None).await {
        log::warn!("[计划复盘] 结果日线补缺未完成，缺数不计入分母: {error}");
    }
    let mut conn = db.get_conn().map_err(|e| e.to_string())?;
    // 新库在首次导入成交前可能还没有 trades.source，复盘也需要区分成交来源。
    stock_analysis::monitor::trade_ledger::ensure_schema(&mut conn)?;
    let text = stock_analysis::monitor::plan_tracking::review(&mut conn, root, day)?;
    save(&root.join("buy_zone_archive/review.txt"), text.as_bytes())
}

/// 提前导入后仍允许市场阶段、板块、成分晚到。晚间全量完成后也给重启一次补跑机会。
pub(super) fn retry_pool(full: bool, retried_today: bool) -> bool {
    !full || !retried_today
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn late_inputs_do_not_consume_the_only_plan_push() {
        assert!(retry_pool(false, false));
        assert!(retry_pool(false, true));
        assert!(retry_pool(true, false));
        assert!(!retry_pool(true, true));
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let plan = stock_analysis::monitor::plan_tracking::PreparedPlan {
            as_of: "2026-12-21".into(),
            execution_day: "2026-12-22".into(),
            text: "持仓".into(),
            picks: vec![],
        };
        archive(root, &plan).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("buy_zone_archive/2026-12-21.txt")).unwrap(),
            "持仓"
        );
        assert!(root.join("buy_zone_archive/2026-12-21.json").is_file());
        assert!(!root.join("buy_zone_pushed/2026-12-21").exists());
    }

    #[test]
    fn restart_rejects_pre_close_pool_marker_and_accepts_completed_pool() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("watch_pool/2026-12-21");
        assert!(!pool_complete(&marker));
        save(&marker, b"news_candidates=1").unwrap();
        assert!(!pool_complete(&marker));
        save(&marker, b"close-v2 news_candidates=1").unwrap();
        assert!(pool_complete(&marker));
    }
}
