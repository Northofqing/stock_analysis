//! 排雷标注（批 2.7 / 拓 6，2026-10-23）。
//!
//! ## 定位
//!
//! 财报与公告在短线里**不进选票打分**（季度低频信息，打分只会系统性错过最强票），
//! 但 T+1 下买入当日不能纠错，暴雷是唯一不能自愈的风险 —— 所以只做**标注，不挡买入**。
//!
//! ## 做法
//!
//! 每日扫 `stock_f10_profile` 的四类原文，命中关键词就写
//! `ticket_event(kind='risk_flag', summary='风险提示：退市…；减持…')`，
//! 并抽命中处前后 40 字作为证据片段（`render_plan` 渲染「⚠ 有雷」时用）。
//!
//! 关键词：退市 / 立案 / 预亏 / 商誉减值 / 减持 / 解禁。
//!
//! ## 边界（必须写进汇报）
//!
//! - **关键词会误报**：F10 的「最新提示」是模板化风险提示，几乎每只票都有
//!   「本公司不存在退市风险」这类句子。所以这条只做「值得看一眼」的标注，
//!   不做买卖决定；上线后按方案用两周调词表。
//! - F10 是快照，不是公告流；真正的权威源是 ExternalV1 `Announcements`
//!   （Mac 侧尚未接线，见方案 2.7 补充）。
//! - 只扫活跃票（持仓 + ticket），不做全市场。

use diesel::prelude::*;
use diesel::sql_types::{BigInt, Text};

use crate::database::{ticket_lifecycle, DatabaseManager};

/// 风险关键词（顺序即渲染顺序：越靠前越严重）。
pub const RISK_KEYWORDS: &[&str] = &["退市", "立案", "预亏", "商誉减值", "减持", "解禁"];

/// 证据片段半径（字符数）。
const SNIPPET_RADIUS: usize = 20;

#[derive(Debug, Clone)]
pub struct RiskHit {
    pub ticket_id: i64,
    pub code: String,
    pub name: String,
    pub keyword: String,
    /// 命中处前后各 20 字，用于人工核对
    pub snippet: String,
}

impl RiskHit {
    pub fn render(&self) -> String {
        format!(
            "{} {}〔{}〕{}",
            self.code, self.name, self.keyword, self.snippet
        )
    }
}

#[derive(Debug, Default)]
pub struct RiskReport {
    pub scanned: usize,
    pub hits: Vec<RiskHit>,
    pub written: usize,
    pub errors: Vec<String>,
}

impl RiskReport {
    pub fn log(&self) {
        log::info!(
            "[排雷] scanned={} hits={} written={} errors={}",
            self.scanned,
            self.hits.len(),
            self.written,
            self.errors.len()
        );
        for error in &self.errors {
            log::warn!("[排雷] {error}");
        }
    }

    /// 推送正文：一条消息装所有票，按 code 分组。
    pub fn render(&self, as_of: &str) -> Option<String> {
        if self.hits.is_empty() {
            return None;
        }
        let mut out = format!("【{as_of} 排雷标注】\n");
        out.push_str("只标注、不挡买入；T+1 不能当日纠错，看到就多看一眼。\n");
        let mut last_code = String::new();
        for hit in &self.hits {
            if hit.code != last_code {
                out.push('\n');
                last_code = hit.code.clone();
            }
            out.push_str(&format!("{}\n", hit.render()));
        }
        Some(out)
    }
}

/// 从原文里抽命中处前后 `SNIPPET_RADIUS` 字（按字符，不按字节 —— 中文会被切碎）。
#[cfg(test)]
fn snippet_around(content: &str, needle: &str) -> Option<String> {
    let index = content.find(needle)?;
    Some(snippet_at(content, index, needle))
}

/// 在已知命中位置 `index` 抽前后片段（供逐 occurrence 迭代复用）。
fn snippet_at(content: &str, index: usize, needle: &str) -> String {
    let before: String = content[..index]
        .chars()
        .rev()
        .take(SNIPPET_RADIUS)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let after: String = content[index + needle.len()..]
        .chars()
        .take(SNIPPET_RADIUS)
        .collect();
    let mut text = format!("{before}{needle}{after}");
    text = text.replace(['\n', '\r', '\t'], " ");
    text.trim().to_string()
}

/// 否定语境识别：命中关键词但原文实为「撤销/不存在/不减持」等 → 不是真风险。
/// 按关键词定制（2026-12-08 审计：退市 54.8%、减持 45.3% 假阳性源于模板否定句）。
/// 只收明确否定词，避免误抑真风险；立案/解禁/商誉/预亏 审计假阳性≈0，不额外抑制。
fn is_negated(keyword: &str, snippet: &str) -> bool {
    let has_any = |pats: &[&str]| pats.iter().any(|p| snippet.contains(p));
    match keyword {
        "退市" => {
            // “撤销退市风险警示”只有在撤销已成功时才是否定；申请/拟撤销/未获批准/
            // 尚未撤销/不会撤销都仍处于风险状态，不能吞掉真风险。
            if snippet.contains("撤销") {
                let still_risky = has_any(&[
                    "申请", "拟", "尚未", "尚需", "待", "审核", "未被", "未撤销", "未获",
                    "未通过", "未成功", "未完成", "驳回", "不予", "否决", "失败", "终止",
                    "不会", "无法", "不能", "不确定", "存在不确定", "不存在",
                ]);
                return !still_risky;
            }
            has_any(&[
                "不存在",
                "不构成",
                "未被",
                "未触及",
                "不触及",
                "不会退市",
                "不会触及退市",
                "不会构成退市",
                "不会被实施退市",
            ])
        }
        "减持" => has_any(&[
            "不减持",
            "未减持",
            "无减持",
            "不存在减持",
            "未实施减持",
        ]),
        "立案" => has_any(&["不予立案", "未立案", "不存在立案"]),
        _ => false,
    }
}

/// 在多段原文里逐 occurrence 找第一个*非否定*的关键词命中片段。
/// 全为否定语境（如模板「不存在退市风险」）则返回 None → 该关键词不标雷。
fn find_genuine_snippet(contents: &[&str], keyword: &str) -> Option<String> {
    for content in contents {
        let mut from = 0;
        while let Some(rel) = content[from..].find(keyword) {
            let index = from + rel;
            from = index + keyword.len();
            // 否定判断用*同句*上下文，避免邻句否定词渗入 20 字窗口误抑真风险。
            if !is_negated(keyword, clause_around(content, index)) {
                return Some(snippet_at(content, index, keyword));
            }
        }
    }
    None
}

/// 取命中位置所在*句子*（按 。；！？\n 及逗号/顿号/转折词边界），供否定判断；
/// 不含跨句邻文。逗号边界很关键：同一句“不存在退市风险，但被实施……”不能把
/// 后面的真风险一起抑掉。
fn clause_around(content: &str, index: usize) -> &str {
    let bounds = [
        '。', '；', '！', '？', '\n', '，', ',', '、', '：', ':', '但', '却', '然',
    ];
    let start = content[..index]
        .char_indices()
        .rev()
        .find(|(_, c)| bounds.contains(c))
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let end = content[index..]
        .char_indices()
        .find(|(_, c)| bounds.contains(c))
        .map(|(i, _)| index + i)
        .unwrap_or(content.len());
    &content[start..end]
}

#[derive(QueryableByName)]
struct ProfileRow {
    #[diesel(sql_type = Text)]
    code: String,
    #[diesel(sql_type = Text)]
    content: String,
}

/// 扫一遍活跃票的 F10 原文，写 `risk_flag` 事件。
pub fn scan(db: &DatabaseManager, as_of: &str) -> Result<RiskReport, String> {
    #[derive(QueryableByName)]
    struct TicketRow {
        #[diesel(sql_type = BigInt)]
        id: i64,
        #[diesel(sql_type = Text)]
        code: String,
    }

    let mut conn = db.get_conn().map_err(|error| error.to_string())?;
    let tickets: Vec<TicketRow> = diesel::sql_query(
        "SELECT id, code FROM ticket_lifecycle WHERE close_date IS NULL ORDER BY code",
    )
    .load(&mut conn)
    .map_err(|error| format!("活跃票查询失败: {error}"))?;

    let mut report = RiskReport {
        scanned: tickets.len(),
        ..Default::default()
    };
    if tickets.is_empty() {
        return Ok(report);
    }

    // F10 只有千级行，全量取回在 Rust 侧按 code 过滤，避免动态 IN 绑定。
    let profiles: Vec<ProfileRow> =
        diesel::sql_query("SELECT code, content FROM stock_f10_profile")
            .load(&mut conn)
            .map_err(|error| format!("F10 原文查询失败: {error}"))?;
    let by_code: std::collections::HashMap<&str, Vec<&str>> = {
        let mut map: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
        for row in &profiles {
            map.entry(row.code.as_str())
                .or_default()
                .push(row.content.as_str());
        }
        map
    };

    let event_at = chrono::Local::now().to_rfc3339();
    for ticket in tickets {
        let Some(contents) = by_code.get(ticket.code.as_str()) else {
            continue;
        };
        let mut hits: Vec<RiskHit> = Vec::new();
        for keyword in RISK_KEYWORDS {
            // 逐 occurrence 跳过否定语境（模板「不存在退市风险」），取第一个真风险命中。
            let found = find_genuine_snippet(contents, keyword);
            if let Some(snippet) = found {
                hits.push(RiskHit {
                    ticket_id: ticket.id,
                    code: ticket.code.clone(),
                    // 2026-10-26：原来直接写 code，推送里就只剩数字。
                    name: crate::monitor::buy_zone::resolve_name(&mut conn, &ticket.code)
                        .unwrap_or_else(|| ticket.code.clone()),
                    keyword: (*keyword).to_string(),
                    snippet,
                });
            }
        }
        if hits.is_empty() {
            continue;
        }
        // 摘要只带关键词（片段太长会撑爆事件表），片段留给推送正文。
        let summary = format!(
            "风险提示：{}",
            hits.iter()
                .map(|hit| hit.keyword.clone())
                .collect::<Vec<_>>()
                .join("、")
        );
        let already = ticket_lifecycle::event_exists_same_day(
            &mut conn,
            ticket.id,
            "risk_flag",
            as_of,
            &summary,
        )
        .unwrap_or(false);
        if !already {
            match ticket_lifecycle::append_event(
                &mut conn,
                ticket.id,
                &event_at,
                "risk_flag",
                None,
                None,
                Some(&summary),
            ) {
                Ok(()) => report.written += 1,
                Err(error) => {
                    report
                        .errors
                        .push(format!("{} 记事件失败: {error}", ticket.code));
                    continue;
                }
            }
        }
        report.hits.extend(hits);
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippet_keeps_context_and_squashes_newlines() {
        let content = "公司公告：\n本公司不存在退市风险，经营正常。";
        let snippet = snippet_around(content, "退市").expect("hit");
        assert!(snippet.contains("退市"));
        assert!(snippet.contains("不存在"));
        assert!(!snippet.contains('\n'));
    }

    #[test]
    fn snippet_missing_keyword_is_none() {
        assert!(snippet_around("经营正常", "立案").is_none());
    }

    #[test]
    fn keywords_cover_documented_set() {
        for keyword in ["退市", "立案", "预亏", "商誉减值", "减持", "解禁"] {
            assert!(RISK_KEYWORDS.contains(&keyword), "缺关键词 {keyword}");
        }
    }

    // 2026-12-08 审计回归：退市 54.8% / 减持 45.3% 假阳性源于模板否定句。
    #[test]
    fn delist_negation_template_suppressed() {
        let c = "本公司不存在退市风险，经营正常。";
        assert!(find_genuine_snippet(&[c], "退市").is_none());
        let c2 = "关于撤销退市风险警示的公告";
        assert!(find_genuine_snippet(&[c2], "退市").is_none());
    }

    #[test]
    fn delist_genuine_risk_kept() {
        let c = "公司股票被实施退市风险警示。";
        let s = find_genuine_snippet(&[c], "退市").expect("真退市风险应保留");
        assert!(s.contains("退市"));
    }

    #[test]
    fn skips_negation_then_finds_genuine_in_same_content() {
        let c = "本公司不存在退市风险。另，公司股票被实施退市风险警示。";
        let s = find_genuine_snippet(&[c], "退市").expect("应跳过否定取真命中");
        assert!(s.contains("实施"), "应取真风险片段: {s}");
    }

    #[test]
    fn reduction_negation_suppressed_genuine_kept() {
        assert!(find_genuine_snippet(&["股东承诺不减持公司股份"], "减持").is_none());
        assert!(find_genuine_snippet(&["减持计划时间届满未减持"], "减持").is_none());
        let s = find_genuine_snippet(&["股东拟减持不超过2%股份"], "减持").expect("真减持应保留");
        assert!(s.contains("减持"));
    }

    #[test]
    fn is_negated_per_keyword() {
        assert!(is_negated("退市", "撤销退市风险警示"));
        assert!(is_negated("减持", "承诺不减持"));
        assert!(!is_negated("退市", "被实施退市风险警示"));
        assert!(!is_negated("解禁", "限售股解禁上市")); // 解禁审计假阳性≈0，不抑制
    }

    #[test]
    fn genuine_after_negation_in_same_sentence_is_kept() {
        let comma = "公司不存在退市风险，但公司股票被实施退市风险警示。";
        let s = find_genuine_snippet(&[comma], "退市").expect("逗号后的真风险必须保留");
        assert!(s.contains("实施"), "{s}");

        let no_comma = "公司不存在退市风险但公司股票被实施退市风险警示。";
        assert!(
            find_genuine_snippet(&[no_comma], "退市").is_some(),
            "转折词后的真风险必须保留"
        );
    }

    #[test]
    fn pending_or_rejected_withdrawal_is_not_negation() {
        for text in [
            "公司股票尚未撤销退市风险警示。",
            "公司股票未被撤销退市风险警示。",
            "公司股票未撤销退市风险警示。",
            "公司股票不会撤销退市风险警示。",
            "公司股票被实施退市风险警示，撤销申请已被驳回。",
            "关于撤销退市风险警示尚需交易所审核的公告。",
            "本次撤销退市风险警示存在不确定性。",
            "公司股票被实施退市风险警示，撤销申请未成功。",
            "退市风险不会消除。",
        ] {
            assert!(
                find_genuine_snippet(&[text], "退市").is_some(),
                "撤销未完成/被驳回/风险不会消除仍是真风险: {text}"
            );
        }
        assert!(find_genuine_snippet(&["公司股票被实施退市风险警示。"], "退市").is_some());
    }

    #[test]
    fn reduction_transition_in_same_sentence_is_kept() {
        let c = "控股股东承诺不减持，其他股东拟减持不超过2%股份。";
        let s = find_genuine_snippet(&[c], "减持").expect("其他股东真减持必须保留");
        assert!(s.contains("拟减持"), "{s}");
    }
}
