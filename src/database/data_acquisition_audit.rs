//! BR-159 immutable market-data acquisition audit and provider-state evidence.

use diesel::prelude::*;
use diesel::sql_types::{BigInt, Integer, Nullable, Text};
use rusqlite::OptionalExtension as _;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::DatabaseManager;

const AUDIT_SCHEMA_VERSION: i32 = 1;
const AUDIT_CHAIN_GENESIS: &str = "BR159_DATA_ACQUISITION_AUDIT_GENESIS_V1";
const LOAD_AUDIT_ROWS_SQL: &str =
    "SELECT id, schema_version, capability, provider, source, request_hash,
            source_at, observed_at, batch_id, outcome, request_count,
            accepted_count, rejected_count, reason_code, retryable, created_at
     FROM data_acquisition_audit ORDER BY id ASC";
const LOAD_CHAIN_ROWS_SQL: &str = "SELECT acquisition_audit_id, previous_hash, record_hash
     FROM data_acquisition_audit_chain ORDER BY acquisition_audit_id ASC";

#[derive(Debug, Clone)]
pub struct DataAcquisitionAuditRecord<'a> {
    pub capability: &'a str,
    pub provider: &'a str,
    pub source: &'a str,
    pub request_hash: &'a str,
    pub source_at: Option<&'a str>,
    pub observed_at: &'a str,
    pub batch_id: Option<&'a str>,
    pub outcome: &'a str,
    pub request_count: i64,
    pub accepted_count: i64,
    pub rejected_count: i64,
    pub reason_code: &'a str,
    pub retryable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataAcquisitionAuditReceipt {
    pub audit_id: i64,
    pub record_hash: String,
    pub previous_outcome: Option<String>,
    pub current_outcome: String,
}

impl DataAcquisitionAuditReceipt {
    pub fn provider_state_changed(&self) -> bool {
        self.previous_outcome
            .as_deref()
            .is_some_and(|previous| previous != self.current_outcome)
    }
}

/// Complete BR-159 facts validated from the connection's snapshot, not a W15 attestation.
///
/// The caller still has to authenticate the connection's source and bind its
/// namespace, business date, source contract/version and readiness scope. This
/// does not certify the commit state of an enclosing caller-owned transaction.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct VerifiedAcquisitionAudit {
    receipt: DataAcquisitionAuditReceipt,
    audit: PersistedAcquisitionAudit,
}

impl std::fmt::Debug for VerifiedAcquisitionAudit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VerifiedAcquisitionAudit")
            .field("audit_id", &self.receipt.audit_id)
            .field("record_hash", &self.receipt.record_hash)
            .finish_non_exhaustive()
    }
}

#[cfg_attr(not(test), allow(dead_code))]
impl VerifiedAcquisitionAudit {
    pub(crate) fn receipt(&self) -> &DataAcquisitionAuditReceipt {
        &self.receipt
    }

    /// Explicit access to protected raw fields; do not log or publish this view.
    /// Outcomes and timestamps retain BR-159 semantics, not W15 interpretations.
    pub(crate) fn record(&self) -> DataAcquisitionAuditRecord<'_> {
        self.audit.record()
    }
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("acquisition audit facts could not be verified")]
pub(crate) struct AcquisitionAuditReadError;

/// Read both audit tables in one DEFERRED transaction and reuse the existing
/// complete-chain/receipt verifier. No database opening, initialization,
/// migration, checkpoint, or observation interpretation occurs here.
///
/// A source-owned, side-effect-safe opener is a separate prerequisite. This
/// function cannot certify the identity or configuration of an arbitrary connection.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn read_verified_acquisition_audit(
    connection: &mut SqliteConnection,
    receipt: &DataAcquisitionAuditReceipt,
) -> Result<VerifiedAcquisitionAudit, AcquisitionAuditReadError> {
    connection
        .transaction::<_, diesel::result::Error, _>(|connection| {
            let audits = load_audit_rows(connection)?;
            let chain = load_chain_rows(connection)?;
            verify_loaded_acquisition(audits, chain, receipt)
        })
        .map_err(|_| AcquisitionAuditReadError)
}

/// Load BR-159 facts through a source-owner supplied transaction.
///
/// Before calling, the source owner must safely open the database and verify
/// its schema, registration, and source identity. This adapter neither opens a
/// connection nor changes pragmas, and the caller retains responsibility for
/// ending the transaction and closing the connection. A successful return does
/// not certify that the enclosing transaction's facts have been committed.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn read_acquisition_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    receipt: &DataAcquisitionAuditReceipt,
) -> Result<VerifiedAcquisitionAudit, AcquisitionAuditReadError> {
    let audits =
        load_audit_rows_in_transaction(transaction).map_err(|_| AcquisitionAuditReadError)?;
    let chain =
        load_chain_rows_in_transaction(transaction).map_err(|_| AcquisitionAuditReadError)?;
    verify_loaded_acquisition(audits, chain, receipt).map_err(|_| AcquisitionAuditReadError)
}

/// Validate the complete existing BR-159 chain in a caller-owned snapshot.
/// Schema/source admission remains the caller's separate prerequisite.
pub(crate) fn validate_acquisition_chain_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
) -> Result<(), AcquisitionAuditReadError> {
    let audits =
        load_audit_rows_in_transaction(transaction).map_err(|_| AcquisitionAuditReadError)?;
    let chain =
        load_chain_rows_in_transaction(transaction).map_err(|_| AcquisitionAuditReadError)?;
    validate_data_acquisition_audit_chain_rows(&audits, &chain)
        .map(|_| ())
        .map_err(|_| AcquisitionAuditReadError)
}

/// Verify one already-admitted BR-159 receipt without rescanning the complete history.
pub(crate) fn verify_acquisition_receipt_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    receipt: &DataAcquisitionAuditReceipt,
    expected: &DataAcquisitionAuditRecord<'_>,
) -> Result<(), AcquisitionAuditReadError> {
    validate_record(expected).map_err(|_| AcquisitionAuditReadError)?;
    let audit = transaction
        .query_row(
            "SELECT id, schema_version, capability, provider, source, request_hash, \
                    source_at, observed_at, batch_id, outcome, request_count, \
                    accepted_count, rejected_count, reason_code, retryable, created_at \
             FROM data_acquisition_audit WHERE id=?1",
            [receipt.audit_id],
            persisted_acquisition_audit_from_row,
        )
        .map_err(|_| AcquisitionAuditReadError)?;
    let chain = transaction
        .query_row(
            "SELECT acquisition_audit_id,previous_hash,record_hash \
             FROM data_acquisition_audit_chain WHERE acquisition_audit_id=?1",
            [receipt.audit_id],
            audit_chain_row_from_row,
        )
        .map_err(|_| AcquisitionAuditReadError)?;
    let previous_outcome = transaction
        .query_row(
            "SELECT outcome FROM data_acquisition_audit \
             WHERE id<?1 AND capability=?2 AND provider=?3 ORDER BY id DESC LIMIT 1",
            rusqlite::params![receipt.audit_id, expected.capability, expected.provider],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| AcquisitionAuditReadError)?;
    let expected_hash = calculate_record_hash(&chain.previous_hash, &audit)
        .map_err(|_| AcquisitionAuditReadError)?;
    let actual = audit.record();
    if actual.capability != expected.capability
        || actual.provider != expected.provider
        || actual.source != expected.source
        || actual.request_hash != expected.request_hash
        || actual.source_at != expected.source_at
        || actual.observed_at != expected.observed_at
        || actual.batch_id != expected.batch_id
        || actual.outcome != expected.outcome
        || actual.request_count != expected.request_count
        || actual.accepted_count != expected.accepted_count
        || actual.rejected_count != expected.rejected_count
        || actual.reason_code != expected.reason_code
        || actual.retryable != expected.retryable
        || chain.acquisition_audit_id != audit.id
        || chain.record_hash != expected_hash
        || receipt.audit_id != audit.id
        || receipt.record_hash != chain.record_hash
        || receipt.previous_outcome != previous_outcome
        || receipt.current_outcome != audit.outcome
    {
        return Err(AcquisitionAuditReadError);
    }
    Ok(())
}

fn verify_loaded_acquisition(
    audits: Vec<PersistedAcquisitionAudit>,
    chain: Vec<AuditChainRow>,
    receipt: &DataAcquisitionAuditReceipt,
) -> diesel::QueryResult<VerifiedAcquisitionAudit> {
    let audit = audits
        .iter()
        .find(|audit| audit.id == receipt.audit_id)
        .ok_or_else(|| audit_error("acquisition audit record missing"))?;
    verify_data_acquisition_receipt_snapshot(&audits, &chain, receipt, &audit.record())?;
    Ok(VerifiedAcquisitionAudit {
        receipt: receipt.clone(),
        audit: audit.clone(),
    })
}

#[derive(Clone, Debug, QueryableByName, Serialize)]
struct PersistedAcquisitionAudit {
    #[diesel(sql_type = BigInt)]
    id: i64,
    #[diesel(sql_type = Integer)]
    schema_version: i32,
    #[diesel(sql_type = Text)]
    capability: String,
    #[diesel(sql_type = Text)]
    provider: String,
    #[diesel(sql_type = Text)]
    source: String,
    #[diesel(sql_type = Text)]
    request_hash: String,
    #[diesel(sql_type = Nullable<Text>)]
    source_at: Option<String>,
    #[diesel(sql_type = Text)]
    observed_at: String,
    #[diesel(sql_type = Nullable<Text>)]
    batch_id: Option<String>,
    #[diesel(sql_type = Text)]
    outcome: String,
    #[diesel(sql_type = BigInt)]
    request_count: i64,
    #[diesel(sql_type = BigInt)]
    accepted_count: i64,
    #[diesel(sql_type = BigInt)]
    rejected_count: i64,
    #[diesel(sql_type = Text)]
    reason_code: String,
    #[diesel(sql_type = Integer)]
    retryable: i32,
    #[diesel(sql_type = Text)]
    created_at: String,
}

impl PersistedAcquisitionAudit {
    fn record(&self) -> DataAcquisitionAuditRecord<'_> {
        DataAcquisitionAuditRecord {
            capability: &self.capability,
            provider: &self.provider,
            source: &self.source,
            request_hash: &self.request_hash,
            source_at: self.source_at.as_deref(),
            observed_at: &self.observed_at,
            batch_id: self.batch_id.as_deref(),
            outcome: &self.outcome,
            request_count: self.request_count,
            accepted_count: self.accepted_count,
            rejected_count: self.rejected_count,
            reason_code: &self.reason_code,
            retryable: self.retryable != 0,
        }
    }
}

#[derive(Debug, QueryableByName)]
struct AuditChainRow {
    #[diesel(sql_type = BigInt)]
    acquisition_audit_id: i64,
    #[diesel(sql_type = Text)]
    previous_hash: String,
    #[diesel(sql_type = Text)]
    record_hash: String,
}

#[derive(Debug, QueryableByName)]
struct PreviousOutcomeRow {
    #[diesel(sql_type = Text)]
    outcome: String,
}

fn audit_error(message: impl Into<String>) -> diesel::result::Error {
    diesel::result::Error::QueryBuilderError(Box::new(std::io::Error::other(message.into())))
}

fn validate_record(record: &DataAcquisitionAuditRecord<'_>) -> Result<(), String> {
    for (field, value) in [
        ("capability", record.capability),
        ("provider", record.provider),
        ("source", record.source),
        ("observed_at", record.observed_at),
        ("outcome", record.outcome),
        ("reason_code", record.reason_code),
    ] {
        if value.trim().is_empty() {
            return Err(format!(
                "BR-159 acquisition audit {field} must not be blank"
            ));
        }
    }
    if record.request_hash.len() != 64
        || !record
            .request_hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(
            "BR-159 acquisition audit request_hash must be 64 lowercase hex characters".to_string(),
        );
    }
    if !matches!(
        record.outcome,
        "available"
            | "verified_empty"
            | "invalid_request"
            | "unavailable"
            | "stale"
            | "partial"
            | "conflict"
            | "unsupported"
    ) {
        return Err(format!(
            "BR-159 acquisition audit has unknown outcome {}",
            record.outcome
        ));
    }
    if record.request_count < 0 || record.accepted_count < 0 || record.rejected_count < 0 {
        return Err("BR-159 acquisition audit counters must be non-negative".to_string());
    }
    if matches!(record.outcome, "available" | "verified_empty")
        && record
            .batch_id
            .is_none_or(|batch_id| batch_id.trim().is_empty())
    {
        return Err(format!(
            "BR-159 {} acquisition audit must retain a provider batch_id",
            record.outcome
        ));
    }
    Ok(())
}

fn load_audit_rows(
    conn: &mut SqliteConnection,
) -> diesel::QueryResult<Vec<PersistedAcquisitionAudit>> {
    diesel::sql_query(LOAD_AUDIT_ROWS_SQL).load(conn)
}

fn load_chain_rows(conn: &mut SqliteConnection) -> diesel::QueryResult<Vec<AuditChainRow>> {
    diesel::sql_query(LOAD_CHAIN_ROWS_SQL).load(conn)
}

fn load_audit_rows_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<Vec<PersistedAcquisitionAudit>> {
    let mut statement = transaction.prepare(LOAD_AUDIT_ROWS_SQL)?;
    let rows = statement.query_map([], persisted_acquisition_audit_from_row)?;
    rows.collect()
}

fn persisted_acquisition_audit_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<PersistedAcquisitionAudit> {
    Ok(PersistedAcquisitionAudit {
        id: row.get(0)?,
        schema_version: row.get(1)?,
        capability: row.get(2)?,
        provider: row.get(3)?,
        source: row.get(4)?,
        request_hash: row.get(5)?,
        source_at: row.get(6)?,
        observed_at: row.get(7)?,
        batch_id: row.get(8)?,
        outcome: row.get(9)?,
        request_count: row.get(10)?,
        accepted_count: row.get(11)?,
        rejected_count: row.get(12)?,
        reason_code: row.get(13)?,
        retryable: row.get(14)?,
        created_at: row.get(15)?,
    })
}

fn load_chain_rows_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<Vec<AuditChainRow>> {
    let mut statement = transaction.prepare(LOAD_CHAIN_ROWS_SQL)?;
    let rows = statement.query_map([], audit_chain_row_from_row)?;
    rows.collect()
}

fn audit_chain_row_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AuditChainRow> {
    Ok(AuditChainRow {
        acquisition_audit_id: row.get(0)?,
        previous_hash: row.get(1)?,
        record_hash: row.get(2)?,
    })
}

fn load_audit_tail(
    conn: &mut SqliteConnection,
) -> diesel::QueryResult<Option<PersistedAcquisitionAudit>> {
    diesel::sql_query(
        "SELECT id, schema_version, capability, provider, source, request_hash,
                source_at, observed_at, batch_id, outcome, request_count,
                accepted_count, rejected_count, reason_code, retryable, created_at
         FROM data_acquisition_audit ORDER BY id DESC LIMIT 1",
    )
    .get_result(conn)
    .optional()
}

fn load_chain_tail(conn: &mut SqliteConnection) -> diesel::QueryResult<Option<AuditChainRow>> {
    diesel::sql_query(
        "SELECT acquisition_audit_id, previous_hash, record_hash
         FROM data_acquisition_audit_chain ORDER BY acquisition_audit_id DESC LIMIT 1",
    )
    .get_result(conn)
    .optional()
}

fn calculate_record_hash(
    previous_hash: &str,
    record: &PersistedAcquisitionAudit,
) -> diesel::QueryResult<String> {
    let payload = serde_json::to_vec(record)
        .map_err(|error| audit_error(format!("BR-159 serialize acquisition audit row: {error}")))?;
    let mut hasher = Sha256::new();
    hasher.update(b"BR159_DATA_ACQUISITION_AUDIT_V1\0");
    hasher.update(previous_hash.as_bytes());
    hasher.update(b"\0");
    hasher.update(payload);
    Ok(hex::encode(hasher.finalize()))
}

fn validate_data_acquisition_audit_chain_rows(
    audits: &[PersistedAcquisitionAudit],
    chain: &[AuditChainRow],
) -> diesel::QueryResult<String> {
    if audits.len() != chain.len() {
        return Err(audit_error(format!(
            "BR-159 acquisition audit hash chain length mismatch: audit_rows={}, chain_rows={}",
            audits.len(),
            chain.len()
        )));
    }

    let mut previous = AUDIT_CHAIN_GENESIS.to_string();
    for (audit, evidence) in audits.iter().zip(chain.iter()) {
        validate_audit_pair(audit, evidence, &previous)?;
        previous = evidence.record_hash.clone();
    }
    Ok(previous)
}

fn validate_audit_pair(
    audit: &PersistedAcquisitionAudit,
    evidence: &AuditChainRow,
    previous: &str,
) -> diesel::QueryResult<()> {
    if audit.schema_version != AUDIT_SCHEMA_VERSION
        || evidence.acquisition_audit_id != audit.id
        || evidence.previous_hash != previous
    {
        return Err(audit_error(format!(
            "BR-159 acquisition audit linkage/schema mismatch at audit id {}",
            audit.id
        )));
    }
    if evidence.record_hash != calculate_record_hash(previous, audit)? {
        return Err(audit_error(format!(
            "BR-159 acquisition audit hash mismatch at audit id {}",
            audit.id
        )));
    }
    Ok(())
}

const AUDIT_VALIDATION_PAGE_SIZE: i64 = 1024;

fn load_audit_page(
    conn: &mut SqliteConnection,
    after: Option<i64>,
    limit: i64,
) -> diesel::QueryResult<Vec<PersistedAcquisitionAudit>> {
    match after {
        None => diesel::sql_query(format!("{LOAD_AUDIT_ROWS_SQL} LIMIT ?"))
            .bind::<BigInt, _>(limit)
            .load(conn),
        Some(id) => diesel::sql_query(format!(
            "{} LIMIT ?",
            LOAD_AUDIT_ROWS_SQL.replace(" ORDER BY", " WHERE id > ? ORDER BY")
        ))
        .bind::<BigInt, _>(id)
        .bind::<BigInt, _>(limit)
        .load(conn),
    }
}
fn load_chain_page(
    conn: &mut SqliteConnection,
    after: Option<i64>,
    limit: i64,
) -> diesel::QueryResult<Vec<AuditChainRow>> {
    match after {
        None => diesel::sql_query(format!("{LOAD_CHAIN_ROWS_SQL} LIMIT ?"))
            .bind::<BigInt, _>(limit)
            .load(conn),
        Some(id) => diesel::sql_query(format!(
            "{} LIMIT ?",
            LOAD_CHAIN_ROWS_SQL.replace(" ORDER BY", " WHERE acquisition_audit_id > ? ORDER BY")
        ))
        .bind::<BigInt, _>(id)
        .bind::<BigInt, _>(limit)
        .load(conn),
    }
}

#[derive(QueryableByName)]
struct AuditRowCount {
    #[diesel(sql_type = BigInt)]
    count: i64,
}

fn validate_audit_chain_paged(
    conn: &mut SqliteConnection,
    page_size: i64,
    after_first_audit_page: impl FnMut(),
) -> diesel::QueryResult<String> {
    Ok(
        validate_full_snapshot(conn, page_size, after_first_audit_page)?
            .map_or_else(|| AUDIT_CHAIN_GENESIS.to_owned(), |tail| tail.record_hash),
    )
}

/// The hook is a private deterministic test seam, called between the first audit and chain data pages.
/// Production supplies a no-op. Both table EOFs and all hashing stay in this transaction.
fn validate_full_snapshot(
    conn: &mut SqliteConnection,
    page_size: i64,
    mut after_first_audit_page: impl FnMut(),
) -> diesel::QueryResult<Option<CheckpointRow>> {
    if !(1..=AUDIT_VALIDATION_PAGE_SIZE).contains(&page_size) {
        return Err(audit_error("BR-159 invalid validation page size"));
    }
    conn.transaction::<_, diesel::result::Error, _>(|conn| {
        // Preserve exact length diagnostics and their precedence, in the same snapshot.
        let audit_count = diesel::sql_query("SELECT COUNT(*) AS count FROM data_acquisition_audit")
            .get_result::<AuditRowCount>(conn)?
            .count;
        let chain_count =
            diesel::sql_query("SELECT COUNT(*) AS count FROM data_acquisition_audit_chain")
                .get_result::<AuditRowCount>(conn)?
                .count;
        if audit_count != chain_count {
            return Err(audit_error(format!(
                "BR-159 acquisition audit hash chain length mismatch: audit_rows={}, chain_rows={}",
                audit_count, chain_count
            )));
        }
        let mut audit_cursor = None;
        let mut chain_cursor = None;
        let mut previous = AUDIT_CHAIN_GENESIS.to_owned();
        let mut validated = 0i64;
        loop {
            let audits = load_audit_page(conn, audit_cursor, page_size)?;
            if audit_cursor.is_none() {
                after_first_audit_page();
            }
            let chain = load_chain_page(conn, chain_cursor, page_size)?;
            if audits.len() != chain.len() {
                return Err(audit_error("BR-159 acquisition audit page length mismatch"));
            }
            if audits.is_empty() {
                if validated != audit_count {
                    return Err(audit_error(
                        "BR-159 acquisition audit validated count mismatch",
                    ));
                }
                return Ok(audit_cursor.map(|audit_id| CheckpointRow {
                    audit_id,
                    record_hash: previous,
                    audit_count: validated,
                }));
            }
            for (audit, evidence) in audits.iter().zip(&chain) {
                if audit_cursor.is_some_and(|id| audit.id <= id)
                    || chain_cursor.is_some_and(|id| evidence.acquisition_audit_id <= id)
                {
                    return Err(audit_error("BR-159 acquisition audit ID ordering mismatch"));
                }
                validate_audit_pair(audit, evidence, &previous)?;
                previous.clone_from(&evidence.record_hash);
                audit_cursor = Some(audit.id);
                chain_cursor = Some(evidence.acquisition_audit_id);
                validated += 1;
            }
        }
    })
}

#[derive(QueryableByName, PartialEq)]
struct CheckpointRow {
    #[diesel(sql_type = BigInt)]
    audit_id: i64,
    #[diesel(sql_type = Text)]
    record_hash: String,
    #[diesel(sql_type = BigInt)]
    audit_count: i64,
}

fn load_audit_validation_checkpoint(
    conn: &mut SqliteConnection,
) -> diesel::QueryResult<Option<CheckpointRow>> {
    diesel::sql_query(
        "SELECT audit_id, record_hash, audit_count \
         FROM data_acquisition_audit_validation_checkpoint WHERE singleton = 1",
    )
    .get_result(conn)
    .optional()
}

fn write_audit_validation_checkpoint(
    conn: &mut SqliteConnection,
    audit_id: i64,
    record_hash: &str,
    audit_count: i64,
) -> diesel::QueryResult<()> {
    diesel::sql_query(
        "INSERT INTO data_acquisition_audit_validation_checkpoint
            (singleton,audit_id,record_hash,audit_count)
         VALUES(1,?,?,?)
         ON CONFLICT(singleton) DO UPDATE SET
            audit_id=excluded.audit_id,
            record_hash=excluded.record_hash,
            audit_count=excluded.audit_count,
            created_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')",
    )
    .bind::<BigInt, _>(audit_id)
    .bind::<Text, _>(record_hash)
    .bind::<BigInt, _>(audit_count)
    .execute(conn)?;
    Ok(())
}

fn clear_audit_validation_checkpoint(conn: &mut SqliteConnection) -> diesel::QueryResult<()> {
    diesel::sql_query("DELETE FROM data_acquisition_audit_validation_checkpoint WHERE singleton = 1")
        .execute(conn)?;
    Ok(())
}

fn validate_audit_chain_from_checkpoint(
    conn: &mut SqliteConnection,
    checkpoint: &CheckpointRow,
) -> diesel::QueryResult<CheckpointRow> {
    let audit_count = diesel::sql_query("SELECT COUNT(*) AS count FROM data_acquisition_audit")
        .get_result::<AuditRowCount>(conn)?
        .count;
    let chain_count =
        diesel::sql_query("SELECT COUNT(*) AS count FROM data_acquisition_audit_chain")
            .get_result::<AuditRowCount>(conn)?
            .count;
    if audit_count != chain_count || audit_count < checkpoint.audit_count {
        return Err(audit_error(format!(
            "BR-159 acquisition audit checkpoint count mismatch: audit_rows={audit_count}, chain_rows={chain_count}, checkpoint={}",
            checkpoint.audit_count
        )));
    }
    // Verify the checkpoint row itself against its chain link and ensure the
    // checkpoint really covers the declared prefix. A self-consistent row in
    // the middle of the chain must not be able to claim the full row count.
    let checkpoint_audit: PersistedAcquisitionAudit = diesel::sql_query(
        "SELECT id, schema_version, capability, provider, source, request_hash,
                source_at, observed_at, batch_id, outcome, request_count,
                accepted_count, rejected_count, reason_code, retryable, created_at
         FROM data_acquisition_audit WHERE id = ?",
    )
    .bind::<BigInt, _>(checkpoint.audit_id)
    .get_result(conn)
    .map_err(|error| audit_error(format!("BR-159 checkpoint audit row missing: {error}")))?;
    let checkpoint_chain: AuditChainRow = diesel::sql_query(
        "SELECT acquisition_audit_id, previous_hash, record_hash
         FROM data_acquisition_audit_chain WHERE acquisition_audit_id = ?",
    )
    .bind::<BigInt, _>(checkpoint.audit_id)
    .get_result(conn)
    .map_err(|error| audit_error(format!("BR-159 checkpoint chain row missing: {error}")))?;
    let preceding_chain: Option<AuditChainRow> = diesel::sql_query(
        "SELECT acquisition_audit_id, previous_hash, record_hash
         FROM data_acquisition_audit_chain
         WHERE acquisition_audit_id < ? ORDER BY acquisition_audit_id DESC LIMIT 1",
    )
    .bind::<BigInt, _>(checkpoint.audit_id)
    .get_result(conn)
    .optional()
    .map_err(|error| audit_error(format!("BR-159 checkpoint predecessor read: {error}")))?;
    let expected_previous = preceding_chain
        .as_ref()
        .map_or(AUDIT_CHAIN_GENESIS, |row| row.record_hash.as_str());
    if checkpoint_chain.previous_hash != expected_previous {
        return Err(audit_error(
            "BR-159 checkpoint is not anchored to its predecessor",
        ));
    }
    validate_audit_pair(&checkpoint_audit, &checkpoint_chain, &checkpoint_chain.previous_hash)?;
    if checkpoint_chain.record_hash != checkpoint.record_hash {
        return Err(audit_error("BR-159 checkpoint record hash mismatch"));
    }
    // Only after the checkpoint row, its predecessor link and its own hash
    // have been verified: if it covers the full row count, prove it is the
    // real audit/chain tail with indexed lookups instead of an O(n) COUNT.
    if checkpoint.audit_count == audit_count {
        let audit_tail = load_audit_tail(conn)?;
        let chain_tail = load_chain_tail(conn)?;
        if audit_tail.as_ref().map(|row| row.id) != Some(checkpoint.audit_id)
            || chain_tail
                .as_ref()
                .map(|row| row.acquisition_audit_id)
                != Some(checkpoint.audit_id)
        {
            return Err(audit_error(
                "BR-159 checkpoint claims full coverage but is not the audit and chain tail",
            ));
        }
        return Ok(CheckpointRow {
            audit_id: checkpoint.audit_id,
            record_hash: checkpoint.record_hash.clone(),
            audit_count,
        });
    }
    let rows_after_checkpoint =
        diesel::sql_query("SELECT COUNT(*) AS count FROM data_acquisition_audit WHERE id > ?")
            .bind::<BigInt, _>(checkpoint.audit_id)
            .get_result::<AuditRowCount>(conn)?
            .count;
    if checkpoint.audit_count + rows_after_checkpoint != audit_count {
        return Err(audit_error(format!(
            "BR-159 checkpoint position mismatch: declared={}, after={rows_after_checkpoint}, total={audit_count}",
            checkpoint.audit_count
        )));
    }

    let mut previous = checkpoint.record_hash.clone();
    let mut cursor = Some(checkpoint.audit_id);
    let mut validated = checkpoint.audit_count;
    loop {
        let audits = load_audit_page(conn, cursor, AUDIT_VALIDATION_PAGE_SIZE)?;
        let chain = load_chain_page(conn, cursor, AUDIT_VALIDATION_PAGE_SIZE)?;
        if audits.len() != chain.len() {
            return Err(audit_error("BR-159 checkpoint page length mismatch"));
        }
        if audits.is_empty() {
            break;
        }
        for (audit, evidence) in audits.iter().zip(&chain) {
            validate_audit_pair(audit, evidence, &previous)?;
            previous.clone_from(&evidence.record_hash);
            cursor = Some(audit.id);
            validated += 1;
        }
    }
    if validated != audit_count {
        return Err(audit_error(format!(
            "BR-159 checkpoint validated count mismatch: validated={validated}, total={audit_count}"
        )));
    }
    Ok(CheckpointRow {
        audit_id: cursor.expect("non-empty tail"),
        record_hash: previous,
        audit_count: validated,
    })
}

/// Startup path: trust a previously verified checkpoint, then validate only new rows.
/// `STOCK_ANALYSIS_FULL_AUDIT_VALIDATION=1` forces the original full-chain check.
pub(super) fn validate_data_acquisition_audit_chain_for_startup(
    conn: &mut SqliteConnection,
) -> diesel::QueryResult<String> {
    let force_full = std::env::var("STOCK_ANALYSIS_FULL_AUDIT_VALIDATION")
        .ok()
        .is_some_and(|value| value == "1");
    // Keep both counts, the checkpoint and all pages on the same SQLite snapshot.
    // Do not upgrade this read transaction to a writer after another WAL commit.
    let (old, verified) = conn.transaction::<_, diesel::result::Error, _>(|conn| {
        let old = load_audit_validation_checkpoint(conn)?;
        if let Some(checkpoint) = old.as_ref().filter(|_| !force_full) {
            match validate_audit_chain_from_checkpoint(conn, checkpoint) {
                Ok(tail) => return Ok((old, Some(tail))),
                Err(error) => log::warn!(
                    "BR-159 checkpoint validation failed, falling back to full chain: {error}"
                ),
            }
        }
        let tail = validate_full_snapshot(conn, AUDIT_VALIDATION_PAGE_SIZE, || {})?;
        Ok((old, tail))
    })?;

    // Never re-read the live count or tail here. Concurrent appends belong to
    // the next validation, even when they commit before this write.
    if old != verified {
        if let Some(tail) = &verified {
            write_audit_validation_checkpoint(
                conn,
                tail.audit_id,
                &tail.record_hash,
                tail.audit_count,
            )?;
        } else {
            clear_audit_validation_checkpoint(conn)?;
        }
    }
    Ok(verified.map_or_else(|| AUDIT_CHAIN_GENESIS.to_owned(), |tail| tail.record_hash))
}

pub(super) fn validate_data_acquisition_audit_chain(
    conn: &mut SqliteConnection,
) -> diesel::QueryResult<String> {
    validate_audit_chain_paged(conn, AUDIT_VALIDATION_PAGE_SIZE, || {})
}

fn verify_data_acquisition_receipt_snapshot(
    audits: &[PersistedAcquisitionAudit],
    chain: &[AuditChainRow],
    receipt: &DataAcquisitionAuditReceipt,
    expected: &DataAcquisitionAuditRecord<'_>,
) -> diesel::QueryResult<()> {
    validate_record(expected).map_err(audit_error)?;
    validate_data_acquisition_audit_chain_rows(audits, chain)?;
    let Some((position, audit)) = audits
        .iter()
        .enumerate()
        .find(|(_, audit)| audit.id == receipt.audit_id)
    else {
        return Err(audit_error(format!(
            "BR-159 acquisition receipt references missing audit id {}",
            receipt.audit_id
        )));
    };
    let evidence = chain
        .get(position)
        .ok_or_else(|| audit_error("BR-159 acquisition receipt has no chain row"))?;
    let previous_outcome = audits[..position]
        .iter()
        .rev()
        .find(|candidate| {
            candidate.capability == audit.capability && candidate.provider == audit.provider
        })
        .map(|candidate| candidate.outcome.as_str());
    let expected_retryable = i32::from(expected.retryable);
    let facts_match = audit.capability == expected.capability
        && audit.provider == expected.provider
        && audit.source == expected.source
        && audit.request_hash == expected.request_hash
        && audit.source_at.as_deref() == expected.source_at
        && audit.observed_at == expected.observed_at
        && audit.batch_id.as_deref() == expected.batch_id
        && audit.outcome == expected.outcome
        && audit.request_count == expected.request_count
        && audit.accepted_count == expected.accepted_count
        && audit.rejected_count == expected.rejected_count
        && audit.reason_code == expected.reason_code
        && audit.retryable == expected_retryable;
    let receipt_matches = evidence.acquisition_audit_id == receipt.audit_id
        && evidence.record_hash == receipt.record_hash
        && previous_outcome == receipt.previous_outcome.as_deref()
        && audit.outcome == receipt.current_outcome;
    if !facts_match || !receipt_matches {
        return Err(audit_error(format!(
            "BR-159 acquisition receipt does not bind the expected audit facts at id {}",
            receipt.audit_id
        )));
    }
    Ok(())
}

fn validate_data_acquisition_audit_tail(
    conn: &mut SqliteConnection,
) -> diesel::QueryResult<String> {
    validate_data_acquisition_audit_tail_rows(load_audit_tail(conn)?, load_chain_tail(conn)?)
}

fn validate_data_acquisition_audit_tail_rows(
    audit: Option<PersistedAcquisitionAudit>,
    chain: Option<AuditChainRow>,
) -> diesel::QueryResult<String> {
    match (audit, chain) {
        (None, None) => Ok(AUDIT_CHAIN_GENESIS.to_string()),
        (Some(audit), Some(chain))
            if audit.id == chain.acquisition_audit_id
                && audit.schema_version == AUDIT_SCHEMA_VERSION =>
        {
            let expected = calculate_record_hash(&chain.previous_hash, &audit)?;
            if expected != chain.record_hash {
                return Err(audit_error(format!(
                    "BR-159 acquisition audit tail hash mismatch at audit id {}",
                    audit.id
                )));
            }
            Ok(chain.record_hash)
        }
        (audit, chain) => Err(audit_error(format!(
            "BR-159 acquisition audit tail linkage mismatch: audit_id={:?} chain_id={:?}",
            audit.map(|row| row.id),
            chain.map(|row| row.acquisition_audit_id)
        ))),
    }
}

fn append_chain_row(
    conn: &mut SqliteConnection,
    previous_hash: &str,
    audit: &PersistedAcquisitionAudit,
) -> diesel::QueryResult<String> {
    let record_hash = calculate_record_hash(previous_hash, audit)?;
    let rows = diesel::sql_query(
        "INSERT INTO data_acquisition_audit_chain
         (acquisition_audit_id, previous_hash, record_hash)
         VALUES (?, ?, ?)",
    )
    .bind::<BigInt, _>(audit.id)
    .bind::<Text, _>(previous_hash)
    .bind::<Text, _>(&record_hash)
    .execute(conn)?;
    if rows != 1 {
        return Err(audit_error(format!(
            "BR-159 append acquisition audit hash chain affected {rows} rows"
        )));
    }
    Ok(record_hash)
}

pub(super) fn create_schema(conn: &mut SqliteConnection) -> diesel::QueryResult<()> {
    diesel::sql_query(
        "CREATE TABLE IF NOT EXISTS data_acquisition_audit (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            schema_version INTEGER NOT NULL CHECK(schema_version = 1),
            capability TEXT NOT NULL,
            provider TEXT NOT NULL,
            source TEXT NOT NULL,
            request_hash TEXT NOT NULL CHECK(length(request_hash) = 64),
            source_at TEXT,
            observed_at TEXT NOT NULL,
            batch_id TEXT,
            outcome TEXT NOT NULL CHECK(outcome IN (
                'available', 'verified_empty', 'invalid_request', 'unavailable', 'stale',
                'partial', 'conflict', 'unsupported'
            )),
            request_count INTEGER NOT NULL CHECK(request_count >= 0),
            accepted_count INTEGER NOT NULL CHECK(accepted_count >= 0),
            rejected_count INTEGER NOT NULL CHECK(rejected_count >= 0),
            reason_code TEXT NOT NULL,
            retryable INTEGER NOT NULL CHECK(retryable IN (0, 1)),
            created_at TEXT NOT NULL DEFAULT (
                strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
            )
        )",
    )
    .execute(conn)?;
    diesel::sql_query(
        "CREATE INDEX IF NOT EXISTS idx_data_acquisition_audit_provider
         ON data_acquisition_audit(capability, provider, id)",
    )
    .execute(conn)?;
    diesel::sql_query(
        "CREATE TRIGGER IF NOT EXISTS trg_data_acquisition_audit_no_update
         BEFORE UPDATE ON data_acquisition_audit
         BEGIN SELECT RAISE(ABORT, 'BR-159 acquisition audit is immutable'); END",
    )
    .execute(conn)?;
    diesel::sql_query(
        "CREATE TRIGGER IF NOT EXISTS trg_data_acquisition_audit_no_delete
         BEFORE DELETE ON data_acquisition_audit
         BEGIN SELECT RAISE(ABORT, 'BR-159 acquisition audit retention is at least five years'); END",
    )
    .execute(conn)?;
    diesel::sql_query(
        "CREATE TABLE IF NOT EXISTS data_acquisition_audit_chain (
            acquisition_audit_id INTEGER PRIMARY KEY NOT NULL,
            previous_hash TEXT NOT NULL,
            record_hash TEXT NOT NULL UNIQUE,
            created_at TEXT NOT NULL DEFAULT (
                strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
            ),
            FOREIGN KEY(acquisition_audit_id) REFERENCES data_acquisition_audit(id)
        )",
    )
    .execute(conn)?;
    diesel::sql_query(
        "CREATE TRIGGER IF NOT EXISTS trg_data_acquisition_audit_chain_no_update
         BEFORE UPDATE ON data_acquisition_audit_chain
         BEGIN SELECT RAISE(ABORT, 'BR-159 acquisition audit hash chain is immutable'); END",
    )
    .execute(conn)?;
    diesel::sql_query(
        "CREATE TRIGGER IF NOT EXISTS trg_data_acquisition_audit_chain_no_delete
         BEFORE DELETE ON data_acquisition_audit_chain
         BEGIN SELECT RAISE(ABORT, 'BR-159 acquisition audit hash chain retention is at least five years'); END",
    )
    .execute(conn)?;
    diesel::sql_query(
        "CREATE TABLE IF NOT EXISTS data_acquisition_audit_validation_checkpoint (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            audit_id INTEGER NOT NULL,
            record_hash TEXT NOT NULL,
            audit_count INTEGER NOT NULL,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
        )",
    )
    .execute(conn)?;
    validate_data_acquisition_audit_chain_for_startup(conn).map(|_| ())
}

#[cfg(test)]
pub(crate) fn install_acquisition_schema_for_test(
    connection: &mut SqliteConnection,
) -> diesel::QueryResult<()> {
    create_schema(connection)
}

fn insert_acquisition_audit_query(
    conn: &mut SqliteConnection,
    record: &DataAcquisitionAuditRecord<'_>,
) -> diesel::QueryResult<DataAcquisitionAuditReceipt> {
    validate_record(record).map_err(audit_error)?;
    // `create_schema` performs a complete chain validation at process startup.
    // Append runs inside an IMMEDIATE transaction and validates only the tail,
    // keeping the five-year audit from turning every request into an O(n) scan.
    let previous_hash = validate_data_acquisition_audit_tail(conn)?;
    let previous_outcome = diesel::sql_query(
        "SELECT outcome FROM data_acquisition_audit
         WHERE capability = ? AND provider = ? ORDER BY id DESC LIMIT 1",
    )
    .bind::<Text, _>(record.capability)
    .bind::<Text, _>(record.provider)
    .get_result::<PreviousOutcomeRow>(conn)
    .optional()?
    .map(|row| row.outcome);

    let rows = diesel::sql_query(
        "INSERT INTO data_acquisition_audit (
            schema_version, capability, provider, source, request_hash, source_at,
            observed_at, batch_id, outcome, request_count, accepted_count,
            rejected_count, reason_code, retryable
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind::<Integer, _>(AUDIT_SCHEMA_VERSION)
    .bind::<Text, _>(record.capability)
    .bind::<Text, _>(record.provider)
    .bind::<Text, _>(record.source)
    .bind::<Text, _>(record.request_hash)
    .bind::<Nullable<Text>, _>(record.source_at)
    .bind::<Text, _>(record.observed_at)
    .bind::<Nullable<Text>, _>(record.batch_id)
    .bind::<Text, _>(record.outcome)
    .bind::<BigInt, _>(record.request_count)
    .bind::<BigInt, _>(record.accepted_count)
    .bind::<BigInt, _>(record.rejected_count)
    .bind::<Text, _>(record.reason_code)
    .bind::<Integer, _>(i32::from(record.retryable))
    .execute(conn)?;
    if rows != 1 {
        return Err(audit_error(format!(
            "BR-159 insert acquisition audit affected {rows} rows"
        )));
    }
    let audit = diesel::sql_query(
        "SELECT id, schema_version, capability, provider, source, request_hash,
                source_at, observed_at, batch_id, outcome, request_count,
                accepted_count, rejected_count, reason_code, retryable, created_at
         FROM data_acquisition_audit WHERE id = last_insert_rowid()",
    )
    .get_result::<PersistedAcquisitionAudit>(conn)?;
    let record_hash = append_chain_row(conn, &previous_hash, &audit)?;
    Ok(DataAcquisitionAuditReceipt {
        audit_id: audit.id,
        record_hash,
        previous_outcome,
        current_outcome: audit.outcome,
    })
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("acquisition audit append failed during {operation}")]
pub(crate) struct AcquisitionAuditAppendError {
    operation: &'static str,
}

impl AcquisitionAuditAppendError {
    fn at(operation: &'static str) -> Self {
        Self { operation }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn operation(&self) -> &'static str {
        self.operation
    }
}

/// Append BR-159 audit and chain rows through a caller-owned transaction.
///
/// Before calling, the owner must verify the existing schema and complete
/// history chain, then hold an IMMEDIATE transaction. On any error the owner
/// must roll back its entire business transaction: a chain-row failure can
/// leave an uncommitted audit row in that transaction. A returned receipt is
/// only a candidate, not proof of commit, until the owner commits. This function
/// does not open a connection, change pragmas, or end the transaction.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn append_acquisition_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    record: &DataAcquisitionAuditRecord<'_>,
) -> Result<DataAcquisitionAuditReceipt, AcquisitionAuditAppendError> {
    validate_record(record).map_err(|_| AcquisitionAuditAppendError::at("record validation"))?;

    let audit_tail = transaction
        .query_row(
            "SELECT id, schema_version, capability, provider, source, request_hash,
                    source_at, observed_at, batch_id, outcome, request_count,
                    accepted_count, rejected_count, reason_code, retryable, created_at
             FROM data_acquisition_audit ORDER BY id DESC LIMIT 1",
            [],
            persisted_acquisition_audit_from_row,
        )
        .optional()
        .map_err(|_| AcquisitionAuditAppendError::at("audit tail read"))?;
    let chain_tail = transaction
        .query_row(
            "SELECT acquisition_audit_id, previous_hash, record_hash
             FROM data_acquisition_audit_chain ORDER BY acquisition_audit_id DESC LIMIT 1",
            [],
            audit_chain_row_from_row,
        )
        .optional()
        .map_err(|_| AcquisitionAuditAppendError::at("chain tail read"))?;
    let previous_hash = validate_data_acquisition_audit_tail_rows(audit_tail, chain_tail)
        .map_err(|_| AcquisitionAuditAppendError::at("tail validation"))?;

    let previous_outcome = transaction
        .query_row(
            "SELECT outcome FROM data_acquisition_audit
             WHERE capability = ?1 AND provider = ?2 ORDER BY id DESC LIMIT 1",
            rusqlite::params![record.capability, record.provider],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| AcquisitionAuditAppendError::at("provider state read"))?;

    let rows = transaction
        .execute(
            "INSERT INTO data_acquisition_audit (
                schema_version, capability, provider, source, request_hash, source_at,
                observed_at, batch_id, outcome, request_count, accepted_count,
                rejected_count, reason_code, retryable
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            rusqlite::params![
                AUDIT_SCHEMA_VERSION,
                record.capability,
                record.provider,
                record.source,
                record.request_hash,
                record.source_at,
                record.observed_at,
                record.batch_id,
                record.outcome,
                record.request_count,
                record.accepted_count,
                record.rejected_count,
                record.reason_code,
                i32::from(record.retryable),
            ],
        )
        .map_err(|_| AcquisitionAuditAppendError::at("audit row insert"))?;
    if rows != 1 {
        return Err(AcquisitionAuditAppendError::at("audit row insert"));
    }

    let audit_id = transaction.last_insert_rowid();
    let audit = transaction
        .query_row(
            "SELECT id, schema_version, capability, provider, source, request_hash,
                    source_at, observed_at, batch_id, outcome, request_count,
                    accepted_count, rejected_count, reason_code, retryable, created_at
             FROM data_acquisition_audit WHERE id = ?1",
            [audit_id],
            persisted_acquisition_audit_from_row,
        )
        .map_err(|_| AcquisitionAuditAppendError::at("inserted audit read"))?;
    let record_hash = calculate_record_hash(&previous_hash, &audit)
        .map_err(|_| AcquisitionAuditAppendError::at("record hash"))?;
    let rows = transaction
        .execute(
            "INSERT INTO data_acquisition_audit_chain
             (acquisition_audit_id, previous_hash, record_hash)
             VALUES (?1, ?2, ?3)",
            rusqlite::params![audit.id, &previous_hash, &record_hash],
        )
        .map_err(|_| AcquisitionAuditAppendError::at("chain row insert"))?;
    if rows != 1 {
        return Err(AcquisitionAuditAppendError::at("chain row insert"));
    }

    Ok(DataAcquisitionAuditReceipt {
        audit_id: audit.id,
        record_hash,
        previous_outcome,
        current_outcome: audit.outcome,
    })
}

/// BR-159 审计写：单独收紧 busy_timeout，避免写锁等待把 L2/主循环拖到 15:40。
/// 事务边界仍由 immediate_transaction 保证；测试可注入独立连接验证 5s 上限。
fn record_data_acquisition_on(
    conn: &mut SqliteConnection,
    record: &DataAcquisitionAuditRecord<'_>,
) -> Result<DataAcquisitionAuditReceipt, String> {
    diesel::sql_query("PRAGMA busy_timeout = 5000")
        .execute(&mut *conn)
        .map_err(|error| format!("BR-159 acquisition audit busy_timeout: {error}"))?;
    conn.immediate_transaction::<_, diesel::result::Error, _>(|conn| {
        insert_acquisition_audit_query(conn, record)
    })
    .map_err(|error| format!("BR-159 acquisition audit append: {error}"))
}

impl DatabaseManager {
    pub fn record_data_acquisition(
        &self,
        record: &DataAcquisitionAuditRecord<'_>,
    ) -> Result<DataAcquisitionAuditReceipt, String> {
        let mut conn = self
            .get_conn()
            .map_err(|error| format!("BR-159 acquisition audit DB connection: {error}"))?;
        record_data_acquisition_on(&mut conn, record)
    }

    /// Verify a remotely supplied receipt against the immutable local BR-159
    /// audit and hash-chain rows without creating or changing audit state.
    pub(crate) fn verify_data_acquisition_receipt(
        &self,
        receipt: &DataAcquisitionAuditReceipt,
        expected: &DataAcquisitionAuditRecord<'_>,
    ) -> Result<(), String> {
        let mut conn = self
            .get_conn()
            .map_err(|error| format!("BR-159 acquisition receipt DB connection: {error}"))?;
        conn.transaction::<_, diesel::result::Error, _>(|conn| {
            let audits = load_audit_rows(conn)?;
            let chain = load_chain_rows(conn)?;
            verify_data_acquisition_receipt_snapshot(&audits, &chain, receipt, expected)
        })
        .map_err(|error| format!("BR-159 acquisition receipt verification: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod paging_tests {
        include!("data_acquisition_audit_paging_tests.rs");
    }

    mod performance_tests {
        include!("data_acquisition_audit_performance_tests.rs");
    }

    mod transaction_tests {
        include!("data_acquisition_audit_transaction_tests.rs");
    }

    #[derive(Debug, QueryableByName)]
    struct CountRow {
        #[diesel(sql_type = BigInt)]
        count: i64,
    }

    fn audit_directory_bytes(
        root: &std::path::Path,
    ) -> std::collections::BTreeMap<std::ffi::OsString, Vec<u8>> {
        std::fs::read_dir(root)
            .expect("TEST_CODE directory")
            .map(|entry| {
                let entry = entry.expect("TEST_CODE file entry");
                (
                    entry.file_name(),
                    std::fs::read(entry.path()).expect("TEST_CODE bytes"),
                )
            })
            .collect()
    }

    fn connection() -> SqliteConnection {
        let mut conn = SqliteConnection::establish(":memory:").expect("in-memory sqlite");
        create_schema(&mut conn).expect("acquisition audit schema");
        conn
    }

    fn record<'a>(outcome: &'a str, batch_id: Option<&'a str>) -> DataAcquisitionAuditRecord<'a> {
        DataAcquisitionAuditRecord {
            capability: "TEST_CODE_A01",
            provider: "TEST_CODE_TDX",
            source: "TEST_CODE_tdx-smart",
            request_hash: "a2b2c2d2e2f2a2b2c2d2e2f2a2b2c2d2e2f2a2b2c2d2e2f2a2b2c2d2e2f2a2b2",
            source_at: Some("2099-01-02"),
            observed_at: "2099-01-02T10:00:00+08:00",
            batch_id,
            outcome,
            request_count: 1,
            accepted_count: i64::from(outcome == "available"),
            rejected_count: 0,
            reason_code: "TEST_CODE_ok",
            retryable: false,
        }
    }

    fn read_with_rusqlite(
        database: &std::path::Path,
        receipt: &DataAcquisitionAuditReceipt,
    ) -> VerifiedAcquisitionAudit {
        let mut reader = rusqlite::Connection::open_with_flags(
            database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("TEST_CODE explicit readonly connection");
        reader
            .execute_batch("PRAGMA query_only=ON;")
            .expect("TEST_CODE query-only connection");
        let transaction = reader
            .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
            .expect("TEST_CODE begin caller-owned deferred transaction");
        assert!(!transaction.is_autocommit());
        let verified = read_acquisition_in_transaction(&transaction, receipt)
            .expect("TEST_CODE read acquisition through caller transaction");
        assert!(!transaction.is_autocommit());
        transaction
            .rollback()
            .expect("TEST_CODE caller ends deferred transaction");
        assert!(reader.is_autocommit());
        verified
    }

    fn assert_record_matches(
        actual: DataAcquisitionAuditRecord<'_>,
        expected: &DataAcquisitionAuditRecord<'_>,
    ) {
        assert_eq!(actual.capability, expected.capability);
        assert_eq!(actual.provider, expected.provider);
        assert_eq!(actual.source, expected.source);
        assert_eq!(actual.request_hash, expected.request_hash);
        assert_eq!(actual.source_at, expected.source_at);
        assert_eq!(actual.observed_at, expected.observed_at);
        assert_eq!(actual.batch_id, expected.batch_id);
        assert_eq!(actual.outcome, expected.outcome);
        assert_eq!(actual.request_count, expected.request_count);
        assert_eq!(actual.accepted_count, expected.accepted_count);
        assert_eq!(actual.rejected_count, expected.rejected_count);
        assert_eq!(actual.reason_code, expected.reason_code);
        assert_eq!(actual.retryable, expected.retryable);
    }

    fn assert_persisted_audits_match(
        actual: &PersistedAcquisitionAudit,
        expected: &PersistedAcquisitionAudit,
    ) {
        assert_eq!(actual.id, expected.id);
        assert_eq!(actual.schema_version, expected.schema_version);
        assert_eq!(actual.capability, expected.capability);
        assert_eq!(actual.provider, expected.provider);
        assert_eq!(actual.source, expected.source);
        assert_eq!(actual.request_hash, expected.request_hash);
        assert_eq!(actual.source_at, expected.source_at);
        assert_eq!(actual.observed_at, expected.observed_at);
        assert_eq!(actual.batch_id, expected.batch_id);
        assert_eq!(actual.outcome, expected.outcome);
        assert_eq!(actual.request_count, expected.request_count);
        assert_eq!(actual.accepted_count, expected.accepted_count);
        assert_eq!(actual.rejected_count, expected.rejected_count);
        assert_eq!(actual.reason_code, expected.reason_code);
        assert_eq!(actual.retryable, expected.retryable);
        assert_eq!(actual.created_at, expected.created_at);
    }

    fn assert_closed_read_error(error: AcquisitionAuditReadError) {
        assert_eq!(error, AcquisitionAuditReadError);
        assert_eq!(
            error.to_string(),
            "acquisition audit facts could not be verified"
        );
        assert!(!format!("{error:?}").contains("TEST_CODE_SECRET"));
    }

    fn create_loose_acquisition_tables(connection: &rusqlite::Connection) {
        connection
            .execute_batch(
                "CREATE TABLE data_acquisition_audit (
                    id, schema_version, capability, provider, source, request_hash,
                    source_at, observed_at, batch_id, outcome, request_count,
                    accepted_count, rejected_count, reason_code, retryable, created_at
                );
                CREATE TABLE data_acquisition_audit_chain (
                    acquisition_audit_id, previous_hash, record_hash
                );",
            )
            .expect("TEST_CODE create loose acquisition tables");
    }

    fn insert_loose_acquisition_fixture(
        connection: &rusqlite::Connection,
    ) -> DataAcquisitionAuditReceipt {
        let receipt = DataAcquisitionAuditReceipt {
            audit_id: 1,
            record_hash: "a".repeat(64),
            previous_outcome: None,
            current_outcome: "verified_empty".into(),
        };
        connection
            .execute(
                "INSERT INTO data_acquisition_audit (
                    id, schema_version, capability, provider, source, request_hash,
                    source_at, observed_at, batch_id, outcome, request_count,
                    accepted_count, rejected_count, reason_code, retryable, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                           ?12, ?13, ?14, ?15, ?16)",
                rusqlite::params![
                    1_i64,
                    1_i32,
                    "TEST_CODE_capability",
                    "TEST_CODE_provider",
                    "TEST_CODE_source",
                    "a".repeat(64),
                    Option::<String>::None,
                    "2099-01-02T10:00:00+08:00",
                    "TEST_CODE_batch",
                    "verified_empty",
                    1_i64,
                    0_i64,
                    0_i64,
                    "TEST_CODE_reason",
                    0_i32,
                    "2099-01-02T02:00:00.000Z",
                ],
            )
            .expect("TEST_CODE insert loose acquisition row");
        connection
            .execute(
                "INSERT INTO data_acquisition_audit_chain (
                    acquisition_audit_id, previous_hash, record_hash
                 ) VALUES (?1, ?2, ?3)",
                rusqlite::params![receipt.audit_id, AUDIT_CHAIN_GENESIS, &receipt.record_hash],
            )
            .expect("TEST_CODE insert loose chain row");
        receipt
    }

    #[test]
    fn w15_acquisition_reader_reopens_verified_empty_facts_without_writes() {
        let root = tempfile::tempdir().expect("TEST_CODE audit root");
        let database = root
            .path()
            .canonicalize()
            .expect("TEST_CODE canonical root")
            .join("acquisition.sqlite3");
        let path = database.to_str().expect("TEST_CODE UTF-8 fixture path");
        let mut expected = record("verified_empty", Some("TEST_CODE_SECRET_batch"));
        expected.source = "TEST_CODE_SECRET_source";
        let receipt = {
            let mut writer = SqliteConnection::establish(path).expect("TEST_CODE fixture writer");
            create_schema(&mut writer).expect("TEST_CODE fixture schema");
            writer
                .immediate_transaction::<_, diesel::result::Error, _>(|conn| {
                    insert_acquisition_audit_query(conn, &expected)
                })
                .expect("TEST_CODE append fixture")
        };
        let before = audit_directory_bytes(root.path());
        let verified = {
            let mut reader = SqliteConnection::establish(&format!("file:{path}?mode=ro"))
                .expect("TEST_CODE explicit readonly connection");
            diesel::sql_query("PRAGMA query_only=ON")
                .execute(&mut reader)
                .expect("TEST_CODE query-only connection");
            read_verified_acquisition_audit(&mut reader, &receipt)
                .expect("TEST_CODE query original audited facts")
        };
        assert_eq!(verified.receipt(), &receipt);
        let actual = verified.record();
        assert_eq!(actual.capability, expected.capability);
        assert_eq!(actual.provider, expected.provider);
        assert_eq!(actual.source, expected.source);
        assert_eq!(actual.request_hash, expected.request_hash);
        assert_eq!(actual.source_at, expected.source_at);
        assert_eq!(actual.observed_at, expected.observed_at);
        assert_eq!(actual.batch_id, expected.batch_id);
        assert_eq!(actual.outcome, "verified_empty");
        assert_eq!(actual.request_count, 1);
        assert_eq!(actual.accepted_count, 0);
        assert_eq!(actual.rejected_count, 0);
        assert_eq!(actual.reason_code, expected.reason_code);
        assert!(!actual.retryable);
        assert!(!format!("{verified:?}").contains("TEST_CODE_SECRET"));
        assert_eq!(audit_directory_bytes(root.path()), before);
    }

    #[test]
    fn w15_rusqlite_transaction_reader_reopens_verified_empty_facts_without_writes() {
        let root = tempfile::tempdir().expect("TEST_CODE audit root");
        let database = root
            .path()
            .canonicalize()
            .expect("TEST_CODE canonical root")
            .join("acquisition.sqlite3");
        let path = database.to_str().expect("TEST_CODE UTF-8 fixture path");
        let mut expected = record("verified_empty", Some("TEST_CODE_SECRET_batch"));
        expected.source = "TEST_CODE_SECRET_source";
        let (receipt, expected_audit) = {
            let mut writer = SqliteConnection::establish(path).expect("TEST_CODE fixture writer");
            create_schema(&mut writer).expect("TEST_CODE fixture schema");
            let receipt = writer
                .immediate_transaction::<_, diesel::result::Error, _>(|conn| {
                    insert_acquisition_audit_query(conn, &expected)
                })
                .expect("TEST_CODE append fixture");
            let expected_audit = load_audit_rows(&mut writer)
                .expect("TEST_CODE load Diesel fixture")
                .pop()
                .expect("TEST_CODE inserted audit");
            (receipt, expected_audit)
        };
        let before = audit_directory_bytes(root.path());
        let verified = {
            let mut reader = rusqlite::Connection::open_with_flags(
                &database,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .expect("TEST_CODE explicit readonly connection");
            reader
                .execute_batch("PRAGMA query_only=ON;")
                .expect("TEST_CODE query-only connection");
            assert_eq!(
                reader
                    .query_row("PRAGMA query_only", [], |row| row.get::<_, i64>(0))
                    .expect("TEST_CODE verify query-only connection"),
                1
            );
            let transaction = reader
                .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
                .expect("TEST_CODE begin caller-owned deferred transaction");
            assert!(!transaction.is_autocommit());
            let verified = read_acquisition_in_transaction(&transaction, &receipt)
                .expect("TEST_CODE query original audited facts");
            assert!(!transaction.is_autocommit());
            transaction
                .rollback()
                .expect("TEST_CODE caller ends deferred transaction");
            assert!(reader.is_autocommit());
            verified
        };
        assert_eq!(verified.receipt(), &receipt);
        assert_persisted_audits_match(&verified.audit, &expected_audit);
        assert!(!format!("{verified:?}").contains("TEST_CODE_SECRET"));
        assert_eq!(audit_directory_bytes(root.path()), before);
    }

    #[test]
    fn w15_rusqlite_and_diesel_readers_preserve_all_outcomes_and_raw_facts() {
        let root = tempfile::tempdir().expect("TEST_CODE outcome root");
        let database = root
            .path()
            .canonicalize()
            .expect("TEST_CODE canonical root")
            .join("acquisition.sqlite3");
        let path = database.to_str().expect("TEST_CODE UTF-8 fixture path");
        let mut writer = SqliteConnection::establish(path).expect("TEST_CODE fixture writer");
        create_schema(&mut writer).expect("TEST_CODE fixture schema");

        for (index, outcome) in [
            "available",
            "verified_empty",
            "invalid_request",
            "unavailable",
            "stale",
            "partial",
            "conflict",
            "unsupported",
        ]
        .into_iter()
        .enumerate()
        {
            let has_required_batch = matches!(outcome, "available" | "verified_empty");
            let mut expected = record(
                outcome,
                (has_required_batch || index % 3 == 0).then_some("TEST_CODE_verified_batch"),
            );
            expected.source_at = (index % 2 == 0).then_some("2099-01-02");
            expected.request_count = index as i64 + 10;
            expected.accepted_count = index as i64;
            expected.rejected_count = index as i64 + 20;
            expected.retryable = index % 2 == 1;
            let receipt = writer
                .immediate_transaction::<_, diesel::result::Error, _>(|conn| {
                    insert_acquisition_audit_query(conn, &expected)
                })
                .expect("TEST_CODE append outcome");

            let diesel = read_verified_acquisition_audit(&mut writer, &receipt)
                .expect("TEST_CODE Diesel reader preserves outcome");
            let sqlite = read_with_rusqlite(&database, &receipt);
            assert_eq!(diesel.receipt(), &receipt);
            assert_eq!(sqlite.receipt(), &receipt);
            assert_record_matches(diesel.record(), &expected);
            assert_record_matches(sqlite.record(), &expected);
            assert_persisted_audits_match(&sqlite.audit, &diesel.audit);
        }
    }

    #[test]
    fn w15_rusqlite_reader_rejects_every_receipt_field_drift_and_leaves_transaction_open() {
        let root = tempfile::tempdir().expect("TEST_CODE receipt root");
        let database = root
            .path()
            .canonicalize()
            .expect("TEST_CODE canonical root")
            .join("acquisition.sqlite3");
        let path = database.to_str().expect("TEST_CODE UTF-8 fixture path");
        let receipt = {
            let mut writer = SqliteConnection::establish(path).expect("TEST_CODE fixture writer");
            create_schema(&mut writer).expect("TEST_CODE fixture schema");
            writer
                .immediate_transaction::<_, diesel::result::Error, _>(|conn| {
                    insert_acquisition_audit_query(
                        conn,
                        &record("verified_empty", Some("TEST_CODE_batch")),
                    )
                })
                .expect("TEST_CODE append fixture")
        };
        let mut reader = rusqlite::Connection::open_with_flags(
            &database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("TEST_CODE readonly connection");
        reader
            .execute_batch("PRAGMA query_only=ON;")
            .expect("TEST_CODE query-only connection");
        let transaction = reader
            .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
            .expect("TEST_CODE begin caller-owned transaction");
        for field in ["id", "hash", "previous", "current"] {
            let mut altered = receipt.clone();
            match field {
                "id" => altered.audit_id += 100,
                "hash" => altered.record_hash = "TEST_CODE_SECRET_hash".into(),
                "previous" => altered.previous_outcome = Some("TEST_CODE_SECRET_previous".into()),
                "current" => altered.current_outcome = "TEST_CODE_SECRET_current".into(),
                _ => unreachable!("TEST_CODE fixed cases"),
            }
            let error = read_acquisition_in_transaction(&transaction, &altered)
                .expect_err("TEST_CODE receipt drift cannot certify facts");
            assert_closed_read_error(error);
            assert!(!transaction.is_autocommit());
        }
        assert_eq!(
            read_acquisition_in_transaction(&transaction, &receipt)
                .expect("TEST_CODE transaction remains usable")
                .receipt(),
            &receipt
        );
        assert!(!transaction.is_autocommit());
        transaction
            .rollback()
            .expect("TEST_CODE caller ends failed-read transaction");
        assert!(reader.is_autocommit());
    }

    #[test]
    fn w15_rusqlite_reader_rejects_invalid_sqlite_type_for_every_projected_field() {
        for (table, column) in [
            ("data_acquisition_audit", "id"),
            ("data_acquisition_audit", "schema_version"),
            ("data_acquisition_audit", "capability"),
            ("data_acquisition_audit", "provider"),
            ("data_acquisition_audit", "source"),
            ("data_acquisition_audit", "request_hash"),
            ("data_acquisition_audit", "source_at"),
            ("data_acquisition_audit", "observed_at"),
            ("data_acquisition_audit", "batch_id"),
            ("data_acquisition_audit", "outcome"),
            ("data_acquisition_audit", "request_count"),
            ("data_acquisition_audit", "accepted_count"),
            ("data_acquisition_audit", "rejected_count"),
            ("data_acquisition_audit", "reason_code"),
            ("data_acquisition_audit", "retryable"),
            ("data_acquisition_audit", "created_at"),
            ("data_acquisition_audit_chain", "acquisition_audit_id"),
            ("data_acquisition_audit_chain", "previous_hash"),
            ("data_acquisition_audit_chain", "record_hash"),
        ] {
            let mut connection =
                rusqlite::Connection::open_in_memory().expect("TEST_CODE in-memory sqlite");
            create_loose_acquisition_tables(&connection);
            let receipt = insert_loose_acquisition_fixture(&connection);
            connection
                .execute(
                    &format!("UPDATE {table} SET {column}=?1"),
                    rusqlite::params![vec![0_u8, 159_u8]],
                )
                .expect("TEST_CODE replace projected field with BLOB");
            connection
                .execute_batch("PRAGMA query_only=ON;")
                .expect("TEST_CODE query-only malformed fixture");
            let transaction = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
                .expect("TEST_CODE caller-owned malformed transaction");
            assert_closed_read_error(
                read_acquisition_in_transaction(&transaction, &receipt)
                    .expect_err("TEST_CODE invalid projected type cannot verify"),
            );
            assert!(!transaction.is_autocommit(), "TEST_CODE {table}.{column}");
            transaction
                .rollback()
                .expect("TEST_CODE caller ends malformed transaction");
            assert!(connection.is_autocommit());
        }
    }

    #[test]
    fn w15_rusqlite_reader_rejects_each_missing_required_table_without_ending_transaction() {
        let receipt = DataAcquisitionAuditReceipt {
            audit_id: 1,
            record_hash: "a".repeat(64),
            previous_outcome: None,
            current_outcome: "verified_empty".into(),
        };
        for table in ["data_acquisition_audit", "data_acquisition_audit_chain"] {
            let mut connection =
                rusqlite::Connection::open_in_memory().expect("TEST_CODE in-memory sqlite");
            create_loose_acquisition_tables(&connection);
            connection
                .execute_batch(&format!("DROP TABLE {table}; PRAGMA query_only=ON;"))
                .expect("TEST_CODE remove required table");
            let transaction = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
                .expect("TEST_CODE caller-owned missing-table transaction");
            assert_closed_read_error(
                read_acquisition_in_transaction(&transaction, &receipt)
                    .expect_err("TEST_CODE missing table cannot verify"),
            );
            assert!(!transaction.is_autocommit(), "TEST_CODE missing {table}");
            transaction
                .rollback()
                .expect("TEST_CODE caller ends missing-table transaction");
            assert!(connection.is_autocommit());
        }
    }

    #[test]
    fn w15_acquisition_reader_preserves_all_raw_outcomes_and_exact_receipts() {
        let mut conn = connection();
        for outcome in [
            "available",
            "verified_empty",
            "invalid_request",
            "unavailable",
            "stale",
            "partial",
            "conflict",
            "unsupported",
        ] {
            let has_batch = matches!(outcome, "available" | "verified_empty");
            let mut expected = record(outcome, has_batch.then_some("TEST_CODE_verified_batch"));
            expected.retryable = !has_batch;
            let receipt = conn
                .immediate_transaction::<_, diesel::result::Error, _>(|conn| {
                    insert_acquisition_audit_query(conn, &expected)
                })
                .expect("TEST_CODE append outcome");
            let verified = read_verified_acquisition_audit(&mut conn, &receipt)
                .expect("TEST_CODE preserve original outcome");
            let actual = verified.record();
            assert_eq!(verified.receipt(), &receipt);
            assert_eq!(actual.outcome, outcome);
            assert_eq!(actual.batch_id, expected.batch_id);
            assert_eq!(actual.accepted_count, i64::from(outcome == "available"));
            assert_eq!(actual.retryable, !has_batch);
        }
    }

    #[test]
    fn w15_acquisition_reader_rejects_every_receipt_field_drift_with_closed_errors() {
        let mut conn = connection();
        let first = conn
            .immediate_transaction::<_, diesel::result::Error, _>(|conn| {
                insert_acquisition_audit_query(conn, &record("available", Some("TEST_CODE_first")))
            })
            .expect("TEST_CODE first receipt");
        let receipt = conn
            .immediate_transaction::<_, diesel::result::Error, _>(|conn| {
                insert_acquisition_audit_query(conn, &record("unavailable", None))
            })
            .expect("TEST_CODE second receipt");
        for field in ["id", "hash", "previous", "current"] {
            let mut altered = receipt.clone();
            match field {
                "id" => altered.audit_id += 100,
                "hash" => altered.record_hash = "a".repeat(64),
                "previous" => altered.previous_outcome = Some("TEST_CODE_SECRET_previous".into()),
                "current" => altered.current_outcome = "TEST_CODE_SECRET_current".into(),
                _ => unreachable!("TEST_CODE fixed cases"),
            }
            let error = read_verified_acquisition_audit(&mut conn, &altered)
                .expect_err("TEST_CODE receipt drift cannot certify facts");
            assert_eq!(error, AcquisitionAuditReadError);
            assert_eq!(
                error.to_string(),
                "acquisition audit facts could not be verified"
            );
            assert!(!format!("{error:?}").contains("TEST_CODE_SECRET"));
        }
        assert_eq!(
            read_verified_acquisition_audit(&mut conn, &receipt)
                .expect("TEST_CODE current receipt remains valid")
                .receipt(),
            &receipt
        );
        assert_eq!(
            read_verified_acquisition_audit(&mut conn, &first)
                .expect("TEST_CODE historical receipt remains valid")
                .record()
                .outcome,
            "available"
        );
        let mut missing_schema =
            SqliteConnection::establish(":memory:").expect("TEST_CODE empty db");
        diesel::sql_query("PRAGMA query_only=ON")
            .execute(&mut missing_schema)
            .expect("TEST_CODE query only");
        assert_eq!(
            read_verified_acquisition_audit(&mut missing_schema, &receipt)
                .expect_err("TEST_CODE cannot initialize missing schema"),
            AcquisitionAuditReadError
        );
    }

    #[test]
    fn w15_acquisition_reader_rejects_middle_audit_or_chain_damage_without_repair() {
        #[derive(QueryableByName)]
        struct TriggerDefinition {
            #[diesel(sql_type = Text)]
            sql: String,
        }
        for damage in ["audit", "chain"] {
            let root = tempfile::tempdir().expect("TEST_CODE corruption root");
            let database = root
                .path()
                .canonicalize()
                .expect("TEST_CODE canonical root")
                .join("acquisition.sqlite3");
            let path = database.to_str().expect("TEST_CODE fixture path");
            let receipts = {
                let mut conn = SqliteConnection::establish(path).expect("TEST_CODE fixture writer");
                create_schema(&mut conn).expect("TEST_CODE schema");
                let mut receipts = Vec::new();
                for outcome in ["available", "unavailable", "verified_empty"] {
                    receipts.push(
                        conn.immediate_transaction::<_, diesel::result::Error, _>(|conn| {
                            insert_acquisition_audit_query(
                                conn,
                                &record(outcome, Some("TEST_CODE_batch")),
                            )
                        })
                        .expect("TEST_CODE append history"),
                    );
                }
                let (trigger_name, drop_sql, tamper_sql) = if damage == "audit" {
                    ("trg_data_acquisition_audit_no_update",
                     "DROP TRIGGER trg_data_acquisition_audit_no_update",
                     "UPDATE data_acquisition_audit SET source='TEST_CODE_SECRET_damage' WHERE id=?")
                } else {
                    ("trg_data_acquisition_audit_chain_no_update",
                     "DROP TRIGGER trg_data_acquisition_audit_chain_no_update",
                     "UPDATE data_acquisition_audit_chain SET previous_hash='TEST_CODE_SECRET_damage' WHERE acquisition_audit_id=?")
                };
                let original = diesel::sql_query(
                    "SELECT sql FROM sqlite_master WHERE type='trigger' AND name=?",
                )
                .bind::<Text, _>(trigger_name)
                .get_result::<TriggerDefinition>(&mut conn)
                .expect("TEST_CODE save immutable trigger");
                diesel::sql_query(drop_sql)
                    .execute(&mut conn)
                    .expect("TEST_CODE drop selected trigger");
                assert_eq!(
                    diesel::sql_query(tamper_sql)
                        .bind::<BigInt, _>(receipts[1].audit_id)
                        .execute(&mut conn)
                        .expect("TEST_CODE damage middle history"),
                    1
                );
                diesel::sql_query(original.sql)
                    .execute(&mut conn)
                    .expect("TEST_CODE restore original trigger");
                receipts
            };
            let damaged = audit_directory_bytes(root.path());
            {
                let mut conn = SqliteConnection::establish(&format!("file:{path}?mode=ro"))
                    .expect("TEST_CODE readonly connection");
                diesel::sql_query("PRAGMA query_only=ON")
                    .execute(&mut conn)
                    .expect("TEST_CODE query only");
                for receipt in &receipts {
                    assert_eq!(
                        read_verified_acquisition_audit(&mut conn, receipt).expect_err(
                            "TEST_CODE complete chain damage rejects even old receipts"
                        ),
                        AcquisitionAuditReadError
                    );
                }
            }
            {
                let mut conn = rusqlite::Connection::open_with_flags(
                    &database,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .expect("TEST_CODE rusqlite readonly connection");
                conn.execute_batch("PRAGMA query_only=ON;")
                    .expect("TEST_CODE rusqlite query only");
                let transaction = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
                    .expect("TEST_CODE caller-owned damaged transaction");
                for receipt in &receipts {
                    assert_closed_read_error(
                        read_acquisition_in_transaction(&transaction, receipt).expect_err(
                            "TEST_CODE rusqlite complete chain damage rejects every receipt",
                        ),
                    );
                    assert!(!transaction.is_autocommit());
                }
                transaction
                    .rollback()
                    .expect("TEST_CODE caller ends damaged transaction");
                assert!(conn.is_autocommit());
            }
            assert_eq!(audit_directory_bytes(root.path()), damaged);
        }
    }

    #[test]
    fn br159_append_is_atomic_and_provider_transitions_are_explicit() {
        let mut conn = connection();
        let first = conn
            .immediate_transaction::<_, diesel::result::Error, _>(|conn| {
                insert_acquisition_audit_query(
                    conn,
                    &record("available", Some("TEST_CODE_batch_1")),
                )
            })
            .expect("first append");
        assert!(!first.provider_state_changed());
        let second = conn
            .immediate_transaction::<_, diesel::result::Error, _>(|conn| {
                insert_acquisition_audit_query(conn, &record("unavailable", None))
            })
            .expect("second append");
        assert!(second.provider_state_changed());
        assert_eq!(second.previous_outcome.as_deref(), Some("available"));
        assert_eq!(second.current_outcome, "unavailable");
        validate_data_acquisition_audit_chain(&mut conn).expect("valid chain");
    }

    #[test]
    fn br159_invalid_success_without_batch_id_writes_nothing() {
        let mut conn = connection();
        conn.immediate_transaction::<_, diesel::result::Error, _>(|conn| {
            insert_acquisition_audit_query(conn, &record("available", None))
        })
        .expect_err("missing success batch ID");
        for table in ["data_acquisition_audit", "data_acquisition_audit_chain"] {
            let row = diesel::sql_query(format!("SELECT COUNT(*) AS count FROM {table}"))
                .get_result::<CountRow>(&mut conn)
                .expect("count rows");
            assert_eq!(row.count, 0);
        }
    }

    #[test]
    fn br159_hash_chain_detects_tampering() {
        let mut conn = connection();
        conn.immediate_transaction::<_, diesel::result::Error, _>(|conn| {
            insert_acquisition_audit_query(conn, &record("available", Some("TEST_CODE_batch_1")))
        })
        .expect("append");
        diesel::sql_query("DROP TRIGGER trg_data_acquisition_audit_chain_no_update")
            .execute(&mut conn)
            .expect("test-only tamper setup");
        diesel::sql_query(
            "UPDATE data_acquisition_audit_chain
             SET record_hash = 'TEST_CODE_tampered'",
        )
        .execute(&mut conn)
        .expect("test-only tamper");
        validate_data_acquisition_audit_chain(&mut conn).expect_err("tamper must fail");
    }

    #[test]
    fn br159_tampered_tail_blocks_the_next_append() {
        let mut conn = connection();
        conn.immediate_transaction::<_, diesel::result::Error, _>(|conn| {
            insert_acquisition_audit_query(conn, &record("available", Some("TEST_CODE_batch_1")))
        })
        .expect("append");
        diesel::sql_query("DROP TRIGGER trg_data_acquisition_audit_chain_no_update")
            .execute(&mut conn)
            .expect("test-only tamper setup");
        diesel::sql_query(
            "UPDATE data_acquisition_audit_chain
             SET previous_hash = 'TEST_CODE_wrong_previous'",
        )
        .execute(&mut conn)
        .expect("test-only tamper");

        conn.immediate_transaction::<_, diesel::result::Error, _>(|conn| {
            insert_acquisition_audit_query(conn, &record("unavailable", None))
        })
        .expect_err("tampered tail must block append");
    }
}
