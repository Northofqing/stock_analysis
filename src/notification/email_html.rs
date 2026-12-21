//! 日报使用的 Markdown 子集。正文只写入文本节点，标签和样式由模板提供。
use std::fmt::Write;

pub(super) fn text(out: &mut String, value: &str) {
    let mut start = 0;
    for (i, byte) in value.bytes().enumerate() {
        let escaped = match byte {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            _ => continue,
        };
        out.push_str(&value[start..i]);
        out.push_str(escaped);
        start = i + 1;
    }
    out.push_str(&value[start..]);
}

fn inline(out: &mut String, mut value: &str) {
    while let Some((before, rest)) = value.split_once("**") {
        let Some((bold, after)) = rest.split_once("**") else {
            break;
        };
        text(out, before);
        out.push_str("<strong>");
        text(out, bold);
        out.push_str("</strong>");
        value = after;
    }
    text(out, value);
}

fn cells(line: &str) -> impl Iterator<Item = &str> {
    let line = line.strip_prefix('|').unwrap_or(line);
    line.strip_suffix('|')
        .unwrap_or(line)
        .split('|')
        .map(str::trim)
}

fn cell(out: &mut String, value: &str) {
    // 只给完整评估标签着色，防止“不合理”或混合描述被正向子串标绿。
    let label = value.trim_matches('*').trim();
    let color = match label {
        "合理" | "正常" | "低估" | "可能低估" | "波动正常" | "✅ 合理" | "✅ 可能低估" => {
            Some(("#12603b", "#27ae60"))
        }
        "适中" | "中性" | "风险适中" | "⚠️ 适中" => Some(("#814800", "#d68b20")),
        _ if label.split(['，', ',', '、', '；', '但']).any(|part| {
            matches!(
                part.trim(),
                "不合理" | "不正常" | "偏高" | "较高" | "亏损" | "🔴 亏损" | "🔴 偏高"
            )
        }) =>
        {
            Some(("#9f2920", "#e74c3c"))
        }
        _ => None,
    };
    if let Some((ink, accent)) = color {
        write!(
            out,
            "<td style='color:{ink};border-left:3px solid {accent}'>"
        )
        .unwrap();
    } else {
        out.push_str("<td>");
    }
    inline(out, value);
    out.push_str("</td>");
}

pub(super) fn markdown_to_html(markdown: &str, subject: &str) -> String {
    let mut out = String::with_capacity(markdown.len() * 2 + 1200);
    out.push_str(
        r#"<!DOCTYPE html>
<html lang="zh-CN"><head><meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>"#,
    );
    text(&mut out, subject);
    out.push_str(r#"</title>
<style>
h1,h2,h3,h4{line-height:1.4;color:#17324b;margin:1.3em 0 .55em}
h1{font-size:1.55em;border-bottom:2px solid #11746d;padding-bottom:.5em}
h2{font-size:1.25em}h3{font-size:1.12em}h4{font-size:1em}
hr{border:0;border-top:1px solid #dce5eb;margin:1.5em 0}
th,td{border-bottom:1px solid #dce5eb}
th{white-space:nowrap}
td{min-width:3em}
tr:nth-child(even){background:#f2f7fa}
@media(max-width:640px){
td{min-width:4.5em}
th:first-child,td:first-child{position:sticky;left:0;z-index:1;box-shadow:1px 0 #dce5eb;max-width:35vw;white-space:normal}
th:first-child{background:#185268}
td:first-child{background:#fff;font-weight:600}
tr:nth-child(even) td:first-child{background:#f2f7fa}
}
[role=region]:focus-visible{outline:2px solid #11746d;outline-offset:2px}
ul{padding-left:1.4em}
</style></head>
<body style="margin:0 auto;max-width:1100px;padding:0 16px 20px;font:16px/1.65 -apple-system,BlinkMacSystemFont,'Microsoft YaHei',sans-serif;color:#24384c;background:#fff;overflow-wrap:anywhere">
"#);
    let mut lines = markdown.lines().map(str::trim).peekable();
    let mut list = false;
    while let Some(line) = lines.next() {
        if let Some(item) = line.strip_prefix("- ") {
            if !list {
                out.push_str("<ul>");
                list = true;
            }
            out.push_str("<li>");
            inline(&mut out, item);
            out.push_str("</li>");
            continue;
        }
        if list {
            out.push_str("</ul>");
            list = false;
        }
        if line.is_empty() {
            continue;
        }
        if line == "---" {
            out.push_str("<hr>");
            continue;
        }
        if line.contains('|')
            && lines.peek().is_some_and(|next| {
                let columns = cells(line).count();
                columns >= 2
                    && cells(next).count() == columns
                    && cells(next).all(|v| {
                        let dashes = v.trim_matches(':');
                        !dashes.is_empty() && dashes.bytes().all(|b| b == b'-')
                    })
            })
        {
            let columns = cells(line).count();
            lines.next();
            out.push_str(r#"<div role="region" aria-label="数据表" tabindex="0" style="overflow-x:auto;margin:12px 0">
<table cellpadding="8" style="border-collapse:collapse;width:100%;font-size:15px;text-align:left;font-variant-numeric:tabular-nums"><thead style="background:#185268;color:#fff"><tr>"#);
            for head in cells(line) {
                out.push_str("<th scope='col'>");
                inline(&mut out, head);
                out.push_str("</th>");
            }
            out.push_str("</tr></thead><tbody>");
            while let Some(row) = lines.next_if(|r| r.contains('|') && cells(r).count() == columns)
            {
                out.push_str("<tr>");
                for value in cells(row) {
                    cell(&mut out, value);
                }
                out.push_str("</tr>");
            }
            out.push_str("</tbody></table></div>");
            continue;
        }
        if let Some(quote) = line.strip_prefix("> ") {
            out.push_str("<blockquote style='border-left:4px solid #11746d;background:#edf7f6;margin:12px 0;padding:10px 14px'>");
            inline(&mut out, quote);
            out.push_str("</blockquote>");
        } else if let Some((hashes, title)) = line
            .split_once(char::is_whitespace)
            .filter(|(prefix, _)| matches!(*prefix, "#" | "##" | "###" | "####"))
        {
            let level = hashes.len();
            write!(out, "<h{level}>").unwrap();
            inline(&mut out, title.trim_start());
            write!(out, "</h{level}>").unwrap();
        } else {
            out.push_str("<div>");
            inline(&mut out, line);
            out.push_str("</div>");
        }
    }
    if list {
        out.push_str("</ul>");
    }
    out.push_str("<footer style='margin-top:32px;border-top:1px solid #dce5eb;padding-top:14px;color:#526779;font-size:13px;text-align:center'>本邮件由A股分析系统自动生成</footer></body></html>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_and_mixed_assessments_cannot_inherit_a_positive_color() {
        for label in ["不合理", "不正常", "亏损，估值合理", "偏高但合理"] {
            let mut html = String::new();
            cell(&mut html, label);
            assert!(html.contains("#9f2920"), "{label}: {html}");
        }
        for label in ["未见亏损", "价格不低估", "非正常", "合理性待核查"] {
            let mut html = String::new();
            cell(&mut html, label);
            assert_eq!(html, format!("<td>{label}</td>"));
        }
        for label in ["✅ 合理", "✅ 可能低估", "波动正常"] {
            let mut html = String::new();
            cell(&mut html, label);
            assert!(html.contains("#12603b"), "{label}: {html}");
        }
        let mut bold = String::new();
        cell(&mut bold, "**正常**");
        assert!(bold.contains("#12603b") && bold.contains("<strong>正常</strong>"));
    }

    #[test]
    fn daily_markdown_keeps_headings_quotes_lists_and_colored_tables() {
        let html = markdown_to_html(
            "# TEST_CODE 标题\n\n> 引用\n\n**重点**\n\n- 第一项\n- 第二项\n\n| 状态 | 结论 |\n| --- | --- |\n| ✅ | 合理 |\n| ⚠️ | 偏高 |",
            "TEST_CODE",
        );
        assert!(html.contains("<!DOCTYPE html>"));
        assert!(html.contains("<h1"));
        assert!(html.contains("<ul"));
        assert!(html.contains("<table"));
        assert!(html.contains("#27ae60"));
        assert!(html.contains("#e74c3c"));

        assert!(html.contains("<blockquote"));
        assert!(html.contains("<strong>重点</strong>"));
    }

    #[test]
    fn empty_cells_do_not_shift_values_or_turn_following_prose_into_a_table() {
        let html = markdown_to_html(
            "| 项目 | 数值 | 评估 |\r\n|:---|---:|---|\r\n| 甲 || **暂无** |\r\n|| 0 ||\r\n A | B\n---\n- 结论", "TEST_CODE",
        );
        assert!(html.contains("<td>甲</td><td></td><td><strong>暂无</strong></td>"));
        assert!(html.contains("<td></td><td>0</td><td></td>"));
        assert_eq!(html.matches("<table ").count(), 1);
        assert!(html.contains("<div>A | B</div><hr><ul><li>结论</li></ul>"));
        assert!(html.contains("tabindex=\"0\""));
    }

    #[test]
    fn title_and_each_markdown_context_are_text() {
        let html = markdown_to_html(
            "# <em>\n> <em>\n- <em>\n\n<em>|B\n---|---\n**<em>**|1 & 2 < 3\n\n**未闭合",
            "<em>",
        );
        assert!(!html.contains("<em>"));
        assert_eq!(html.matches("&lt;em&gt;").count(), 6);
        assert!(html.contains("1 &amp; 2 &lt; 3"));
        assert!(html.contains("**未闭合"));
        assert_eq!(html.matches("<!DOCTYPE").count(), 1);
    }
}
