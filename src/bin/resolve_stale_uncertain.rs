//! 运维工具：裁定卡死的 `UncertainManualReview` 投递决策，释放冷却头。
//!
//! 背景：`cooldown_heads.state = 'Uncertain'` 会永久阻塞同一 kind/scope 的新决策
//! （只有 `Accepted` / `Released` 才允许准入；见 `coordinator.rs` 的 prepare 判定）。
//! 这类状态只能人工裁定。2026-09-21 首次出现于 HoldingPlan；2026-11-26 一次飞书
//! 投递返回 `feishu_message_result_unconfirmed`，把 `IntradayMarket` / `GLOBAL`
//! 冷却头卡死了 11 个交易日而没有任何告警——当时这个工具只查 HoldingPlan，
//! 跑起来只会打印 "no stale uncertain HoldingPlan decisions"。
//!
//! 用法（必须在运行根执行，库是相对路径 `data/durable_delivery.sqlite3`）：
//!   resolve_stale_uncertain                              # 只列出候选，不改状态
//!   resolve_stale_uncertain --apply                      # 裁定全部 kind
//!   resolve_stale_uncertain --apply --push-kind IntradayMarket
//!
//! 裁定 = `ManualDisposition::Rejected`：这条旧卡片已被新决策取代，durable 层
//! 随即释放冷却头，让今天的新决策可以准入。写不可变审计，无法回滚。

use sha2::{Digest, Sha256};
use stock_analysis::durable_delivery::{
    CoordinatorConfig, DurableDeliveryCoordinator, ManualDisposition, ManualResolutionCommand,
};
use stock_analysis::event::DurableDeliveryImmutableAppend;

const LEDGER_PATH: &str = "data/durable_delivery.sqlite3";

struct Args {
    apply: bool,
    push_kinds: Vec<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut apply = false;
    let mut push_kinds: Vec<String> = Vec::new();
    let mut argv = std::env::args().skip(1);
    while let Some(arg) = argv.next() {
        match arg.as_str() {
            "--apply" => apply = true,
            "--push-kind" => {
                let kind = argv
                    .next()
                    .ok_or_else(|| "--push-kind 需要一个值".to_owned())?;
                push_kinds.push(kind);
            }
            "-h" | "--help" => {
                println!("用法: resolve_stale_uncertain [--apply] [--push-kind KIND]...");
                println!("  不带 --apply 时只列出候选，不改任何状态。");
                std::process::exit(0);
            }
            other => return Err(format!("未知参数: {other}")),
        }
    }
    Ok(Args { apply, push_kinds })
}

/// 列出全部卡死决策。只读打开，不建写协调器。
fn list_stale(
    push_kinds: &[String],
) -> Result<Vec<(String, String, String)>, Box<dyn std::error::Error>> {
    let connection = rusqlite::Connection::open_with_flags(
        LEDGER_PATH,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut statement = connection.prepare(
        "SELECT decision_identity, push_kind, scope_key, business_date
         FROM delivery_decisions
         WHERE state='UncertainManualReview'
         ORDER BY business_date, push_kind, scope_key",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (decision_identity, push_kind, scope_key, business_date) = row?;
        if !push_kinds.is_empty() && !push_kinds.contains(&push_kind) {
            continue;
        }
        out.push((
            decision_identity,
            format!("{push_kind}/{scope_key}"),
            business_date,
        ));
    }
    Ok(out)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_args()?;
    let candidates = list_stale(&args.push_kinds)?;

    if candidates.is_empty() {
        println!("没有卡在 UncertainManualReview 的决策");
        return Ok(());
    }

    println!("候选 {} 条:", candidates.len());
    for (decision_identity, scope, business_date) in &candidates {
        println!(
            "  {business_date}  {scope:<40}  {}",
            &decision_identity[..16]
        );
    }

    if !args.apply {
        println!("只列出，未改动。加 --apply 执行裁定。");
        return Ok(());
    }

    let append = DurableDeliveryImmutableAppend::for_production()
        .map_err(|error| format!("immutable append production bind failed: {error}"))?;
    let owner = hex::encode(Sha256::digest(
        format!("resolve_stale_uncertain:{}", std::process::id()).as_bytes(),
    ));
    // 必须用 `open_existing_monitor_schema9`：`open()` 会执行 DDL 迁移，把生产
    // durable 库从 Schema9 升到 SCHEMA_VERSION(14)，随后 monitor 就再也打不开
    // （见 IMPOSSIBLE.md 2026-12-13）。这条路径不做迁移。
    let coordinator =
        DurableDeliveryCoordinator::open_existing_monitor_schema9(CoordinatorConfig::production(
            owner,
        ))
        .map_err(|error| format!("durable coordinator open failed: {error}"))?;

    let mut resolved = 0usize;
    let mut failed = 0usize;
    for (decision_identity, scope, business_date) in &candidates {
        let command = ManualResolutionCommand {
            decision_identity: decision_identity.clone(),
            disposition: ManualDisposition::Rejected,
            operator_identity: "resolve-stale-uncertain-cli".to_owned(),
            reason: "stale uncertain delivery superseded by new business day; \
                     release cooldown head for fresh admission"
                .to_owned(),
            external_evidence: b"stale-uncertain-resolution-v1".to_vec(),
            resolved_at: chrono::Utc::now(),
        };
        // 单条失败不能中断整批：一条旧卡片的 reservation 可能早已被后来的决策
        // 覆盖，释放会报 PolicyMismatch；其余卡死的推送线仍必须被解锁。
        match coordinator.resolve_uncertain(&command, &append) {
            Ok(state) => {
                resolved += 1;
                println!(
                    "resolved {} ({scope} {business_date}) -> {state:?}",
                    &decision_identity[..16]
                );
            }
            Err(error) => {
                failed += 1;
                println!(
                    "FAILED   {} ({scope} {business_date}): {error}",
                    &decision_identity[..16]
                );
            }
        }
    }
    println!("已裁定 {resolved} 条，失败 {failed} 条");
    if failed > 0 {
        std::process::exit(1);
    }
    Ok(())
}
