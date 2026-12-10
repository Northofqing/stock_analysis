//! Ticket -> paper 买入意图的持久化队列。
//!
//! `paper_trades` 是 PaperLedgerV1 冻结源目录，不能加 `decision_id`；本表是
//! ticket 生产者与 paper executor 之间的独立队列，decision_id 是主键，保证
//! 同一条 decision 不会重复生成 paper 买入。

use diesel::connection::SimpleConnection;
use diesel::sql_types::{BigInt, Double, Nullable, Text};
use diesel::{QueryableByName, RunQueryDsl, SqliteConnection};

pub const STATUS_PENDING: &str = "pending";
pub const STATUS_SUBMITTED: &str = "submitted";
pub const STATUS_FILLED: &str = "filled";
pub const STATUS_NOT_FILLED: &str = "not_filled";
pub const STATUS_EXPIRED: &str = "expired";
pub const STATUS_REJECTED: &str = "rejected";

const DDL: &str = r#"
CREATE TABLE IF NOT EXISTS ticket_paper_intent (
  decision_id    TEXT PRIMARY KEY,
  ticket_id      INTEGER NOT NULL,
  code           TEXT NOT NULL,
  name           TEXT NOT NULL,
  side           TEXT NOT NULL CHECK (side = 'buy'),
  qty            INTEGER NOT NULL CHECK (qty > 0 AND qty % 100 = 0),
  limit_price    REAL NOT NULL CHECK (limit_price > 0),
  valid_until    TEXT,
  status         TEXT NOT NULL CHECK (
    status IN ('pending','submitted','filled','not_filled','expired','rejected')
  ),
  paper_plan_id  TEXT,
  paper_trade_id INTEGER,
  reject_reason  TEXT,
  created_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
  updated_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
CREATE INDEX IF NOT EXISTS idx_ticket_paper_intent_pending
  ON ticket_paper_intent(status, created_at);
"#;

#[derive(Debug, Clone, PartialEq)]
pub struct TicketPaperIntent {
    pub decision_id: String,
    pub ticket_id: i64,
    pub code: String,
    pub name: String,
    pub qty: i64,
    pub limit_price: f64,
    pub valid_until: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingTicketPaperIntent {
    pub decision_id: String,
    pub ticket_id: i64,
    pub code: String,
    pub name: String,
    pub qty: i64,
    pub limit_price: f64,
    pub valid_until: Option<String>,
}

impl PendingTicketPaperIntent {
    pub fn into_intent(self) -> TicketPaperIntent {
        TicketPaperIntent {
            decision_id: self.decision_id,
            ticket_id: self.ticket_id,
            code: self.code,
            name: self.name,
            qty: self.qty,
            limit_price: self.limit_price,
            valid_until: self.valid_until,
        }
    }
}

pub fn create_schema(conn: &mut SqliteConnection) -> Result<(), String> {
    conn.batch_execute(DDL)
        .map_err(|error| format!("ticket_paper_intent schema: {error}"))
}

/// Insert a pending intent. Returns true only when a new row was created.
pub fn insert_pending(
    conn: &mut SqliteConnection,
    intent: &TicketPaperIntent,
) -> Result<bool, String> {
    if intent.decision_id.trim().is_empty()
        || intent.code.trim().is_empty()
        || intent.qty <= 0
        || intent.qty % 100 != 0
        || !intent.limit_price.is_finite()
        || intent.limit_price <= 0.0
    {
        return Err(format!("invalid ticket paper intent: {intent:?}"));
    }
    let rows = diesel::sql_query(
        "INSERT OR IGNORE INTO ticket_paper_intent(
            decision_id, ticket_id, code, name, side, qty, limit_price, valid_until, status
         ) VALUES (?1, ?2, ?3, ?4, 'buy', ?5, ?6, ?7, 'pending')",
    )
    .bind::<Text, _>(&intent.decision_id)
    .bind::<BigInt, _>(intent.ticket_id)
    .bind::<Text, _>(&intent.code)
    .bind::<Text, _>(&intent.name)
    .bind::<BigInt, _>(intent.qty)
    .bind::<Double, _>(intent.limit_price)
    .bind::<Nullable<Text>, _>(intent.valid_until.as_deref())
    .execute(conn)
    .map_err(|error| format!("ticket_paper_intent insert: {error}"))?;
    Ok(rows > 0)
}

pub fn load_pending(
    conn: &mut SqliteConnection,
    now: &str,
) -> Result<Vec<PendingTicketPaperIntent>, String> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        decision_id: String,
        #[diesel(sql_type = BigInt)]
        ticket_id: i64,
        #[diesel(sql_type = Text)]
        code: String,
        #[diesel(sql_type = Text)]
        name: String,
        #[diesel(sql_type = BigInt)]
        qty: i64,
        #[diesel(sql_type = Double)]
        limit_price: f64,
        #[diesel(sql_type = Nullable<Text>)]
        valid_until: Option<String>,
    }
    let rows: Vec<Row> = diesel::sql_query(
        "SELECT decision_id, ticket_id, code, name, qty, limit_price, valid_until
           FROM ticket_paper_intent
          WHERE status = 'pending'
            AND (valid_until IS NULL OR valid_until >= ?1)
          ORDER BY created_at, decision_id",
    )
    .bind::<Text, _>(now)
    .load(conn)
    .map_err(|error| format!("ticket_paper_intent pending: {error}"))?;
    Ok(rows
        .into_iter()
        .map(|row| PendingTicketPaperIntent {
            decision_id: row.decision_id,
            ticket_id: row.ticket_id,
            code: row.code,
            name: row.name,
            qty: row.qty,
            limit_price: row.limit_price,
            valid_until: row.valid_until,
        })
        .collect())
}

pub fn expire_before(conn: &mut SqliteConnection, now: &str) -> Result<usize, String> {
    diesel::sql_query(
        "UPDATE ticket_paper_intent
            SET status = 'expired', reject_reason = 'valid_until elapsed',
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
          WHERE status = 'pending' AND valid_until IS NOT NULL AND valid_until < ?1",
    )
    .bind::<Text, _>(now)
    .execute(conn)
    .map_err(|error| format!("ticket_paper_intent expire: {error}"))
}

pub fn mark_submitted(
    conn: &mut SqliteConnection,
    decision_id: &str,
    paper_plan_id: &str,
) -> Result<(), String> {
    diesel::sql_query(
        "UPDATE ticket_paper_intent
            SET status = 'submitted', paper_plan_id = ?2,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
          WHERE decision_id = ?1 AND status IN ('pending','submitted')",
    )
    .bind::<Text, _>(decision_id)
    .bind::<Text, _>(paper_plan_id)
    .execute(conn)
    .map_err(|error| format!("ticket_paper_intent submitted: {error}"))?;
    Ok(())
}

pub fn mark_terminal(
    conn: &mut SqliteConnection,
    decision_id: &str,
    status: &str,
    paper_plan_id: Option<&str>,
    paper_trade_id: Option<i64>,
    reason: Option<&str>,
) -> Result<(), String> {
    if !matches!(
        status,
        STATUS_FILLED | STATUS_NOT_FILLED | STATUS_REJECTED | STATUS_EXPIRED
    ) {
        return Err(format!("invalid ticket paper terminal status: {status}"));
    }
    diesel::sql_query(
        "UPDATE ticket_paper_intent
            SET status = ?2, paper_plan_id = COALESCE(?3, paper_plan_id),
                paper_trade_id = COALESCE(?4, paper_trade_id),
                reject_reason = ?5,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
          WHERE decision_id = ?1",
    )
    .bind::<Text, _>(decision_id)
    .bind::<Text, _>(status)
    .bind::<Nullable<Text>, _>(paper_plan_id)
    .bind::<Nullable<BigInt>, _>(paper_trade_id)
    .bind::<Nullable<Text>, _>(reason)
    .execute(conn)
    .map_err(|error| format!("ticket_paper_intent terminal: {error}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use diesel::connection::Connection;

    fn intent(id: &str) -> TicketPaperIntent {
        TicketPaperIntent {
            decision_id: id.to_owned(),
            ticket_id: 1,
            code: "000001".to_owned(),
            name: "平安银行".to_owned(),
            qty: 100,
            limit_price: 10.0,
            valid_until: Some("2026-12-31".to_owned()),
        }
    }

    #[test]
    fn pending_is_idempotent_and_expires() {
        let mut conn = SqliteConnection::establish(":memory:").expect("memory db");
        create_schema(&mut conn).expect("schema");
        assert!(insert_pending(&mut conn, &intent("td-1")).expect("insert"));
        assert!(!insert_pending(&mut conn, &intent("td-1")).expect("duplicate"));
        assert_eq!(
            load_pending(&mut conn, "2026-12-10").expect("load").len(),
            1
        );
        assert_eq!(expire_before(&mut conn, "2027-01-01").expect("expire"), 1);
        assert!(load_pending(&mut conn, "2027-01-01")
            .expect("load")
            .is_empty());
    }

    #[test]
    fn terminal_only_accepts_known_status() {
        let mut conn = SqliteConnection::establish(":memory:").expect("memory db");
        create_schema(&mut conn).expect("schema");
        insert_pending(&mut conn, &intent("td-1")).expect("insert");
        assert!(mark_terminal(
            &mut conn,
            "td-1",
            STATUS_FILLED,
            Some("paper:x:ticket-buy-v1:td-1"),
            Some(7),
            None
        )
        .is_ok());
        assert!(mark_terminal(&mut conn, "td-1", "nonsense", None, None, None).is_err());
    }
}
