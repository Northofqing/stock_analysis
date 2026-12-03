//! 公司行动窗口检查：只回答“回看窗口内有没有 action”，不计算复权因子。
//!
//! 日线当前是 Unadjusted；有 action 时 MA/ATR/MACD/RSI 可能跨除权失真。
//! 调用方据此打 `adjustment_gap`，不得把未复权值当成精确值。

use diesel::sql_types::{BigInt, Text};
use diesel::{QueryableByName, RunQueryDsl, SqliteConnection};

#[derive(QueryableByName)]
struct CountRow {
    #[diesel(sql_type = BigInt)]
    n: i64,
}

/// `start..=end` 内是否存在该票的公司行动。
///
/// 表不存在或查询失败时返回 false：这是可见性标记，不能反过来阻断主流程。
pub(crate) fn has_corporate_action_between(
    conn: &mut SqliteConnection,
    code: &str,
    start: &str,
    end: &str,
) -> bool {
    diesel::sql_query(
        "SELECT COUNT(*) AS n FROM corporate_action \
          WHERE code = ?1 AND COALESCE(ex_on, effective_on) BETWEEN ?2 AND ?3",
    )
    .bind::<Text, _>(code)
    .bind::<Text, _>(start)
    .bind::<Text, _>(end)
    .get_result::<CountRow>(conn)
    .map(|row| row.n > 0)
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use diesel::connection::SimpleConnection;
    use diesel::Connection;

    fn connection() -> SqliteConnection {
        let mut conn = SqliteConnection::establish(":memory:").expect("in-memory sqlite");
        conn.batch_execute(
            "CREATE TABLE corporate_action (\
               code TEXT NOT NULL, effective_on TEXT NOT NULL, ex_on TEXT, category TEXT NOT NULL);",
        )
        .expect("schema");
        conn
    }

    #[test]
    fn detects_action_inside_window_and_ignores_outside() {
        let mut conn = connection();
        diesel::sql_query(
            "INSERT INTO corporate_action (code, effective_on, ex_on, category) \
             VALUES ('600000', '2026-11-20', '2026-11-21', 'Distribution')",
        )
        .execute(&mut conn)
        .expect("insert");

        assert!(has_corporate_action_between(
            &mut conn,
            "600000",
            "2026-11-01",
            "2026-11-30"
        ));
        assert!(!has_corporate_action_between(
            &mut conn,
            "600000",
            "2026-10-01",
            "2026-10-31"
        ));
    }

    #[test]
    fn missing_table_is_not_a_blocker() {
        let mut conn = SqliteConnection::establish(":memory:").expect("in-memory sqlite");
        assert!(!has_corporate_action_between(
            &mut conn,
            "600000",
            "2026-11-01",
            "2026-11-30"
        ));
    }
}
