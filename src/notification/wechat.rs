//! 企业微信渠道实现

use anyhow::{Context, Result};
use log::{error, info};
use serde_json::json;

use super::http_body_observation::{HttpBodyObservation, HttpBodySummary};
use super::service::NotificationService;

const BODY_SEQUENCE_DOMAIN: &[u8] = b"stock_analysis.wechat_http_entity_body_sequence.v1\0";

/// The exact JSON entity bodies taken from the Reqwest requests submitted by
/// one WeChat send. This does not observe HTTP headers, framing, TLS, or receipt.
pub struct WechatHttpBodyObservation {
    inner: HttpBodyObservation,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WechatHttpBodySummary {
    inner: HttpBodySummary,
}

impl WechatHttpBodySummary {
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

impl Default for WechatHttpBodyObservation {
    fn default() -> Self {
        Self {
            inner: HttpBodyObservation::new(BODY_SEQUENCE_DOMAIN),
        }
    }
}

impl WechatHttpBodyObservation {
    fn observe_request(&mut self, request: &reqwest::Request) {
        self.inner.observe_request(request);
    }

    /// None means no WeChat request was built or at least one body was opaque.
    pub fn finish(self) -> Option<WechatHttpBodySummary> {
        self.inner
            .finish()
            .map(|inner| WechatHttpBodySummary { inner })
    }
}

impl NotificationService {
    /// 发送到企业微信
    pub async fn send_to_wechat(&self, content: &str) -> Result<bool> {
        self.send_to_wechat_with_observation(content, None).await
    }

    pub(super) async fn send_to_wechat_with_observation(
        &self,
        content: &str,
        observation: Option<&mut WechatHttpBodyObservation>,
    ) -> Result<bool> {
        let url = self
            .config
            .wechat_webhook_url
            .as_ref()
            .context("企业微信 Webhook 未配置")?;

        let max_bytes = self.config.wechat_max_bytes;
        anyhow::ensure!(max_bytes > 0, "企业微信正文预算必须大于 0 字节");
        let content_bytes = content.len();

        if content_bytes > max_bytes {
            info!("消息内容超长({}字节)，将分批发送", content_bytes);
            return self
                .send_wechat_chunked(url, content, max_bytes, observation)
                .await;
        }

        self.send_wechat_message(url, content, observation).await
    }

    /// 发送单条企业微信消息
    pub(super) async fn send_wechat_message(
        &self,
        url: &str,
        content: &str,
        observation: Option<&mut WechatHttpBodyObservation>,
    ) -> Result<bool> {
        let payload = json!({
            "msgtype": "markdown",
            "markdown": {
                "content": content
            }
        });

        let request = self
            .client
            .post(url)
            .json(&payload)
            .build()
            .map_err(|_| anyhow::anyhow!("企业微信请求构建失败"))?;
        if let Some(observation) = observation {
            observation.observe_request(&request);
        }
        let response = self
            .client
            .execute(request)
            .await
            .map_err(|_| anyhow::anyhow!("企业微信 HTTP 请求失败"))?;

        let status = response.status();
        if status.is_success() {
            let result: serde_json::Value = response
                .json()
                .await
                .map_err(|_| anyhow::anyhow!("企业微信响应解析失败"))?;
            if result.get("errcode").and_then(|v| v.as_i64()) == Some(0) {
                info!("企业微信消息发送成功");
                Ok(true)
            } else {
                error!(
                    "企业微信返回错误: HTTP {} errcode={:?}",
                    status,
                    result.get("errcode").and_then(serde_json::Value::as_i64)
                );
                Ok(false)
            }
        } else {
            error!("企业微信请求失败: HTTP {}", status);
            Ok(false)
        }
    }

    /// 分批发送长消息到企业微信
    pub(super) async fn send_wechat_chunked(
        &self,
        url: &str,
        content: &str,
        max_bytes: usize,
        mut observation: Option<&mut WechatHttpBodyObservation>,
    ) -> Result<bool> {
        let chunks = self.plan_wechat_messages(content, max_bytes)?;
        let total_chunks = chunks.len();
        let mut success_count = 0;

        info!("企业微信分批发送：共 {} 批", total_chunks);

        for (i, chunk) in chunks.iter().enumerate() {
            if self
                .send_wechat_message(url, chunk, observation.as_deref_mut())
                .await?
            {
                success_count += 1;
                info!("企业微信第 {}/{} 批发送成功", i + 1, total_chunks);
            } else {
                error!("企业微信第 {}/{} 批发送失败", i + 1, total_chunks);
            }

            if i < total_chunks - 1 {
                tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
            }
        }

        Ok(success_count == total_chunks)
    }

    fn plan_wechat_messages(&self, content: &str, max_bytes: usize) -> Result<Vec<String>> {
        let sections = self.chunk_by_sections(content, max_bytes)?;
        anyhow::ensure!(!sections.is_empty(), "企业微信正文缺少可发送段落");
        if sections.len() == 1 {
            return Ok(sections);
        }
        super::paginated_messages(&sections, max_bytes, "企业微信", |page, total| {
            format!("\n\n📄 *({page}/{total})*")
        })
    }

    fn chunk_by_sections(&self, content: &str, max_bytes: usize) -> Result<Vec<String>> {
        if content.contains("\n---\n") {
            return self.chunk_sections(content.split("\n---\n"), "\n---\n", max_bytes);
        }
        // 保留标题和原有换行，避免将标题重新拼接成分隔线。
        let mut start = 0;
        let sections = content
            .match_indices("\n### ")
            .map(|(pos, _)| pos + 1)
            .chain(std::iter::once(content.len()))
            .map(|end| {
                let section = &content[start..end];
                start = end;
                section
            });
        self.chunk_sections(sections, "", max_bytes)
    }

    fn chunk_sections<'a>(
        &self,
        sections: impl IntoIterator<Item = &'a str>,
        joiner: &str,
        max_bytes: usize,
    ) -> Result<Vec<String>> {
        const NOTICE: &str = "\n\n...(本段内容过长已截断)";
        let mut chunks = Vec::new();
        let mut current = String::new();
        for section in sections {
            if section.is_empty() {
                continue;
            }
            if !current.is_empty() && current.len() + joiner.len() + section.len() > max_bytes {
                chunks.push(std::mem::take(&mut current));
            }
            if section.len() > max_bytes {
                let prefix =
                    self.truncate_to_bytes(section, max_bytes.saturating_sub(NOTICE.len()));
                anyhow::ensure!(
                    !prefix.is_empty(),
                    "企业微信正文预算不足以容纳字符和截断提示"
                );
                chunks.push(format!("{prefix}{NOTICE}"));
                continue;
            }
            if !current.is_empty() {
                current.push_str(joiner);
            }
            current.push_str(section);
        }
        if !current.is_empty() {
            chunks.push(current);
        }
        Ok(chunks)
    }

    fn truncate_to_bytes<'a>(&self, text: &'a str, max_bytes: usize) -> &'a str {
        &text[..text.floor_char_boundary(max_bytes)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notification::NotificationConfig;

    #[test]
    fn section_chunking_preserves_utf8_and_all_boundaries() {
        let service = NotificationService::new(NotificationConfig::default());
        assert_eq!(service.truncate_to_bytes("测试abc", 6), "测试");
        assert_eq!(service.truncate_to_bytes("short", 10), "short");

        let chunks = service
            .chunk_by_sections("第一段\n---\n第二段\n---\n第三段", 15)
            .unwrap();
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|chunk| !chunk.is_empty()));

        let heading_chunks = service
            .chunk_by_sections(
                "前言\n### TEST_CODE 一\n内容一\n### TEST_CODE 二\n内容二",
                40,
            )
            .unwrap();
        assert!(heading_chunks
            .iter()
            .any(|chunk| chunk.contains("### TEST_CODE")));

        let long_section = "测".repeat(100);
        let oversized = service
            .chunk_sections([long_section.as_str()], "", 210)
            .unwrap();
        assert_eq!(oversized.len(), 1);
        assert!(oversized[0].contains("本段内容过长已截断"));
    }

    #[test]
    fn wechat_page_budget_includes_separators_markers_and_truncation() {
        let service = NotificationService::new(NotificationConfig::default());
        let sections = service
            .chunk_by_sections("123456\n---\n789012", 12)
            .unwrap();
        assert_eq!(sections, ["123456", "789012"]);
        let body = vec!["测".repeat(15); 10].join("\n---\n");
        let pages = service.plan_wechat_messages(&body, 60).unwrap();
        assert_eq!(pages.len(), 20);
        assert!(pages.iter().all(|p| p.len() <= 60 && p.contains("测")));
        assert!(pages.last().unwrap().ends_with("*(20/20)*"));
        assert_eq!(
            pages.iter().map(|p| p.matches('测').count()).sum::<usize>(),
            150
        );
        let long = service.plan_wechat_messages(&"中".repeat(30), 60).unwrap();
        assert!(long[0].len() <= 60 && long[0].contains("已截断"));
        assert!(service.plan_wechat_messages(&"📊".repeat(30), 8).is_err());
    }

    #[tokio::test]
    async fn missing_wechat_configuration_is_an_explicit_error() {
        let service = NotificationService::new(NotificationConfig::default());
        let error = service.send_to_wechat("TEST_CODE local").await.unwrap_err();
        assert!(error.to_string().contains("Webhook 未配置"));
    }

    #[tokio::test]
    async fn malformed_webhook_url_is_not_returned_in_error() {
        let service = NotificationService::new(NotificationConfig::default());
        let error = service
            .send_wechat_message("http://[TEST_SECRET_TOKEN", "TEST_CODE local", None)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "企业微信请求构建失败");
    }
}
