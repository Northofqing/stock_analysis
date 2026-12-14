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
-- 未产生交易的拒单/过期没有 lot。与状态变更同一语句提交，批量过期也不漏记。
CREATE TRIGGER IF NOT EXISTS ticket_paper_no_order_outcome
AFTER UPDATE OF status ON ticket_paper_intent
WHEN NEW.status IN ('rejected','expired') AND OLD.status != NEW.status
BEGIN
  INSERT INTO decision_outcome
    (outcome_id, decision_id, source, exit_leg, filled_qty, no_fill_reason, evaluated_at, data_version)
  VALUES (NEW.decision_id || ':paper:no_order:1', NEW.decision_id, 'paper', 1, 0,
          NEW.reject_reason, CURRENT_TIMESTAMP, 'ticket_intent_v1');
END;
"#;

#[derive(Debug, Clone, PartialEq, QueryableByName)]
pub struct TicketPaperIntent {
    #[diesel(sql_type = Text)]
    pub decision_id: String,
    #[diesel(sql_type = BigInt)]
    pub ticket_id: i64,
    #[diesel(sql_type = Text)]
    pub code: String,
    #[diesel(sql_type = Text)]
    pub name: String,
    #[diesel(sql_type = BigInt)]
    pub qty: i64,
    #[diesel(sql_type = Double)]
    pub limit_price: f64,
    #[diesel(sql_type = Nullable<Text>)]
    pub valid_until: Option<String>,
}

pub type PendingTicketPaperIntent = TicketPaperIntent;

impl TicketPaperIntent {
    pub fn into_intent(self) -> Self {
        self
    }
}

pub fn create_schema(conn: &mut SqliteConnection) -> Result<(), String> {
    super::decision_outcome::create_schema(conn).map_err(|e| e.to_string())?;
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
        || intent.qty > i64::from(u32::MAX)
        || intent.qty % 100 != 0
        || !intent.limit_price.is_finite()
        || intent.limit_price <= 0.0
    {
        return Err(format!("invalid ticket paper intent: {intent:?}"));
    }
    let rows = diesel::sql_query(
        "INSERT INTO ticket_paper_intent(
            decision_id, ticket_id, code, name, side, qty, limit_price, valid_until, status
         ) VALUES (?1, ?2, ?3, ?4, 'buy', ?5, ?6, ?7, 'pending') ON CONFLICT(decision_id) DO NOTHING",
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
    if rows == 0 {
        let existing = diesel::sql_query("SELECT decision_id,ticket_id,code,name,qty,limit_price,valid_until FROM ticket_paper_intent WHERE decision_id=?1")
            .bind::<Text,_>(&intent.decision_id).get_result::<TicketPaperIntent>(conn).map_err(|e|e.to_string())?;
        if existing != *intent {
            return Err(format!("conflicting intent for {}", intent.decision_id));
        }
    }
    Ok(rows > 0)
}

pub fn load_pending(
    conn: &mut SqliteConnection,
    now: &str,
) -> Result<Vec<PendingTicketPaperIntent>, String> {
    Ok(pending_with_time(conn, Some(now))?
        .into_iter()
        .map(|row| row.intent)
        .collect())
}

#[derive(QueryableByName)]
pub(crate) struct Pending {
    #[diesel(embed)]
    pub intent: TicketPaperIntent,
    #[diesel(sql_type = Text)]
    pub created_at: String,
}

pub(crate) fn pending_with_time(
    conn: &mut SqliteConnection,
    valid_on: Option<&str>,
) -> Result<Vec<Pending>, String> {
    diesel::sql_query(
        "SELECT decision_id, ticket_id, code, name, qty, limit_price, valid_until, created_at
           FROM ticket_paper_intent
          WHERE status = 'pending'
            AND (?1 IS NULL OR valid_until IS NULL OR valid_until >= ?1)
          ORDER BY created_at, decision_id",
    )
    .bind::<Nullable<Text>, _>(valid_on)
    .load(conn)
    .map_err(|error| format!("ticket_paper_intent pending: {error}"))
}

#[derive(QueryableByName)]
pub(crate) struct Submitted {
    #[diesel(embed)]
    pub intent: TicketPaperIntent,
    #[diesel(sql_type = Nullable<Text>)]
    pub paper_plan_id: Option<String>,
}

pub(crate) fn load_submitted(conn: &mut SqliteConnection) -> Result<Vec<Submitted>, String> {
    diesel::sql_query(
        "SELECT decision_id,ticket_id,code,name,qty,limit_price,valid_until,paper_plan_id
        FROM ticket_paper_intent WHERE status='submitted' ORDER BY created_at,decision_id",
    )
    .load(conn)
    .map_err(|e| e.to_string())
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
    if paper_plan_id.trim().is_empty() {
        return Err("missing paper plan id".into());
    }
    let changed = diesel::sql_query(
        "UPDATE ticket_paper_intent
            SET status = 'submitted', paper_plan_id = ?2,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
          WHERE decision_id = ?1 AND status = 'pending'",
    )
    .bind::<Text, _>(decision_id)
    .bind::<Text, _>(paper_plan_id)
    .execute(conn)
    .map_err(|error| format!("ticket_paper_intent submitted: {error}"))?;
    if changed != 1 {
        return Err(format!("intent {decision_id} is not pending"));
    }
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
    if status != STATUS_FILLED && reason.unwrap_or_default().trim().is_empty() {
        return Err("missing no-fill reason".into());
    }
    if status == STATUS_FILLED && (paper_trade_id.is_none() || paper_plan_id.is_none()) {
        return Err("missing fill evidence".into());
    }
    let changed = diesel::sql_query(
        "UPDATE ticket_paper_intent
            SET status = ?2, paper_plan_id = COALESCE(?3, paper_plan_id),
                paper_trade_id = COALESCE(?4, paper_trade_id),
                reject_reason = ?5,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
          WHERE decision_id = ?1 AND (status='pending' OR
            (status='submitted' AND paper_plan_id=?3 AND ?2 <> 'expired'))",
    )
    .bind::<Text, _>(decision_id)
    .bind::<Text, _>(status)
    .bind::<Nullable<Text>, _>(paper_plan_id)
    .bind::<Nullable<BigInt>, _>(paper_trade_id)
    .bind::<Nullable<Text>, _>(reason)
    .execute(conn)
    .map_err(|error| format!("ticket_paper_intent terminal: {error}"))?;
    if changed != 1 {
        return Err(format!("intent {decision_id} terminal transition conflict"));
    }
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

    #[test]
    fn intent_has_one_payload_one_claim_and_one_terminal_state() {
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        create_schema(&mut conn).unwrap();
        let mut item = intent("td-1");
        insert_pending(&mut conn, &item).unwrap();
        item.qty = 200;
        assert!(insert_pending(&mut conn, &item).is_err());
        mark_submitted(&mut conn, "td-1", "plan").unwrap();
        assert!(mark_submitted(&mut conn, "td-1", "plan").is_err());
        assert!(mark_terminal(
            &mut conn,
            "td-1",
            STATUS_REJECTED,
            None,
            None,
            Some("late quote")
        )
        .is_err());
        assert!(mark_terminal(
            &mut conn,
            "td-1",
            STATUS_FILLED,
            Some("other"),
            Some(7),
            None
        )
        .is_err());
        mark_terminal(
            &mut conn,
            "td-1",
            STATUS_FILLED,
            Some("plan"),
            Some(7),
            None,
        )
        .unwrap();
        assert!(mark_terminal(
            &mut conn,
            "td-1",
            STATUS_REJECTED,
            Some("plan"),
            None,
            Some("late")
        )
        .is_err());
    }

    #[test]
    fn competing_workers_only_one_claims_the_same_intent() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("TEST_CODE_ticket_claim.db");
        let path = file.to_str().unwrap();
        let mut conn = SqliteConnection::establish(path).unwrap();
        create_schema(&mut conn).unwrap();
        insert_pending(&mut conn, &intent("race")).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let claim = |plan: &str| {
            let mut worker = SqliteConnection::establish(path).unwrap();
            worker.batch_execute("PRAGMA busy_timeout=5000").unwrap();
            barrier.wait();
            mark_submitted(&mut worker, "race", plan)
        };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| claim("plan-a"));
            let second = scope.spawn(|| claim("plan-b"));
            (first.join().unwrap(), second.join().unwrap())
        });
        let (winner, error) = match (first, second) {
            (Ok(()), Err(e)) => ("plan-a", e),
            (Err(e), Ok(())) => ("plan-b", e),
            other => panic!("expected a single claim: {other:?}"),
        };
        assert!(error.contains("not pending"), "{error}");
        assert_eq!(
            load_submitted(&mut conn).unwrap()[0]
                .paper_plan_id
                .as_deref(),
            Some(winner)
        );
    }

    #[test]
    fn no_order_outcomes_are_atomic_and_have_no_fake_lot() {
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        create_schema(&mut conn).unwrap();
        super::super::decision_outcome::create_schema(&mut conn).unwrap();
        for id in ["reject", "expire"] {
            insert_pending(&mut conn, &intent(id)).unwrap();
        }
        conn.batch_execute("CREATE TRIGGER fail BEFORE INSERT ON decision_outcome BEGIN SELECT RAISE(ABORT,'fault'); END;").unwrap();
        assert!(mark_terminal(
            &mut conn,
            "reject",
            STATUS_REJECTED,
            None,
            None,
            Some("stale")
        )
        .is_err());
        assert!(expire_before(&mut conn, "2027-01-01").is_err());
        assert_eq!(load_pending(&mut conn, "2026-12-01").unwrap().len(), 2);
        conn.batch_execute("DROP TRIGGER fail").unwrap();
        mark_terminal(
            &mut conn,
            "reject",
            STATUS_REJECTED,
            None,
            None,
            Some("stale"),
        )
        .unwrap();
        assert_eq!(expire_before(&mut conn, "2027-01-01").unwrap(), 1);
        #[derive(QueryableByName)]
        struct Count {
            #[diesel(sql_type=BigInt)]
            n: i64,
        }
        assert_eq!(diesel::sql_query("SELECT COUNT(*) AS n FROM decision_outcome WHERE lot_ref IS NULL AND source='paper' AND filled_qty=0 AND no_fill_reason IN ('stale','valid_until elapsed')").get_result::<Count>(&mut conn).unwrap().n,2);
    }
}
