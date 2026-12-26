//! 收盘建池与次日 P-02 只认本轮确认的板块。快照还可能含有此前缓存的板块。
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Deserialize, Serialize)]
pub(super) struct Coverage {
    pub date: String,
    pub total: usize,
    pub failed: usize,
    pub snapshot_rows: usize,
    pub confirmed: Vec<(String, String, usize)>,
}

impl Coverage {
    pub(super) fn from_report(
        date: &str,
        report: stock_analysis::monitor::board_member::RankingBuildReport,
    ) -> Self {
        Self {
            date: date.into(),
            total: report.boards_total,
            failed: report.boards_failed,
            snapshot_rows: report.snapshot_rows,
            confirmed: report.per_board,
        }
    }

    pub(super) fn require_ready(&self, day: &str) -> Result<(), String> {
        let n = self.confirmed.len();
        if self.date != day || n.checked_add(self.failed) != Some(self.total) {
            return Err("板块归档日期或成败计数不符".into());
        }
        if self.total < 10 {
            return Err(format!("收盘榜单不足 10 个板块，实际 {}", self.total));
        }
        let required = (self.total as u128 * 85).div_ceil(100);
        if (n as u128) < required {
            return Err(format!(
                "收盘成分覆盖不足 {n}/{}，至少 {required} 个（85%）",
                self.total
            ));
        }
        let mut names = HashSet::new();
        let mut ids = HashSet::new();
        let mut remaining = self.snapshot_rows;
        for (name, id, count) in &self.confirmed {
            if name.trim().is_empty() || id.trim().is_empty() || *count == 0 {
                return Err("板块标识或成分数无效".into());
            }
            if !names.insert(name) || !ids.insert(id) {
                return Err("重复的板块名称或编号".into());
            }
            remaining = remaining
                .checked_sub(*count)
                .ok_or("快照行数少于已确认成分数")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: &str = "2026-12-25";

    fn sample() -> Coverage {
        Coverage {
            date: DAY.into(),
            total: 10,
            failed: 1,
            snapshot_rows: 1000,
            confirmed: (0..9)
                .map(|i| (format!("板块{i}"), format!("BK{i:04}"), 20))
                .collect(),
        }
    }

    #[test]
    fn archived_counts_require_unique_complete_memberships() {
        let mut c = sample();
        c.require_ready(DAY).unwrap();
        assert!(c.require_ready("2026-12-24").is_err());
        c.snapshot_rows = 179;
        assert!(c.require_ready(DAY).is_err());
        c.snapshot_rows = 180;
        c.confirmed[0].1 = "BK0001".into();
        assert!(c.require_ready(DAY).unwrap_err().contains("重复"));
        c.confirmed[0] = ("板块1".into(), "BK0000".into(), 20);
        assert!(c.require_ready(DAY).is_err());
        c.confirmed[0] = ("板块0".into(), "BK0000".into(), 0);
        assert!(c.require_ready(DAY).is_err());
    }

    #[test]
    fn a_partial_ranking_cannot_pass_by_shrinking_the_denominator() {
        let mut c = sample();
        c.failed = 0;
        assert!(c.require_ready(DAY).is_err());
        c.total = 9;
        assert!(c.require_ready(DAY).is_err());
        c.total = 10;
        c.confirmed.pop();
        c.failed = 2;
        assert!(c.require_ready(DAY).unwrap_err().contains("至少 9"));
    }
}
