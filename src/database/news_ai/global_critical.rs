//! Independent immutable GlobalCritical audit and cross-purpose absence barrier.
use super::*;
use crate::monitor::news_ai::{
    AuditedGlobalCriticalNews, GlobalCriticalEvidence, GlobalCriticalFact,
    GlobalCriticalModelResult, NewsBaseIdentity,
};
pub(super) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS news_ai_global_critical_v1 (
 seq INTEGER PRIMARY KEY AUTOINCREMENT,
 assessment_id TEXT NOT NULL UNIQUE CHECK(length(assessment_id)=64),
 evidence_json TEXT NOT NULL CHECK(length(evidence_json)>0),
 evidence_sha256 TEXT NOT NULL CHECK(length(evidence_sha256)=64),
 previous_hash TEXT NOT NULL,
 record_hash TEXT NOT NULL CHECK(length(record_hash)=64)
);
CREATE TRIGGER IF NOT EXISTS trg_global_critical_no_update BEFORE UPDATE ON news_ai_global_critical_v1 BEGIN SELECT RAISE(ABORT,'immutable global N01'); END;
CREATE TRIGGER IF NOT EXISTS trg_global_critical_no_delete BEFORE DELETE ON news_ai_global_critical_v1 BEGIN SELECT RAISE(ABORT,'immutable global N01'); END;
CREATE TABLE IF NOT EXISTS news_ai_global_critical_base_v1 (
 seq INTEGER PRIMARY KEY AUTOINCREMENT,
 assessment_id TEXT NOT NULL UNIQUE CHECK(length(assessment_id)=64),
 provider TEXT NOT NULL,
 item_id TEXT NOT NULL,
 text_revision TEXT NOT NULL,
 UNIQUE(provider,item_id,text_revision)
);
CREATE INDEX IF NOT EXISTS idx_global_critical_base_text
 ON news_ai_global_critical_base_v1(text_revision);
INSERT INTO news_ai_global_critical_base_v1(assessment_id,provider,item_id,text_revision)
 SELECT g.assessment_id,
        json_extract(g.evidence_json,'$.identity.news_base.provider'),
        json_extract(g.evidence_json,'$.identity.news_base.item_id'),
        json_extract(g.evidence_json,'$.identity.news_base.text_revision')
   FROM news_ai_global_critical_v1 g
  WHERE json_extract(g.evidence_json,'$.identity.news_base.provider') IS NOT NULL
    AND json_extract(g.evidence_json,'$.identity.news_base.item_id') IS NOT NULL
    AND json_extract(g.evidence_json,'$.identity.news_base.text_revision') IS NOT NULL
    AND NOT EXISTS (SELECT 1 FROM news_ai_global_critical_base_v1 b
                     WHERE b.assessment_id = g.assessment_id);
"#;
const GENESIS: &str = "BR244_GLOBAL_CRITICAL_GENESIS_V1";
#[derive(QueryableByName)]
struct Row {
    #[diesel(sql_type=BigInt)]
    seq: i64,
    #[diesel(sql_type=Text)]
    assessment_id: String,
    #[diesel(sql_type=Text)]
    evidence_json: String,
    #[diesel(sql_type=Text)]
    evidence_sha256: String,
    #[diesel(sql_type=Text)]
    previous_hash: String,
    #[diesel(sql_type=Text)]
    record_hash: String,
}
fn chain_hash(seq: i64, id: &str, body: &str, digest: &str, previous: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"BR244_GLOBAL_CRITICAL_CHAIN_V1\0");
    h.update(seq.to_be_bytes());
    for v in [id, body, digest, previous] {
        h.update((v.len() as u64).to_be_bytes());
        h.update(v.as_bytes());
    }
    format!("{:x}", h.finalize())
}
fn rows(conn: &mut SqliteConnection) -> NewsAiAssessmentAuditResult<Vec<Row>> {
    Ok(diesel::sql_query("SELECT seq,assessment_id,evidence_json,evidence_sha256,previous_hash,record_hash FROM news_ai_global_critical_v1 ORDER BY seq").load::<Row>(conn)?)
}
fn validate_rows(values: &[Row]) -> NewsAiAssessmentAuditResult<Vec<GlobalCriticalEvidence>> {
    let mut previous = GENESIS.to_owned();
    let mut seq = 0i64;
    let mut complete = Vec::new();
    for r in values {
        seq = seq
            .checked_add(1)
            .ok_or_else(|| audit("global audit sequence overflow"))?;
        let value: GlobalCriticalEvidence =
            serde_json::from_str(&r.evidence_json).map_err(|e| audit(e.to_string()))?;
        if r.seq != seq
            || r.previous_hash != previous
            || value.assessment_id() != r.assessment_id
            || value.canonical().map_err(|e| audit(e.to_string()))? != r.evidence_json.as_bytes()
            || value.digest().map_err(|e| audit(e.to_string()))? != r.evidence_sha256
            || chain_hash(
                r.seq,
                &r.assessment_id,
                &r.evidence_json,
                &r.evidence_sha256,
                &r.previous_hash,
            ) != r.record_hash
        {
            return Err(audit(
                "global immutable chain/source/model/readback changed",
            ));
        }
        previous = r.record_hash.clone();
        complete.push(value);
    }
    Ok(complete)
}

/// 全链校验是 O(行数) 的 JSON 规范化 + 哈希；新闻批次里每一条候选都会调用
/// `has_base`，27k 行的表会把 CPU 拉满并让主循环的其他定时任务饿死。校验结果
/// 只依赖不可变的链头；缓存到链头变化（append 会主动失效）为止。
#[cfg(not(test))]
type ValidatedGlobalRows = std::sync::Arc<Vec<GlobalCriticalEvidence>>;

#[cfg(not(test))]
#[derive(QueryableByName)]
struct Stamp {
    #[diesel(sql_type = BigInt)]
    #[diesel(column_name = "max_seq")]
    seq: i64,
    #[diesel(sql_type = Nullable<Text>)]
    record_hash: Option<String>,
}

#[cfg(not(test))]
fn read_global_stamp(conn: &mut SqliteConnection) -> NewsAiAssessmentAuditResult<Stamp> {
    diesel::sql_query(
        "SELECT COALESCE((SELECT seq FROM news_ai_global_critical_v1 ORDER BY seq DESC LIMIT 1),0) AS max_seq, \
                (SELECT record_hash FROM news_ai_global_critical_v1 ORDER BY seq DESC LIMIT 1) AS record_hash",
    )
    .get_result(conn)
    .map_err(NewsAiAssessmentAuditError::from)
}

#[cfg(not(test))]
static VALIDATED_GLOBAL_CACHE: std::sync::OnceLock<
    std::sync::Mutex<Option<(i64, String, ValidatedGlobalRows)>>,
> = std::sync::OnceLock::new();

#[cfg(not(test))]
fn validated_rows(conn: &mut SqliteConnection) -> NewsAiAssessmentAuditResult<ValidatedGlobalRows> {
    let stamp = read_global_stamp(conn)?;
    let cache = VALIDATED_GLOBAL_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((seq, hash, values)) = guard.as_ref() {
            if *seq == stamp.seq && *hash == stamp.record_hash.clone().unwrap_or_default() {
                return Ok(std::sync::Arc::clone(values));
            }
        }
    }
    let values = std::sync::Arc::new(validate_rows(&rows(conn)?)?);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((
            stamp.seq,
            stamp.record_hash.unwrap_or_default(),
            std::sync::Arc::clone(&values),
        ));
    }
    Ok(values)
}

#[cfg(test)]
fn validated_rows(
    conn: &mut SqliteConnection,
) -> NewsAiAssessmentAuditResult<std::sync::Arc<Vec<GlobalCriticalEvidence>>> {
    Ok(std::sync::Arc::new(validate_rows(&rows(conn)?)?))
}

#[cfg(not(test))]
fn cache_appended_global(conn: &mut SqliteConnection, token: &AuditedGlobalCriticalNews) {
    let Ok(stamp) = read_global_stamp(conn) else {
        return;
    };
    let Some(cache) = VALIDATED_GLOBAL_CACHE.get() else {
        return;
    };
    let Ok(mut guard) = cache.lock() else {
        return;
    };
    let Some((seq, hash, values)) = guard.as_mut() else {
        return;
    };
    let mut next = (**values).clone();
    next.push(token.evidence().clone());
    *seq = stamp.seq;
    *hash = stamp.record_hash.unwrap_or_default();
    *values = std::sync::Arc::new(next);
}

#[cfg(test)]
fn cache_appended_global(_conn: &mut SqliteConnection, _token: &AuditedGlobalCriticalNews) {}
fn global_base_text_exists(
    conn: &mut SqliteConnection,
    expected: &NewsBaseIdentity,
) -> NewsAiAssessmentAuditResult<bool> {
    #[derive(QueryableByName)]
    struct FoundRow {
        #[diesel(sql_type = Integer)]
        found: i32,
    }
    let found: Option<FoundRow> = diesel::sql_query(
        "SELECT 1 AS found FROM news_ai_global_critical_base_v1 \
         WHERE text_revision = ? LIMIT 1",
    )
    .bind::<Text, _>(expected.text_revision())
    .get_result(conn)
    .optional()
    .map_err(NewsAiAssessmentAuditError::from)?;
    Ok(found.is_some())
}

fn global_base_exact_exists(
    conn: &mut SqliteConnection,
    expected: &NewsBaseIdentity,
) -> NewsAiAssessmentAuditResult<bool> {
    #[derive(QueryableByName)]
    struct FoundRow {
        #[diesel(sql_type = Integer)]
        found: i32,
    }
    let found: Option<FoundRow> = diesel::sql_query(
        "SELECT 1 AS found FROM news_ai_global_critical_base_v1 \
         WHERE provider = ? AND item_id = ? AND text_revision = ? LIMIT 1",
    )
    .bind::<Text, _>(expected.provider())
    .bind::<Text, _>(expected.item_id())
    .bind::<Text, _>(expected.text_revision())
    .get_result(conn)
    .optional()
    .map_err(NewsAiAssessmentAuditError::from)?;
    Ok(found.is_some())
}

pub(super) fn has_equity_base(
    conn: &mut SqliteConnection,
    fact: &AdmittedNewsFact,
) -> NewsAiAssessmentAuditResult<bool> {
    let expected = NewsBaseIdentity::from_fact(fact).map_err(|e| audit(e.to_string()))?;
    // 旧实现遍历全部 global 行；side table 用 text_revision 索引，保持
    // “同文本跨来源保守阻断”的语义。
    global_base_text_exists(conn, &expected)
}

pub(super) fn has_base(
    conn: &mut SqliteConnection,
    fact: &GlobalCriticalFact,
) -> NewsAiAssessmentAuditResult<bool> {
    // 全链只在链头变化时校验一次并缓存；不遍历 global 行做 base 比较。
    let _ = validated_rows(conn)?;
    // 保留 equity 评估的 legacy 语义；这部分只有 1.6k 行，不是卡死源。
    validate_news_ai_assessment_chain(conn)?;
    critical_strength::validate_scores(conn)?;
    let expected = fact.news_base();
    let provider = source_provider_tag(fact.provider())?;
    let mut found = false;
    for r in load_rows(conn)? {
        validate_persisted_row(conn, &r)?;
        let source = match load_frozen_recovery_fact(conn, &r.assessment_id)? {
            Some(source) => source,
            None => {
                if r.source_provider == provider && r.source_item_id == fact.item_id() {
                    return Err(audit(
                        "global matching source legacy snapshot Unknown, not ExactAbsent",
                    ));
                }
                continue;
            }
        };
        if source_provider_tag(source.provider())? != r.source_provider
            || source.item_id() != r.source_item_id
        {
            return Err(audit("global cross-purpose legacy source changed"));
        }
        let actual = NewsBaseIdentity::from_fact(&source).map_err(|e| audit(e.to_string()))?;
        found |= actual == expected || actual.same_text_revision(&expected);
    }
    // global 同 purpose 只比完整 identity；side table 精确键 O(1)。
    found |= global_base_exact_exists(conn, &expected)?;
    Ok(found)
}

fn validate_tail_row(r: &Row) -> NewsAiAssessmentAuditResult<()> {
    let value: GlobalCriticalEvidence =
        serde_json::from_str(&r.evidence_json).map_err(|e| audit(e.to_string()))?;
    if value.assessment_id() != r.assessment_id
        || value.canonical().map_err(|e| audit(e.to_string()))? != r.evidence_json.as_bytes()
        || value.digest().map_err(|e| audit(e.to_string()))? != r.evidence_sha256
        || chain_hash(
            r.seq,
            &r.assessment_id,
            &r.evidence_json,
            &r.evidence_sha256,
            &r.previous_hash,
        ) != r.record_hash
    {
        return Err(audit("global immutable tail changed"));
    }
    Ok(())
}

pub(super) fn append(
    conn: &mut SqliteConnection,
    result: GlobalCriticalModelResult,
) -> NewsAiAssessmentAuditResult<AuditedGlobalCriticalNews> {
    let appended = conn.immediate_transaction::<_, NewsAiAssessmentAuditError, _>(|conn| {
        let evidence = result.evidence;
        let fact = evidence.fact().map_err(|e| audit(e.to_string()))?;
        if has_base(conn, &fact)? {
            return Err(audit(
                "global source appeared after pre-call barrier; no capability",
            ));
        }
        let tail: Option<Row> = diesel::sql_query(
            "SELECT seq,assessment_id,evidence_json,evidence_sha256,previous_hash,record_hash \
             FROM news_ai_global_critical_v1 ORDER BY seq DESC LIMIT 1",
        )
        .get_result(conn)
        .optional()
        .map_err(NewsAiAssessmentAuditError::from)?;
        if let Some(ref r) = tail {
            validate_tail_row(r)?;
        }
        let seq = tail
            .as_ref()
            .map_or(Ok(1i64), |r| r.seq.checked_add(1).ok_or_else(|| audit("global sequence overflow")))?;
        let previous = tail.as_ref().map_or(GENESIS, |r| r.record_hash.as_str());
        let id = evidence.assessment_id();
        let body = String::from_utf8(
            evidence.canonical().map_err(|e| audit(e.to_string()))?,
        )
        .map_err(|e| audit(e.to_string()))?;
        let digest = evidence.digest().map_err(|e| audit(e.to_string()))?;
        let record = chain_hash(seq, &id, &body, &digest, previous);
        diesel::sql_query(
            "INSERT INTO news_ai_global_critical_v1(seq,assessment_id,evidence_json,evidence_sha256,previous_hash,record_hash) \
             VALUES(?,?,?,?,?,?)",
        )
        .bind::<BigInt, _>(seq)
        .bind::<Text, _>(&id)
        .bind::<Text, _>(&body)
        .bind::<Text, _>(&digest)
        .bind::<Text, _>(previous)
        .bind::<Text, _>(&record)
        .execute(conn)?;

        let actual: Row = diesel::sql_query(
            "SELECT seq,assessment_id,evidence_json,evidence_sha256,previous_hash,record_hash \
             FROM news_ai_global_critical_v1 WHERE seq = ?",
        )
        .bind::<BigInt, _>(seq)
        .get_result(conn)
        .map_err(NewsAiAssessmentAuditError::from)?;
        validate_tail_row(&actual)?;
        if actual.seq != seq
            || actual.assessment_id != id
            || actual.evidence_json != body
            || actual.evidence_sha256 != digest
            || actual.previous_hash != previous
            || actual.record_hash != record
        {
            return Err(audit("global exact row readback differs"));
        }

        let base = fact.news_base();
        let inserted = diesel::sql_query(
            "INSERT INTO news_ai_global_critical_base_v1(assessment_id,provider,item_id,text_revision) \
             VALUES(?,?,?,?)",
        )
        .bind::<Text, _>(&id)
        .bind::<Text, _>(base.provider())
        .bind::<Text, _>(base.item_id())
        .bind::<Text, _>(base.text_revision())
        .execute(conn)
        .map_err(|e| audit(format!("global base index insert failed: {e}")))?;
        if inserted != 1 {
            return Err(audit("global base index insert affected != 1 row"));
        }

        // Diesel only returns this token after the real transaction COMMIT succeeds.
        AuditedGlobalCriticalNews::mint(evidence, &actual.evidence_sha256)
            .map_err(|e| audit(e.to_string()))
    });
    if let Ok(token) = &appended {
        cache_appended_global(conn, token);
    }
    appended
}

/// 启动时做一次全链校验；append 不再调用全表 validate_rows。
/// 全链与 base 索引计数必须在同一个读事务里取：否则并发 append 落在两次读之间，
/// 会把「链里 N 条、索引 N+k 条」误报成 count mismatch。
pub(super) fn validate_global_chain_on_startup(
    conn: &mut SqliteConnection,
) -> NewsAiAssessmentAuditResult<()> {
    #[derive(QueryableByName)]
    struct CountRow {
        #[diesel(sql_type = BigInt)]
        count: i64,
    }
    conn.transaction::<_, NewsAiAssessmentAuditError, _>(|conn| {
        // 全链校验一次并写入缓存；后续 has_base 命中缓存。
        let all = validated_rows(conn)?;
        let base: CountRow =
            diesel::sql_query("SELECT COUNT(*) AS count FROM news_ai_global_critical_base_v1")
                .get_result(conn)
                .map_err(NewsAiAssessmentAuditError::from)?;
        if base.count != all.len() as i64 {
            return Err(audit(format!(
                "global base index count mismatch: rows={} index={}",
                all.len(),
                base.count
            )));
        }
        Ok(())
    })
}

impl DatabaseManager {
    pub fn has_audited_global_news_base(
        &self,
        fact: &GlobalCriticalFact,
    ) -> NewsAiAssessmentAuditResult<bool> {
        let mut conn = self
            .get_conn()
            .map_err(|e| NewsAiAssessmentAuditError::Connection(e.to_string()))?;
        conn.transaction::<_, NewsAiAssessmentAuditError, _>(|conn| has_base(conn, fact))
    }
    pub fn append_audited_global_critical_news(
        &self,
        result: GlobalCriticalModelResult,
    ) -> NewsAiAssessmentAuditResult<AuditedGlobalCriticalNews> {
        let mut conn = self
            .get_conn()
            .map_err(|e| NewsAiAssessmentAuditError::Connection(e.to_string()))?;
        append(&mut conn, result)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    pub(crate) const GOOD: &str = r#"{"importance":91,"uncertainty":"TEST_CODE risk","core_logic":"TEST_CODE actual source"}"#;
    pub(crate) fn fixture(conn: &mut SqliteConnection, item: &str) -> AuditedGlobalCriticalNews {
        let fact =
            crate::monitor::news_ai::global_test_fact(item, &format!("TEST_CODE macro {item}"));
        append(
            conn,
            crate::monitor::news_ai::global_test_result(fact, GOOD).unwrap(),
        )
        .unwrap()
    }
    #[test]
    fn news_global_n01_sqlite_cross_purpose_readback_and_two_coordinators() {
        let mut conn = super::super::tests::connection();
        let title = "TEST_CODE exact source-bound contract";
        let fact = crate::monitor::news_ai::global_test_fact("TEST_CODE_GLOBAL_FIRST", title);
        let token = append(
            &mut conn,
            crate::monitor::news_ai::global_test_result(fact.clone(), GOOD).unwrap(),
        )
        .unwrap();
        assert_eq!(token.evidence_sha256(), token.evidence().digest().unwrap());
        assert!(has_base(&mut conn, &fact).unwrap());
        assert!(append(
            &mut conn,
            crate::monitor::news_ai::global_test_result(fact.clone(), GOOD).unwrap()
        )
        .is_err());
        let (equity, assessment) =
            super::super::tests::core_assessment_for("TEST_CODE_EQUITY_OTHER", "TEST_CODE_600519");
        assert!(critical_strength::has_base(&mut conn, equity.fact()).unwrap()); // cross-purpose text, different item
                                                                                 // Ordinary four-field analysis is not gated by the new scoring purpose.
        super::super::append_audited_news_ai_assessment_on_conn(&mut conn, equity, assessment)
            .unwrap();
        let mut old = super::super::tests::connection();
        let (equity, assessment) =
            super::super::tests::core_assessment_for("TEST_CODE_LEGACY", "TEST_CODE_600519");
        super::super::append_audited_news_ai_assessment_on_conn(&mut old, equity, assessment)
            .unwrap();
        let global = crate::monitor::news_ai::global_test_fact("TEST_CODE_GLOBAL_OTHER", title);
        assert!(has_base(&mut old, &global).unwrap());
        assert!(append(
            &mut old,
            crate::monitor::news_ai::global_test_result(global.clone(), GOOD).unwrap()
        )
        .is_err());
        // Complete retained text blocks across items before its immutable snapshot is removed.
        old.batch_execute("DROP TRIGGER trg_news_ai_delivery_recovery_snapshot_no_delete; DELETE FROM news_ai_delivery_recovery_snapshot").unwrap();
        assert!(!has_base(&mut old, &global).unwrap());
        append(
            &mut old,
            crate::monitor::news_ai::global_test_result(global.clone(), GOOD).unwrap(),
        )
        .unwrap();
        assert_eq!(rows(&mut old).unwrap().len(), 1); // unrelated missing key may append
        let matching = crate::monitor::news_ai::global_test_fact(
            "TEST_CODE_LEGACY",
            "TEST_CODE changed same source revision",
        );
        let before = rows(&mut old).unwrap().len();
        assert!(has_base(&mut old, &matching).is_err());
        assert!(append(
            &mut old,
            crate::monitor::news_ai::global_test_result(matching, GOOD).unwrap()
        )
        .is_err());
        assert_eq!(rows(&mut old).unwrap().len(), before); // matching missing never becomes false
                                                           // A known unrelated snapshot is still checked; a corrupt body is not a missing legacy fact.
        let mut damaged = super::super::tests::connection();
        let (request, assessment) =
            super::super::tests::core_assessment_for("TEST_CODE_DAMAGED_OTHER", "TEST_CODE_600519");
        super::super::append_audited_news_ai_assessment_on_conn(&mut damaged, request, assessment)
            .unwrap();
        damaged.batch_execute("DROP TRIGGER trg_news_ai_delivery_recovery_snapshot_no_update; UPDATE news_ai_delivery_recovery_snapshot SET fact_snapshot='{}'").unwrap();
        assert!(has_base(&mut damaged, &global).is_err());
        assert!(append(
            &mut damaged,
            crate::monitor::news_ai::global_test_result(global.clone(), GOOD).unwrap()
        )
        .is_err());
        assert!(rows(&mut damaged).unwrap().is_empty());
        // V3 must retain its required original recovery envelope even for another item.
        use crate::monitor::news_ai::{
            ModelCallReceipt, NewsAiAnalysisProfile, NewsAiAssessment, NewsAiChainContext,
            NewsAiIdentityV3, NewsAiRequest,
        };
        use chrono::TimeZone;
        let mut v3 = super::super::tests::connection();
        let (legacy, _) =
            super::super::tests::core_assessment_for("TEST_CODE_V3_OTHER", "TEST_CODE_600519");
        let profile = NewsAiAnalysisProfile::for_configured_model(
            "TEST_CODE_MODEL_PROVIDER",
            "TEST_CODE_configured_model",
        )
        .unwrap();
        let identity = NewsAiIdentityV3::from_fact(legacy.fact(), &profile).unwrap();
        let request = NewsAiRequest::try_new_v3(
            legacy.fact().clone(),
            legacy.market().clone(),
            vec![],
            identity,
            NewsAiChainContext::default(),
        )
        .unwrap();
        let response = r#"{"impact":"positive","confidence":82,"uncertainty":"TEST_CODE execution may vary","core_logic":"TEST_CODE evidence-bound positive impact"}"#;
        let receipt = ModelCallReceipt::try_new(
            "TEST_CODE_MODEL_PROVIDER",
            "TEST_CODE_actual_model",
            Some("TEST_CODE_REQUEST_CORE"),
            request.normalized_prompt(),
            response,
            Utc.with_ymd_and_hms(2026, 7, 27, 1, 0, 3).unwrap(),
            Utc.with_ymd_and_hms(2026, 7, 27, 1, 0, 4).unwrap(),
        )
        .unwrap();
        let assessment =
            NewsAiAssessment::from_model_response(&request, response, Some(receipt)).unwrap();
        super::super::append_audited_news_ai_assessment_on_conn(&mut v3, request, assessment)
            .unwrap();
        v3.batch_execute("DROP TRIGGER trg_news_ai_delivery_recovery_snapshot_no_delete; DELETE FROM news_ai_delivery_recovery_snapshot").unwrap();
        assert!(has_base(&mut v3, &global).is_err());
        assert!(append(
            &mut v3,
            crate::monitor::news_ai::global_test_result(global.clone(), GOOD).unwrap()
        )
        .is_err());
        assert!(rows(&mut v3).unwrap().is_empty());
        // A bad assessment chain remains Unknown even when its unrelated snapshot is missing.
        let mut bad_chain = super::super::tests::connection();
        let (request, assessment) =
            super::super::tests::core_assessment_for("TEST_CODE_CHAIN_OTHER", "TEST_CODE_600519");
        super::super::append_audited_news_ai_assessment_on_conn(
            &mut bad_chain,
            request,
            assessment,
        )
        .unwrap();
        bad_chain.batch_execute("DROP TRIGGER trg_news_ai_delivery_recovery_snapshot_no_delete; DELETE FROM news_ai_delivery_recovery_snapshot; DROP TRIGGER trg_news_ai_assessment_chain_no_delete; DELETE FROM news_ai_assessment_chain").unwrap();
        assert!(has_base(&mut bad_chain, &global).is_err());
        assert!(append(
            &mut bad_chain,
            crate::monitor::news_ai::global_test_result(global.clone(), GOOD).unwrap()
        )
        .is_err());
        assert!(rows(&mut bad_chain).unwrap().is_empty());
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        let mut first = SqliteConnection::establish(path).unwrap();
        super::super::create_schema(&mut first).unwrap();
        let mut second = SqliteConnection::establish(path).unwrap();
        super::super::create_schema(&mut second).unwrap();
        let race = crate::monitor::news_ai::global_test_fact(
            "TEST_CODE_GLOBAL_RACE",
            "TEST_CODE unique macro race",
        );
        assert!(!has_base(&mut first, &race).unwrap() && !has_base(&mut second, &race).unwrap());
        append(
            &mut first,
            crate::monitor::news_ai::global_test_result(race.clone(), GOOD).unwrap(),
        )
        .unwrap();
        assert!(append(
            &mut second,
            crate::monitor::news_ai::global_test_result(race.clone(), GOOD).unwrap()
        )
        .is_err());
        drop(first);
        drop(second);
        let mut cold = SqliteConnection::establish(path).unwrap();
        super::super::create_schema(&mut cold).unwrap();
        assert!(has_base(&mut cold, &race).unwrap());
        assert_eq!(validate_rows(&rows(&mut cold).unwrap()).unwrap().len(), 1);
        // A true SQLite trigger aborts after INSERT; no token and no partial row survive.
        cold.batch_execute("CREATE TRIGGER TEST_CODE_ABORT_GLOBAL AFTER INSERT ON news_ai_global_critical_v1 BEGIN SELECT RAISE(ABORT,'TEST_CODE readback boundary'); END;").unwrap();
        let failed = crate::monitor::news_ai::global_test_fact(
            "TEST_CODE_GLOBAL_ABORT",
            "TEST_CODE different body",
        );
        assert!(append(
            &mut cold,
            crate::monitor::news_ai::global_test_result(failed, GOOD).unwrap()
        )
        .is_err());
        assert_eq!(rows(&mut cold).unwrap().len(), 1);
        cold.batch_execute("DROP TRIGGER trg_global_critical_no_update; UPDATE news_ai_global_critical_v1 SET record_hash='0000000000000000000000000000000000000000000000000000000000000000'").unwrap();
        assert!(has_base(&mut cold, &race).is_err());
    }
    #[test]
    fn startup_validation_holds_when_an_append_lands_between_chain_and_index_reads() {
        // 2026-12-18 import_user_account_summary 三次误报 "global base index count mismatch"
        // （rows=104141 index=104146）：校验先读全链（validate 耗时），再单独数 base 索引，
        // 期间 monitor 的 append 提交了新行。两个数必须在同一个读事务里取。
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap().to_owned();
        let mut reader = SqliteConnection::establish(&path).unwrap();
        reader.batch_execute("PRAGMA journal_mode=WAL;").unwrap();
        super::super::create_schema(&mut reader).unwrap();
        for i in 0..150 {
            fixture(&mut reader, &format!("TEST_CODE_RACE_SEED_{i}"));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_writer = Arc::clone(&stop);
        let writer_path = path.clone();
        let writer = std::thread::spawn(move || {
            let mut conn = SqliteConnection::establish(&writer_path).unwrap();
            let mut i = 0;
            while !stop_writer.load(Ordering::Relaxed) {
                let fact = crate::monitor::news_ai::global_test_fact(
                    &format!("TEST_CODE_RACE_APPEND_{i}"),
                    "TEST_CODE race append",
                );
                if let Ok(result) = crate::monitor::news_ai::global_test_result(fact, GOOD) {
                    let _ = append(&mut conn, result);
                }
                i += 1;
            }
        });
        let mut mismatches = 0;
        for _ in 0..60 {
            if let Err(error) = validate_global_chain_on_startup(&mut reader) {
                if error.to_string().contains("count mismatch") {
                    mismatches += 1;
                }
            }
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
        assert_eq!(
            mismatches, 0,
            "concurrent append 期间启动校验误报 count mismatch {mismatches} 次"
        );
    }
}
