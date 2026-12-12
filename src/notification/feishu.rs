//! 飞书渠道实现

use anyhow::{Context, Result};
use log::info;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::json;

use super::http_body_observation::{HttpBodyObservation, HttpBodySummary};
use super::service::NotificationService;

const BODY_SEQUENCE_DOMAIN: &[u8] = b"stock_analysis.feishu_http_entity_body_sequence.v1\0";

/// The built Feishu card and fallback text entity bodies from one send.
/// This does not observe HTTP headers, framing, TLS, or remote receipt.
pub struct FeishuHttpBodyObservation {
    inner: HttpBodyObservation,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FeishuHttpBodySummary {
    inner: HttpBodySummary,
}

impl FeishuHttpBodySummary {
    pub const fn request_count(&self) -> usize {
        self.inner.request_count()
    }

    pub const fn total_body_bytes(&self) -> usize {
        self.inner.total_body_bytes()
    }

    pub fn sequence_sha256(&self) -> &str {
        self.inner.sequence_sha256()
    }
}

impl Default for FeishuHttpBodyObservation {
    fn default() -> Self {
        Self {
            inner: HttpBodyObservation::new(BODY_SEQUENCE_DOMAIN),
        }
    }
}

impl FeishuHttpBodyObservation {
    fn observe_request(&mut self, request: &reqwest::Request) {
        self.inner.observe_request(request);
    }

    /// None means no Feishu request was built or at least one body was opaque.
    pub fn finish(self) -> Option<FeishuHttpBodySummary> {
        self.inner
            .finish()
            .map(|inner| FeishuHttpBodySummary { inner })
    }
}

static RE_HEADING: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?m)^#{1,6}\s+(.+)$").unwrap());

fn feishu_business_accepted(body: &serde_json::Value) -> Result<bool> {
    let field = if body.get("code").is_some() {
        "code"
    } else if body.get("StatusCode").is_some() {
        "StatusCode"
    } else {
        return Err(anyhow::anyhow!(
            "飞书响应缺少 code/StatusCode，不能确认投递成功"
        ));
    };
    body.get(field)
        .and_then(serde_json::Value::as_i64)
        .map(|code| code == 0)
        .ok_or_else(|| anyhow::anyhow!("飞书响应 {field} 不是整数"))
}

fn feishu_page_marker(page: usize, total: usize) -> String {
    format!("\n\n📄 ({page}/{total})")
}

fn split_feishu_content(
    content: &str,
    content_budget: usize,
    max_bytes: usize,
) -> Result<Vec<&str>> {
    let mut chunks = Vec::new();
    let mut remaining = content;

    while !remaining.is_empty() {
        let mut end = remaining.len().min(content_budget);
        while end > 0 && !remaining.is_char_boundary(end) {
            end -= 1;
        }
        if end == 0 {
            let scalar_bytes = remaining
                .chars()
                .next()
                .map_or(0, |scalar| scalar.len_utf8());
            return Err(anyhow::anyhow!(
                "飞书正文预算 {max_bytes} 字节扣除分页标记后仅剩 \
                 {content_budget} 字节，无法容纳 {scalar_bytes} 字节的 Unicode 字符"
            ));
        }

        let (chunk, rest) = remaining.split_at(end);
        chunks.push(chunk);
        remaining = rest;
    }

    Ok(chunks)
}

fn plan_feishu_messages(content: &str, max_bytes: usize) -> Result<Vec<String>> {
    if max_bytes == 0 {
        return Err(anyhow::anyhow!("飞书正文预算必须大于 0 字节"));
    }
    if content.len() <= max_bytes {
        return Ok(vec![content.to_owned()]);
    }

    let mut total_hint = 2;
    loop {
        let reserved_marker_bytes = feishu_page_marker(total_hint, total_hint).len();
        let content_budget = max_bytes
            .checked_sub(reserved_marker_bytes)
            .filter(|budget| *budget > 0)
            .ok_or_else(|| {
                anyhow::anyhow!("飞书正文预算 {max_bytes} 字节不足以容纳分页标记和消息内容")
            })?;
        let chunks = split_feishu_content(content, content_budget, max_bytes)?;
        let total = chunks.len();
        let required_marker_bytes = feishu_page_marker(total, total).len();

        if required_marker_bytes <= reserved_marker_bytes {
            return Ok(chunks
                .into_iter()
                .enumerate()
                .map(|(index, chunk)| {
                    let marker = feishu_page_marker(index + 1, total);
                    format!("{chunk}{marker}")
                })
                .collect());
        }

        total_hint = total;
    }
}

impl NotificationService {
    /// 发送到飞书
    pub async fn send_to_feishu(&self, content: &str) -> Result<bool> {
        self.send_to_feishu_with_observation(content, None).await
    }

    pub(super) async fn send_to_feishu_with_observation(
        &self,
        content: &str,
        observation: Option<&mut FeishuHttpBodyObservation>,
    ) -> Result<bool> {
        let url = self
            .config
            .feishu_webhook_url
            .as_ref()
            .context("飞书 Webhook 未配置")?;

        let formatted = self.format_feishu_markdown(content);
        let max_bytes = self.config.feishu_max_bytes;

        if max_bytes == 0 {
            return Err(anyhow::anyhow!("飞书正文预算必须大于 0 字节"));
        }

        if formatted.len() > max_bytes {
            info!("飞书消息内容超长，将分批发送");
            return self
                .send_feishu_chunked(url, &formatted, max_bytes, observation)
                .await;
        }

        self.send_feishu_message(url, &formatted, observation).await
    }

    pub(super) async fn send_feishu_message(
        &self,
        url: &str,
        content: &str,
        mut observation: Option<&mut FeishuHttpBodyObservation>,
    ) -> Result<bool> {
        // 优先使用交互卡片
        let card_payload = json!({
            "msg_type": "interactive",
            "card": {
                "config": {"wide_screen_mode": true},
                "header": {
                    "title": {
                        "tag": "plain_text",
                        "content": "A股智能分析报告"
                    }
                },
                "elements": [{
                    "tag": "div",
                    "text": {
                        "tag": "lark_md",
                        "content": content
                    }
                }]
            }
        });

        let request = self
            .client
            .post(url)
            .json(&card_payload)
            .build()
            .map_err(|_| anyhow::anyhow!("飞书卡片请求构建失败"))?;
        if let Some(observation) = observation.as_deref_mut() {
            observation.observe_request(&request);
        }
        let response = self
            .client
            .execute(request)
            .await
            .map_err(|_| anyhow::anyhow!("飞书卡片 HTTP 请求失败"))?;

        if response.status().is_success() {
            let result: serde_json::Value = response
                .json()
                .await
                .map_err(|_| anyhow::anyhow!("飞书卡片响应解析失败"))?;
            if feishu_business_accepted(&result)? {
                info!("飞书消息发送成功");
                return Ok(true);
            }
        }

        // 回退到普通文本
        let text_payload = json!({
            "msg_type": "text",
            "content": {
                "text": content
            }
        });

        let request = self
            .client
            .post(url)
            .json(&text_payload)
            .build()
            .map_err(|_| anyhow::anyhow!("飞书文本请求构建失败"))?;
        if let Some(observation) = observation {
            observation.observe_request(&request);
        }
        let response = self
            .client
            .execute(request)
            .await
            .map_err(|_| anyhow::anyhow!("飞书文本 HTTP 请求失败"))?;
        let status = response.status();
        let body: serde_json::Value = response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("飞书文本响应解析失败"))?;
        Ok(status.is_success() && feishu_business_accepted(&body)?)
    }

    pub(super) async fn send_feishu_chunked(
        &self,
        url: &str,
        content: &str,
        max_bytes: usize,
        mut observation: Option<&mut FeishuHttpBodyObservation>,
    ) -> Result<bool> {
        let messages = plan_feishu_messages(content, max_bytes)?;
        let total = messages.len();
        let mut success = 0;

        for (i, message) in messages.iter().enumerate() {
            if self
                .send_feishu_message(url, message, observation.as_deref_mut())
                .await?
            {
                success += 1;
            }

            if i < total - 1 {
                tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
            }
        }

        Ok(success == total)
    }

    pub(super) fn format_feishu_markdown(&self, content: &str) -> String {
        let mut result = content.to_string();

        // 标题转加粗
        let re_h = &RE_HEADING;
        result = re_h
            .replace_all(&result, |caps: &regex::Captures| {
                format!("**{}**", &caps[1])
            })
            .to_string();

        // 引用转前缀
        result = result.replace("> ", "💬 ");

        // 分隔线
        result = result.replace("---", "────────");

        // 列表
        result = result.replace("- ", "• ");

        result
    }
}

#[cfg(test)]
mod delivery_contract_tests {
    use super::*;
    use crate::notification::NotificationConfig;

    #[test]
    fn br111_feishu_requires_explicit_integer_success_code() {
        assert!(feishu_business_accepted(&json!({"code": 0})).unwrap());
        assert!(feishu_business_accepted(&json!({"StatusCode": 0})).unwrap());
        assert!(!feishu_business_accepted(&json!({"code": 19001})).unwrap());
        assert!(feishu_business_accepted(&json!({})).is_err());
        assert!(feishu_business_accepted(&json!({"code": "0"})).is_err());
        let error =
            feishu_business_accepted(&json!({"message": "TEST_SECRET_RESPONSE"})).unwrap_err();
        assert!(!error.to_string().contains("TEST_SECRET_RESPONSE"));
    }

    #[tokio::test]
    async fn malformed_webhook_url_is_not_returned_in_error() {
        let service = NotificationService::new(NotificationConfig::default());
        let error = service
            .send_feishu_message("http://[TEST_SECRET_TOKEN", "TEST_CODE local", None)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "飞书卡片请求构建失败");
    }

    #[tokio::test]
    async fn formatting_and_missing_configuration_are_fully_local() {
        let service = NotificationService::new(NotificationConfig::default());

        let feishu =
            service.format_feishu_markdown("# TEST_CODE 标题\n> 引用\n---\n- 第一项\n- 第二项");
        assert!(feishu.contains("**TEST_CODE 标题**"));
        assert!(feishu.contains("💬 引用"));
        assert!(feishu.contains("────────"));
        assert!(feishu.contains("• 第一项"));

        let err = service
            .send_to_feishu("TEST_CODE 本地配置边界")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Webhook 未配置"));
    }
}
