// -*- coding: utf-8 -*-
//! 通知层模块（原 `src/notification.rs` 1731 行，已拆分）
//!
//! 职责：
//! 1. 汇总分析结果生成日报
//! 2. 支持 Markdown 格式输出
//! 3. 多渠道推送（10 个, P0-0 扩展: DingTalk/Slack/Discord 海外 + Custom/ServerChan 自定义）:
//!    企业微信、飞书、Telegram、邮件、Pushover、Custom Webhook、Server酱、
//!    钉钉 (P0-0, 政企客户首选)、Slack (P0-0, 海外 dev)、Discord (P0-0, 海外 quant 社区)
//!    完整 enum 见 `src/notification/config.rs::NotificationChannel`
//!
//! 子模块：
//! - `config`  — 渠道枚举与 `NotificationConfig`
//! - `service` — `NotificationService` 主入口 + 统一 send + save_report_to_file
//! - `report`  — 日报 Markdown 生成
//! - `wechat`  — 企业微信 Webhook
//! - `feishu`  — 飞书 Webhook
//! - `email`   — SMTP 邮件（含嵌入图片）

pub mod config;
pub mod email;
mod email_html;
pub mod feishu;
pub mod feishu_cli;
mod http_body_observation;
pub mod report;
pub mod send_report;
pub mod service;
pub mod wechat;

#[cfg(test)]
pub(crate) mod send_report_tests;

pub use config::{NotificationChannel, NotificationConfig, SmtpConfig};
pub use feishu::{FeishuHttpBodyObservation, FeishuHttpBodySummary};
pub use send_report::{
    NotificationAttempt, NotificationCompletion, NotificationRequestEntity, NotificationSendReport,
};
pub use service::{send_daily_report, AnalysisResult, NotificationService};
pub use wechat::{WechatHttpBodyObservation, WechatHttpBodySummary};

// 分页必须在第一条发出之前完成。总页数进位时，给所有页重新预留标记空间。
fn paginated_messages(
    sections: &[impl AsRef<str>],
    max_bytes: usize,
    channel: &str,
    marker: fn(usize, usize) -> String,
) -> anyhow::Result<Vec<String>> {
    let mut total = sections.len().max(2);
    loop {
        let reserved = marker(total, total).len();
        let budget = max_bytes
            .checked_sub(reserved)
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                anyhow::anyhow!("{channel}正文预算 {max_bytes} 字节不足以容纳分页标记和消息内容")
            })?;
        let mut chunks = Vec::new();
        for section in sections {
            let mut rest = section.as_ref();
            while !rest.is_empty() {
                let end = rest.floor_char_boundary(budget);
                if end == 0 {
                    let size = rest.chars().next().unwrap().len_utf8();
                    anyhow::bail!("{channel}正文预算 {max_bytes} 字节扣除分页标记后仅剩 {budget} 字节，无法容纳 {size} 字节的 Unicode 字符");
                }
                chunks.push(&rest[..end]);
                rest = &rest[end..];
            }
        }
        total = chunks.len();
        if marker(total, total).len() <= reserved {
            return Ok(chunks
                .into_iter()
                .enumerate()
                .map(|(i, chunk)| format!("{chunk}{}", marker(i + 1, total)))
                .collect());
        }
    }
}
