//! 邮件渠道实现（纯文本 + 带图片）

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Local;
use lettre::message::{header, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Message, SmtpTransport, Transport};
use log::{info, warn};

use super::service::NotificationService;

/// 将本次邮件正文（Markdown + HTML）落盘到 `reports/email_archive/`。
///
/// 在 SMTP 发送之前调用，确保即使发送失败也能在本地查到内容。
/// 文件名带毫秒时间戳，避免同一秒内多封邮件互相覆盖。
/// 任意 I/O 错误只 `warn!`，不影响邮件主流程。
fn archive_email(subject: &str, markdown: &str, html: &str, image_path: Option<&Path>) {
    use std::fs;

    let dir = PathBuf::from("reports").join("email_archive");
    if fs::create_dir_all(&dir).is_err() {
        warn!("邮件归档目录创建失败（跳过归档）");
        return;
    }

    let stamp = Local::now().format("%Y%m%d_%H%M%S%3f").to_string();
    let md_path = dir.join(format!("email_{}.md", stamp));
    let html_path = dir.join(format!("email_{}.html", stamp));

    let mut header_lines = vec![
        format!("<!-- subject: {} -->", subject),
        format!(
            "<!-- sent_at: {} -->",
            Local::now().format("%Y-%m-%d %H:%M:%S")
        ),
    ];
    if let Some(p) = image_path {
        header_lines.push(format!("<!-- image: {} -->", p.display()));
    }
    let header_block = header_lines.join("\n");

    let md_body = format!("{}\n\n{}", header_block, markdown);
    let html_body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{}</title></head><body>\n{}\n{}\n</body></html>",
        html_escape(subject),
        header_block,
        html,
    );

    if fs::write(&md_path, md_body).is_err() {
        warn!("邮件原文（md）写入失败");
    } else {
        info!("📥 邮件原文（md）已归档");
    }
    if fs::write(&html_path, html_body).is_err() {
        warn!("邮件原文（html）写入失败");
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

impl NotificationService {
    pub fn send_to_email(&self, content: &str) -> Result<bool> {
        self.send_email(content, None)
    }

    pub(super) fn send_email_with_image(&self, content: &str, image_path: &Path) -> Result<bool> {
        self.send_email(content, Some(image_path))
    }

    fn send_email(&self, content: &str, image_path: Option<&Path>) -> Result<bool> {
        let sender = self
            .config
            .email_sender
            .as_ref()
            .context("邮件发送者未配置 (EMAIL_SENDER)")?;
        let password = self
            .config
            .email_password
            .as_ref()
            .context("邮件密码未配置 (EMAIL_PASSWORD)")?;
        let smtp_server = self
            .config
            .smtp_server
            .as_ref()
            .context("SMTP服务器未配置 (SMTP_SERVER)")?;
        let smtp_port = self
            .config
            .smtp_port
            .context("SMTP端口未配置 (SMTP_PORT)")?;

        let (primary, cc_list) = self
            .config
            .email_receivers
            .split_first()
            .context("邮件接收者列表为空 (EMAIL_RECEIVERS)")?;
        let image = image_path
            .map(std::fs::read)
            .transpose()
            .map_err(|_| anyhow::anyhow!("读取图片文件失败"))?;
        let suffix = if image.is_some() {
            "（含图表）"
        } else {
            ""
        };
        let subject = format!("A股分析日报{suffix} - {}", Local::now().format("%Y-%m-%d"));
        let html = self.markdown_to_html(content);
        archive_email(&subject, content, &html, image_path);
        let email = build_email(sender, primary, cc_list, &subject, content, html, image)?;

        info!(
            "准备发送邮件{suffix}：主收件人 1 位，抄送 {} 位",
            cc_list.len()
        );
        // 配置 SMTP
        let creds = Credentials::new(sender.to_string(), password.to_string());

        let mailer = if smtp_port == 465 {
            SmtpTransport::relay(smtp_server)
                .map_err(|_| anyhow::anyhow!("SMTP 中继配置无效"))?
                .credentials(creds)
                .timeout(Some(Duration::from_secs(120)))
                .build()
        } else {
            SmtpTransport::starttls_relay(smtp_server)
                .map_err(|_| anyhow::anyhow!("SMTP STARTTLS 配置无效"))?
                .port(smtp_port)
                .credentials(creds)
                .timeout(Some(Duration::from_secs(120)))
                .build()
        };

        // 发送（带重试）
        let max_retries = 3;
        for attempt in 1..=max_retries {
            match mailer.send(&email) {
                Ok(_) => {
                    info!(
                        "邮件{suffix}发送成功：主收件人 1 位，抄送 {} 位",
                        cc_list.len()
                    );
                    return Ok(true);
                }
                Err(_) => {
                    warn!("邮件发送第 {} 次尝试失败", attempt);
                    if attempt < max_retries {
                        std::thread::sleep(Duration::from_secs(attempt as u64 * 3));
                    }
                }
            }
        }

        Err(anyhow::anyhow!("SMTP 发送失败，重试已耗尽"))
    }
}

// 一封信只有一个内嵌图表，CID 在信内固定，不用文件路径构造 HTML 属性或邮件头。
fn build_email(
    from: &str,
    to: &str,
    cc_list: &[String],
    subject: &str,
    text: &str,
    mut html: String,
    image: Option<Vec<u8>>,
) -> Result<Message> {
    use lettre::message::Attachment;
    let mut builder = Message::builder()
        .from(
            from.parse()
                .map_err(|_| anyhow::anyhow!("邮件发送者地址无效"))?,
        )
        .to(to
            .parse()
            .map_err(|_| anyhow::anyhow!("邮件主收件人地址无效"))?);

    for cc in cc_list {
        builder = builder.cc(cc
            .parse()
            .map_err(|_| anyhow::anyhow!("邮件抄送地址无效"))?);
    }

    if image.is_some() {
        let end = html.rfind("</body>").unwrap_or(html.len());
        html.insert_str(
            end,
            r#"<img src="cid:chart.png" alt="分析图表" style="max-width:100%;height:auto">"#,
        );
    }
    let alternative = MultiPart::alternative()
        .singlepart(
            SinglePart::builder()
                .header(header::ContentType::TEXT_PLAIN)
                .body(text.to_owned()),
        )
        .singlepart(
            SinglePart::builder()
                .header(header::ContentType::TEXT_HTML)
                .body(html),
        );
    let body = match image {
        None => alternative,
        Some(bytes) => MultiPart::mixed().multipart(alternative).singlepart(
            Attachment::new_inline("chart.png".to_string()).body(
                bytes,
                "image/png"
                    .parse()
                    .map_err(|_| anyhow::anyhow!("邮件图片 MIME 类型无效"))?,
            ),
        ),
    };
    builder
        .subject(subject)
        .multipart(body)
        .map_err(|_| anyhow::anyhow!("邮件内容构建失败"))
}

#[cfg(test)]
mod gate_d_tests {
    use super::*;
    use crate::notification::NotificationConfig;

    #[test]
    fn escaping_and_missing_configuration_fail_before_smtp_or_filesystem_io() {
        assert_eq!(
            html_escape("TEST_CODE <账户&报告>"),
            "TEST_CODE &lt;账户&amp;报告&gt;"
        );

        let service = NotificationService::new(NotificationConfig::default());
        let plain_err = service.send_to_email("TEST_CODE 本地邮件边界").unwrap_err();
        assert!(plain_err.to_string().contains("EMAIL_SENDER"));

        let image_err = service
            .send_email_with_image(
                "TEST_CODE 本地图片邮件边界",
                Path::new("TEST_CODE_missing.png"),
            )
            .unwrap_err();
        assert!(image_err.to_string().contains("EMAIL_SENDER"));
    }

    #[test]
    fn invalid_recipient_address_does_not_escape_in_error() {
        let error = build_email(
            "sender@example.com",
            "TEST_SECRET@@example.com",
            &[],
            "TEST_CODE subject",
            "TEST_CODE body",
            "TEST_CODE html".to_owned(),
            None,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "邮件主收件人地址无效");
    }

    #[test]
    fn both_variants_keep_alternative_bodies_and_recipients() {
        for image in [None, Some(vec![0, 1, 2])] {
            let with_image = image.is_some();
            let message = build_email(
                "sender@example.com",
                "to@example.com",
                &["cc@example.com".into()],
                "TEST_CODE",
                "plain body",
                "<html><body>Hello</body></html>".into(),
                image,
            )
            .unwrap();
            assert_eq!(message.envelope().to().len(), 2);
            let wire = String::from_utf8(message.formatted()).unwrap();
            for expected in [
                "To: to@example.com",
                "Cc: cc@example.com",
                "multipart/alternative",
                "text/plain",
                "text/html",
                "plain body",
            ] {
                assert!(wire.contains(expected), "{expected}");
            }
            for marker in [
                "multipart/mixed",
                "image/png",
                "Content-ID: <chart.png>",
                "cid:chart.png",
            ] {
                assert_eq!(wire.contains(marker), with_image, "{marker}");
            }
        }
    }
}
