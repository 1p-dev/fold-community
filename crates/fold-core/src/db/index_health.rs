//! Per-project index health queries (issue #44).
//!
//! Everything here is derived from rows that already exist: indexer skip
//! markers (memories rows whose content is the skip-marker placeholder,
//! with the reason recorded as a boolean key in the metadata JSON) and the
//! `reported_file_skips` table, which holds skips a client reported for
//! the upload model. There are no filesystem walks and every query is
//! bounded by project_id, so the report stays cheap enough for a periodic
//! poll.
//!
//! Reason handling is data driven: the queries read whatever reason key a
//! marker row actually carries (the single boolean-true key in its
//! metadata), so reasons added later, such as the ones issue #43
//! introduces, appear in the report without changes here.

use super::DbPool;
use crate::models::SKIP_MARKER_CONTENT;
use crate::Result;
use sqlx::FromRow;

/// Reasons the indexer records on a skip marker.
///
/// Only a backstop for the marker predicate: every marker written since
/// issue #37 carries the placeholder content, so this matters for legacy
/// rows that lack it. Nothing else in this module names a marker reason;
/// the aggregation reads whatever key a row carries via json_each.
///
/// Points at the canonical list (the #43 seam switchover), so a reason
/// added to the indexer is matched here without a second edit.
fn marker_reason_keys() -> &'static [&'static str] {
    &crate::models::SKIP_MARKER_REASONS
}

/// Reasons a client may report for a file it did not send (upload model).
///
/// A separate vocabulary from the marker reasons. It carries the full
/// marker set ("tiny_file", "binary_file", "no_chunks", "file_too_large",
/// "index_failed") plus reasons only a client can name:
/// "excluded_by_pattern" happens before upload, and "summary_failed" and
/// "embedding_failed" name the failed stage directly because a client
/// report has no failure_stage field. On markers those two do not exist;
/// the indexer writes "index_failed" with the stage in metadata.
pub const REPORTABLE_SKIP_REASONS: &[&str] = &[
    "file_too_large",
    "binary_file",
    "tiny_file",
    "no_chunks",
    "summary_failed",
    "embedding_failed",
    "excluded_by_pattern",
    "index_failed",
];

/// True for reasons that mean the file should be in the index and is not.
///
/// "index_failed" is the indexer's failure reason (issue #43 markers,
/// stage recorded in failure_stage metadata); "summary_failed" and
/// "embedding_failed" occur only in client reports. These drive the
/// files_failed counter and the degraded health verdict. The remaining
/// reasons are deliberate skips: the indexer looked at the file and chose
/// to leave it out. "file_too_large" is a deliberate skip too, but the
/// verdict still degrades on it because the operator may not know the cap
/// was hit; that rule lives with the verdict, not here. Unknown reasons
/// count as deliberate skips so a future reason cannot flip fleets to
/// degraded by accident.
pub fn is_failure_reason(reason: &str) -> bool {
    matches!(reason, "summary_failed" | "embedding_failed" | "index_failed")
}

/// True for failures the next indexing pass retries on its own.
///
/// Issue #43 writes "index_failed" markers without a content_hash, so
/// the next pass sees the file as changed and tries again (and writes no
/// marker at all when the failure was a provider being unavailable). A
/// poller can treat transient entries as "will retry" and the rest as
/// settled. This classifies the reason only; callers combine it with the
/// row's origin, because a client-reported row is never transient however
/// it is labelled: the server cannot retry a file the client did not
/// send.
pub fn is_transient_reason(reason: &str) -> bool {
    reason == "index_failed"
}

/// SQL predicate matching indexer skip-marker rows under `alias`.
///
/// Matches the placeholder content (bound as ?2; every marker written
/// since issue #37 carries it) or, for older rows, one of the known reason
/// keys from the seam above. Wrapped in COALESCE so rows whose content is
/// NULL (content stored externally) evaluate to false, not NULL, and
/// survive a surrounding NOT.
fn marker_predicate(alias: &str) -> String {
    let mut clauses = vec![format!("{alias}.content = ?2")];
    for reason in marker_reason_keys() {
        clauses.push(format!("json_extract({alias}.metadata, '$.{reason}') = 1"));
    }
    format!("COALESCE(({}), 0)", clauses.join(" OR "))
}

/// Correlated subquery extracting the reason key from a marker row.
///
/// A marker's metadata holds exactly one boolean-true key (the reason)
/// beside string and number entries such as content_hash, index_version
/// and size, so filtering json_each on type 'true' finds it whatever it is
/// called. Legacy markers with no metadata read as 'unknown'.
fn reason_expression(alias: &str) -> String {
    format!(
        "COALESCE((SELECT je.key FROM json_each({alias}.metadata) je \
         WHERE je.type = 'true' ORDER BY je.key LIMIT 1), 'unknown')"
    )
}

/// SQL expression deriving the failure stage of a client-reported skip.
///
/// "summary_failed" and "embedding_failed" name their stage; every other
/// reason reads as NULL, "index_failed" included, because the client does
/// not know where the server-side pipeline failed.
fn client_stage_expression(alias: &str) -> String {
    format!(
        "CASE {alias}.reason \
            WHEN 'summary_failed' THEN 'summary' \
            WHEN 'embedding_failed' THEN 'embedding' \
            ELSE NULL END"
    )
}

/// A client-reported skip to record for a project.
#[derive(Debug, Clone)]
pub struct ReportedSkip {
    /// Path relative to the project root, forward slashes.
    pub path: String,
    /// Size in bytes as the client saw it, if known.
    pub size_bytes: Option<i64>,
    /// One of REPORTABLE_SKIP_REASONS (validated by the API layer).
    pub reason: String,
}

/// One row of the unindexed-file list.
#[derive(Debug, Clone, FromRow)]
pub struct UnindexedFileRow {
    pub path: String,
    pub size_bytes: Option<i64>,
    pub reason: String,
    /// Failure stage for failed files: an index_failed marker's
    /// failure_stage metadata ("summary", "embedding", "vector_store",
    /// "storage", "other"), or the stage a client-reported reason names.
    /// NULL for deliberate skips and stage-less records.
    pub failure_stage: Option<String>,
    pub last_attempt: String,
    pub job_id: Option<String>,
    /// "indexer" for skip markers, "client" for reported skips.
    pub origin: String,
}

/// Grouped count of unindexed files by reason and failure stage.
#[derive(Debug, Clone, FromRow)]
pub struct UnindexedReasonCount {
    pub reason: String,
    /// Stage as on UnindexedFileRow; grouped separately so failed files
    /// split by stage without a second scan.
    pub failure_stage: Option<String>,
    pub count: i64,
}

/// Distinct file paths with real indexed rows (source = 'file', not a
/// skip marker). The population change detection and orphan cleanup
/// maintain, minus the markers.
pub async fn count_indexed_files(pool: &DbPool, project_id: &str) -> Result<i64> {
    let sql = format!(
        "SELECT COUNT(DISTINCT m.file_path) FROM memories m \
         WHERE m.project_id = ?1 AND m.source = 'file' AND m.file_path IS NOT NULL \
           AND NOT {}",
        marker_predicate("m")
    );
    let count: i64 = sqlx::query_scalar(&sql)
        .bind(project_id)
        .bind(SKIP_MARKER_CONTENT)
        .fetch_one(pool)
        .await?;
    Ok(count)
}

/// Content hashes the index holds for one file: what the file routes
/// serve against.
///
/// Returns the `content_hash` of every real indexed row (source = 'file',
/// not a skip marker) whose path is exactly `file_path`, compared byte for
/// byte. An empty list means the index does not hold the file. A skip on
/// record empties the list even when real rows remain beside it (an
/// interrupted re-attempt can leave both): a skip marker or a
/// client-reported skip for the path can only refuse a file, never admit
/// one, and reported skips are never cleared, so a client that later
/// excludes a file it once sent is believed. Rows with no string
/// content_hash (written before hashes were stamped) are left out; change
/// detection treats a missing hash as changed, so the next pass restamps
/// them.
pub async fn indexed_file_hashes(
    pool: &DbPool,
    project_id: &str,
    file_path: &str,
) -> Result<Vec<String>> {
    let sql = format!(
        "SELECT DISTINCT json_extract(m.metadata, '$.content_hash') FROM memories m \
         WHERE m.project_id = ?1 AND m.source = 'file' AND m.file_path = ?3 \
           AND NOT {marker_m} \
           AND json_type(m.metadata, '$.content_hash') = 'text' \
           AND NOT EXISTS (SELECT 1 FROM memories k \
                           WHERE k.project_id = ?1 AND k.source = 'file' \
                             AND k.file_path = ?3 AND {marker_k}) \
           AND NOT EXISTS (SELECT 1 FROM reported_file_skips r \
                           WHERE r.project_id = ?1 AND r.file_path = ?3)",
        marker_m = marker_predicate("m"),
        marker_k = marker_predicate("k"),
    );
    let hashes: Vec<String> = sqlx::query_scalar(&sql)
        .bind(project_id)
        .bind(SKIP_MARKER_CONTENT)
        .bind(file_path)
        .fetch_all(pool)
        .await?;
    Ok(hashes)
}

/// Files not in the index, counted by reason and failure stage: skip
/// markers plus client-reported skips.
///
/// A reported skip only counts while no file-source row exists for its
/// path, so a marker for the same path wins (the server saw the file) and
/// a path that was later indexed drops out of the report on its own. The
/// stage rides along in the grouping so callers can split failed files by
/// stage from the same scan; deliberate skips carry a NULL stage.
pub async fn count_unindexed_files_by_reason(
    pool: &DbPool,
    project_id: &str,
) -> Result<Vec<UnindexedReasonCount>> {
    let sql = format!(
        "SELECT reason, failure_stage, COUNT(*) AS count FROM ( \
            SELECT {reason} AS reason, \
                   json_extract(m.metadata, '$.failure_stage') AS failure_stage \
            FROM memories m \
            WHERE m.project_id = ?1 AND m.source = 'file' AND m.file_path IS NOT NULL \
              AND {marker} \
            UNION ALL \
            SELECT r.reason, {stage} FROM reported_file_skips r \
            WHERE r.project_id = ?1 \
              AND NOT EXISTS (SELECT 1 FROM memories m2 \
                              WHERE m2.project_id = ?1 AND m2.source = 'file' \
                                AND m2.file_path = r.file_path) \
         ) GROUP BY reason, failure_stage ORDER BY reason",
        reason = reason_expression("m"),
        marker = marker_predicate("m"),
        stage = client_stage_expression("r"),
    );
    let rows = sqlx::query_as::<_, UnindexedReasonCount>(&sql)
        .bind(project_id)
        .bind(SKIP_MARKER_CONTENT)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// One file over the size cap that kept its indexed memories.
#[derive(Debug, Clone, FromRow)]
pub struct OverCapKeptRow {
    pub path: String,
    pub size_bytes: Option<i64>,
    pub max_file_bytes: Option<i64>,
}

/// SQL clause matching file summary rows the indexer stamped as over the
/// cap `?3` but unchanged, so their memories were kept. Excludes skip
/// markers (including legacy pre-#37 markers) with `NOT marker_predicate`
/// (`?2` = `SKIP_MARKER_CONTENT`). A stamp under another cap is stale
/// (the cap moved since; the next pass re-stamps or indexes the file) and
/// is left out.
fn over_cap_kept_clause(alias: &str) -> String {
    format!(
        "{alias}.project_id = ?1 AND {alias}.source = 'file' \
         AND {alias}.file_path IS NOT NULL \
         AND NOT {marker} \
         AND json_type({alias}.metadata, '$.over_cap_checked') = 'object' \
         AND json_extract({alias}.metadata, '$.over_cap_checked.max_file_bytes') = ?3",
        marker = marker_predicate(alias),
    )
}

/// Files over the project's current size cap that are indexed and
/// searchable because they have not changed since they were indexed
/// under a bigger cap. Informational: they are not unindexed.
pub async fn count_over_cap_kept_files(
    pool: &DbPool,
    project_id: &str,
    max_file_bytes: u64,
) -> Result<i64> {
    let sql = format!(
        "SELECT COUNT(DISTINCT m.file_path) FROM memories m WHERE {}",
        over_cap_kept_clause("m")
    );
    let count: i64 = sqlx::query_scalar(&sql)
        .bind(project_id)
        .bind(SKIP_MARKER_CONTENT)
        .bind(i64::try_from(max_file_bytes).unwrap_or(i64::MAX))
        .fetch_one(pool)
        .await?;
    Ok(count)
}

/// The first `limit` of those files, ordered by path.
pub async fn list_over_cap_kept_files(
    pool: &DbPool,
    project_id: &str,
    max_file_bytes: u64,
    limit: i64,
) -> Result<Vec<OverCapKeptRow>> {
    let sql = format!(
        "SELECT m.file_path AS path, \
                CAST(json_extract(m.metadata, '$.over_cap_checked.file_size') AS INTEGER) AS size_bytes, \
                CAST(json_extract(m.metadata, '$.over_cap_checked.max_file_bytes') AS INTEGER) AS max_file_bytes \
         FROM memories m WHERE {} \
         GROUP BY m.file_path ORDER BY m.file_path ASC LIMIT ?4",
        over_cap_kept_clause("m")
    );
    let rows = sqlx::query_as::<_, OverCapKeptRow>(&sql)
        .bind(project_id)
        .bind(SKIP_MARKER_CONTENT)
        .bind(i64::try_from(max_file_bytes).unwrap_or(i64::MAX))
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Paths that currently carry an indexer `index_failed` marker.
///
/// The pre-pass snapshot behind issue #48: the indexer reads this before
/// a walk starts, so failures recorded by an earlier job can be told
/// apart from failures the running pass writes itself. Only indexer
/// markers count; client-reported skips describe files the server never
/// attempted, so they say nothing about what a server walk will do.
pub async fn list_index_failed_paths(pool: &DbPool, project_id: &str) -> Result<Vec<String>> {
    let sql = format!(
        "SELECT DISTINCT m.file_path FROM memories m \
         WHERE m.project_id = ?1 AND m.source = 'file' AND m.file_path IS NOT NULL \
           AND {} \
           AND json_extract(m.metadata, '$.index_failed') = 1",
        marker_predicate("m")
    );
    let paths: Vec<String> = sqlx::query_scalar(&sql)
        .bind(project_id)
        .bind(SKIP_MARKER_CONTENT)
        .fetch_all(pool)
        .await?;
    Ok(paths)
}

/// One page of the unindexed-file list, ordered by path.
///
/// Marker rows surface the size ($.file_size, the key issue #43 pins for
/// oversize markers), the job id and the failure stage when the metadata
/// carries them; older markers report NULL. The last attempt is the
/// marker's updated_at, or the time the client reported the skip.
pub async fn list_unindexed_files(
    pool: &DbPool,
    project_id: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<UnindexedFileRow>> {
    let sql = format!(
        "SELECT path, size_bytes, reason, failure_stage, last_attempt, job_id, origin FROM ( \
            SELECT m.file_path AS path, \
                   CAST(json_extract(m.metadata, '$.file_size') AS INTEGER) AS size_bytes, \
                   {reason} AS reason, \
                   json_extract(m.metadata, '$.failure_stage') AS failure_stage, \
                   m.updated_at AS last_attempt, \
                   json_extract(m.metadata, '$.job_id') AS job_id, \
                   'indexer' AS origin \
            FROM memories m \
            WHERE m.project_id = ?1 AND m.source = 'file' AND m.file_path IS NOT NULL \
              AND {marker} \
            UNION ALL \
            SELECT r.file_path, r.size_bytes, r.reason, {stage}, r.reported_at, NULL, 'client' \
            FROM reported_file_skips r \
            WHERE r.project_id = ?1 \
              AND NOT EXISTS (SELECT 1 FROM memories m2 \
                              WHERE m2.project_id = ?1 AND m2.source = 'file' \
                                AND m2.file_path = r.file_path) \
         ) ORDER BY path ASC LIMIT ?3 OFFSET ?4",
        reason = reason_expression("m"),
        marker = marker_predicate("m"),
        stage = client_stage_expression("r"),
    );
    let rows = sqlx::query_as::<_, UnindexedFileRow>(&sql)
        .bind(project_id)
        .bind(SKIP_MARKER_CONTENT)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Record client-reported skips, one row per (project, path).
///
/// Repeat reports for the same path update the existing row in place, so
/// a client can resend its full skip list on every sweep without growing
/// the table. Returns the number of entries written.
pub async fn upsert_reported_skips(
    pool: &DbPool,
    project_id: &str,
    skips: &[ReportedSkip],
) -> Result<u64> {
    let mut tx = pool.begin().await?;
    for skip in skips {
        sqlx::query(
            "INSERT INTO reported_file_skips (project_id, file_path, size_bytes, reason, reported_at) \
             VALUES (?, ?, ?, ?, datetime('now')) \
             ON CONFLICT(project_id, file_path) DO UPDATE SET \
                 size_bytes = excluded.size_bytes, \
                 reason = excluded.reason, \
                 reported_at = excluded.reported_at",
        )
        .bind(project_id)
        .bind(&skip.path)
        .bind(skip.size_bytes)
        .bind(&skip.reason)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(skips.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{create_project, init_pool, migrate, CreateProject};

    async fn setup_test_db() -> DbPool {
        let pool = init_pool(":memory:").await.unwrap();
        migrate(&pool).await.unwrap();

        create_project(
            &pool,
            CreateProject {
                id: "proj-1".to_string(),
                slug: "test".to_string(),
                name: "Test".to_string(),
                description: None,
                provider: "local".to_string(),
                root_path: "/tmp/test".to_string(),
                remote_owner: None,
                remote_repo: None,
                remote_branch: None,
                access_token: None,
                connected_account_id: None,
                project_group: None,
                index_patterns: None,
                ignore_patterns: None,
            },
        )
        .await
        .unwrap();

        pool
    }

    async fn insert_file_row(
        pool: &DbPool,
        id: &str,
        file_path: &str,
        content: Option<&str>,
        metadata: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO memories (id, project_id, type, source, content, file_path, metadata) \
             VALUES (?, 'proj-1', 'codebase', 'file', ?, ?, ?)",
        )
        .bind(id)
        .bind(content)
        .bind(file_path)
        .bind(metadata)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_rows(pool: &DbPool) {
        // Indexed file: summary plus chunk, content stored externally on one.
        insert_file_row(pool, "m1", "src/a.rs", None, Some(r#"{"index_version":3}"#)).await;
        insert_file_row(
            pool,
            "m2",
            "src/a.rs",
            Some("summary"),
            Some(r#"{"index_version":3}"#),
        )
        .await;
        // Current-format markers.
        insert_file_row(
            pool,
            "m3",
            "assets/logo.png",
            Some(SKIP_MARKER_CONTENT),
            Some(r#"{"content_hash":"aaa","binary_file":true,"index_version":3}"#),
        )
        .await;
        insert_file_row(
            pool,
            "m4",
            ".gitkeep",
            Some(SKIP_MARKER_CONTENT),
            Some(r#"{"content_hash":"bbb","tiny_file":true,"index_version":3}"#),
        )
        .await;
        // Simulated issue #43 oversize marker: a reason this module never
        // names, size under the pinned $.file_size key. Must appear with
        // no code change.
        insert_file_row(
            pool,
            "m5",
            "logs/dump.json",
            Some(SKIP_MARKER_CONTENT),
            Some(r#"{"content_hash":"ccc","file_too_large":true,"file_size":40800000,"max_file_bytes":26214400}"#),
        )
        .await;
        // Legacy marker: placeholder content, no metadata.
        insert_file_row(pool, "m6", "old/marker.txt", Some(SKIP_MARKER_CONTENT), None).await;
        // Simulated issue #43 failure marker: index_failed with the stage
        // in failure_stage and, per the contract, no content_hash so the
        // next pass retries the file.
        insert_file_row(
            pool,
            "m8",
            "src/broken.rs",
            Some(SKIP_MARKER_CONTENT),
            Some(r#"{"index_failed":true,"failure_stage":"embedding","job_id":"job-9"}"#),
        )
        .await;
        // Agent memory with a boolean metadata key: never counted.
        sqlx::query(
            "INSERT INTO memories (id, project_id, type, source, content, metadata) \
             VALUES ('m7', 'proj-1', 'general', 'agent', 'a note', '{\"pinned\":true}')",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn indexed_count_excludes_markers_and_counts_paths_once() {
        let pool = setup_test_db().await;
        seed_rows(&pool).await;
        assert_eq!(count_indexed_files(&pool, "proj-1").await.unwrap(), 1);
    }

    #[tokio::test]
    async fn unindexed_counts_are_data_driven_over_marker_reasons() {
        let pool = setup_test_db().await;
        seed_rows(&pool).await;

        let groups: std::collections::HashMap<String, (Option<String>, i64)> =
            count_unindexed_files_by_reason(&pool, "proj-1")
                .await
                .unwrap()
                .into_iter()
                .map(|g| (g.reason, (g.failure_stage, g.count)))
                .collect();
        assert_eq!(groups.get("binary_file"), Some(&(None, 1)));
        assert_eq!(groups.get("tiny_file"), Some(&(None, 1)));
        // Novel reasons from the simulated #43 markers appear untouched,
        // the failure marker with its stage riding along.
        assert_eq!(groups.get("file_too_large"), Some(&(None, 1)));
        assert_eq!(
            groups.get("index_failed"),
            Some(&(Some("embedding".to_string()), 1))
        );
        // Legacy marker with no metadata reads as unknown.
        assert_eq!(groups.get("unknown"), Some(&(None, 1)));
        assert_eq!(groups.values().map(|(_, n)| n).sum::<i64>(), 5);
    }

    #[tokio::test]
    async fn reported_skips_are_idempotent_and_deduplicated_against_rows() {
        let pool = setup_test_db().await;
        seed_rows(&pool).await;

        let skips = vec![
            // Novel path: counts.
            ReportedSkip {
                path: "export/huge.json".into(),
                size_bytes: Some(26_000_000),
                reason: "file_too_large".into(),
            },
            // Marker exists for this path: the marker wins.
            ReportedSkip {
                path: "assets/logo.png".into(),
                size_bytes: Some(5_000),
                reason: "binary_file".into(),
            },
            // Indexed path: suppressed entirely.
            ReportedSkip {
                path: "src/a.rs".into(),
                size_bytes: Some(100),
                reason: "tiny_file".into(),
            },
            // Client-side failure reason: names its stage directly.
            ReportedSkip {
                path: "docs/big.md".into(),
                size_bytes: None,
                reason: "summary_failed".into(),
            },
        ];
        upsert_reported_skips(&pool, "proj-1", &skips).await.unwrap();

        // Repeat report for the same path: row updated, not duplicated.
        upsert_reported_skips(
            &pool,
            "proj-1",
            &[ReportedSkip {
                path: "export/huge.json".into(),
                size_bytes: Some(27_000_000),
                reason: "excluded_by_pattern".into(),
            }],
        )
        .await
        .unwrap();

        let (rows, reason): (i64, String) = sqlx::query_as(
            "SELECT COUNT(*), MAX(reason) FROM reported_file_skips \
             WHERE project_id = 'proj-1' AND file_path = 'export/huge.json'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(rows, 1);
        assert_eq!(reason, "excluded_by_pattern");

        let groups: std::collections::HashMap<String, (Option<String>, i64)> =
            count_unindexed_files_by_reason(&pool, "proj-1")
                .await
                .unwrap()
                .into_iter()
                .map(|g| (g.reason, (g.failure_stage, g.count)))
                .collect();
        // Only the novel paths add to the counts; the shadowed reports
        // are absorbed by the marker and the indexed rows.
        assert_eq!(groups.get("excluded_by_pattern"), Some(&(None, 1)));
        // A client-side failure reason maps onto its stage.
        assert_eq!(
            groups.get("summary_failed"),
            Some(&(Some("summary".to_string()), 1))
        );
        assert_eq!(groups.values().map(|(_, n)| n).sum::<i64>(), 7);
    }

    #[tokio::test]
    async fn unindexed_list_pages_in_path_order_with_sizes_and_origin() {
        let pool = setup_test_db().await;
        seed_rows(&pool).await;
        upsert_reported_skips(
            &pool,
            "proj-1",
            &[ReportedSkip {
                path: "export/huge.json".into(),
                size_bytes: Some(26_000_000),
                reason: "file_too_large".into(),
            }],
        )
        .await
        .unwrap();

        let page = list_unindexed_files(&pool, "proj-1", 3, 0).await.unwrap();
        assert_eq!(page.len(), 3);
        assert_eq!(page[0].path, ".gitkeep");
        assert_eq!(page[0].size_bytes, None);
        assert_eq!(page[0].origin, "indexer");
        assert_eq!(page[1].path, "assets/logo.png");
        assert_eq!(page[2].path, "export/huge.json");
        assert_eq!(page[2].origin, "client");
        assert_eq!(page[2].size_bytes, Some(26_000_000));
        assert_eq!(page[2].failure_stage, None);

        let rest = list_unindexed_files(&pool, "proj-1", 10, 3).await.unwrap();
        assert_eq!(rest.len(), 3);
        // Oversize marker: size read from the pinned $.file_size key.
        assert_eq!(rest[0].path, "logs/dump.json");
        assert_eq!(rest[0].reason, "file_too_large");
        assert_eq!(rest[0].size_bytes, Some(40_800_000));
        assert_eq!(rest[0].failure_stage, None);
        assert_eq!(rest[1].path, "old/marker.txt");
        assert_eq!(rest[1].reason, "unknown");
        // Failure marker: stage and job id surface from the metadata.
        assert_eq!(rest[2].path, "src/broken.rs");
        assert_eq!(rest[2].reason, "index_failed");
        assert_eq!(rest[2].failure_stage, Some("embedding".to_string()));
        assert_eq!(rest[2].job_id, Some("job-9".to_string()));
        assert_eq!(rest[2].size_bytes, None);
        assert_eq!(rest[2].origin, "indexer");
    }

    #[tokio::test]
    async fn failed_path_list_returns_only_index_failed_markers() {
        let pool = setup_test_db().await;
        seed_rows(&pool).await;

        // Deliberate skips, the oversize marker, the legacy marker and
        // the agent memory must all stay out: only src/broken.rs carries
        // an index_failed marker.
        let paths = list_index_failed_paths(&pool, "proj-1").await.unwrap();
        assert_eq!(paths, vec!["src/broken.rs".to_string()]);

        // Client-reported failures are not server-attempted files and
        // must not appear either.
        upsert_reported_skips(
            &pool,
            "proj-1",
            &[ReportedSkip {
                path: "docs/reported.md".into(),
                size_bytes: None,
                reason: "index_failed".into(),
            }],
        )
        .await
        .unwrap();
        let paths = list_index_failed_paths(&pool, "proj-1").await.unwrap();
        assert_eq!(paths, vec!["src/broken.rs".to_string()]);
    }

    /// The row a successful re-attempt writes for a file: the same
    /// deterministic id as its `index_failed` marker, real content, a
    /// metadata content_hash, and its own line span and language.
    fn resolved_row(id: &str, file_path: &str) -> crate::models::Memory {
        let now = chrono::Utc::now();
        crate::models::Memory {
            id: id.to_string(),
            project_id: "proj-1".to_string(),
            slug: None,
            memory_type: "codebase".to_string(),
            source: Some("file".to_string()),
            content: Some("Parses flaky input".to_string()),
            content_hash: Some("newhash".to_string()),
            content_storage: None,
            title: Some("flaky.rs".to_string()),
            author: None,
            keywords: None,
            tags: None,
            context: None,
            file_path: Some(file_path.to_string()),
            language: Some("rust".to_string()),
            line_start: Some(1),
            line_end: Some(42),
            status: None,
            assignee: None,
            metadata: Some(r#"{"content_hash":"newhash","index_version":3}"#.to_string()),
            created_at: now,
            updated_at: now,
            retrieval_count: 0,
            last_accessed: None,
        }
    }

    /// Issue #48 durability: the marker outlives the start of a
    /// re-attempt (which clears only content rows) and disappears when a
    /// successful resolution upserts the real row over its id.
    #[tokio::test]
    async fn marker_survives_reattempt_start_and_success_resolution_clears_it() {
        let pool = setup_test_db().await;
        // A known-failing file: current index_failed marker plus a stale
        // content row left over from an older successful pass.
        insert_file_row(
            &pool,
            "flaky-marker",
            "src/flaky.rs",
            Some(SKIP_MARKER_CONTENT),
            Some(r#"{"index_failed":true,"failure_stage":"summary","error":"first"}"#),
        )
        .await;
        insert_file_row(
            &pool,
            "flaky-old-chunk",
            "src/flaky.rs",
            Some("old chunk summary"),
            Some(r#"{"content_hash":"old","chunk_index":0}"#),
        )
        .await;

        // Start of the re-attempt (step 0): content rows go, the marker
        // stays — the outcome of the attempt is not known yet.
        let deleted = crate::db::delete_memories_by_file_path_except_index_failed(
            &pool,
            "proj-1",
            "src/flaky.rs",
        )
        .await
        .unwrap();
        assert_eq!(deleted, vec!["flaky-old-chunk".to_string()]);
        assert_eq!(
            list_index_failed_paths(&pool, "proj-1").await.unwrap(),
            vec!["src/flaky.rs".to_string()],
            "the marker must survive the start of a re-attempt"
        );

        // Successful resolution: the real row upserts over the marker's id.
        crate::services::memory::insert_memory_row(
            &pool,
            &resolved_row("flaky-marker", "src/flaky.rs"),
        )
        .await
        .unwrap();

        assert!(
            list_index_failed_paths(&pool, "proj-1")
                .await
                .unwrap()
                .is_empty(),
            "a successful resolution must remove the known-failure record"
        );
        // Exactly one row remains for the path, and it is the real
        // memory with its own values, not the marker's NULLs.
        let (count, content, line_start): (i64, String, Option<i64>) = sqlx::query_as(
            "SELECT COUNT(*), MAX(content), MAX(line_start) FROM memories \
             WHERE project_id = 'proj-1' AND file_path = 'src/flaky.rs'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1);
        assert_eq!(content, "Parses flaky input");
        assert_eq!(line_start, Some(1));
    }

    /// Issue #48 durability: a re-attempt that fails again rewrites the
    /// marker in place (same id, upsert) — still one row, still listed,
    /// with the new failure details.
    #[tokio::test]
    async fn marker_rewritten_in_place_after_failed_resolution() {
        let pool = setup_test_db().await;
        insert_file_row(
            &pool,
            "flaky-marker",
            "src/flaky.rs",
            Some(SKIP_MARKER_CONTENT),
            Some(r#"{"index_failed":true,"failure_stage":"summary","error":"first"}"#),
        )
        .await;

        // Start of the re-attempt: nothing but the marker exists, and it
        // is kept.
        let deleted = crate::db::delete_memories_by_file_path_except_index_failed(
            &pool,
            "proj-1",
            "src/flaky.rs",
        )
        .await
        .unwrap();
        assert!(deleted.is_empty());

        // Failed resolution: mark_file_failed writes the marker again.
        let mut marker = resolved_row("flaky-marker", "src/flaky.rs");
        marker.content = Some(SKIP_MARKER_CONTENT.to_string());
        marker.content_hash = None;
        marker.title = None;
        marker.language = None;
        marker.line_start = None;
        marker.line_end = None;
        marker.metadata = Some(
            r#"{"index_failed":true,"failure_stage":"embedding","error":"second"}"#.to_string(),
        );
        crate::services::memory::insert_memory_row(&pool, &marker)
            .await
            .unwrap();

        assert_eq!(
            list_index_failed_paths(&pool, "proj-1").await.unwrap(),
            vec!["src/flaky.rs".to_string()],
            "a failed resolution must leave the known-failure record in place"
        );
        let (count, stage): (i64, String) = sqlx::query_as(
            "SELECT COUNT(*), MAX(json_extract(metadata, '$.failure_stage')) FROM memories \
             WHERE project_id = 'proj-1' AND file_path = 'src/flaky.rs'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1, "a rewrite, not a duplicate row");
        assert_eq!(stage, "embedding");
    }

    /// Regression seen on a production instance: a re-attempt deleted the
    /// file's rows — marker included — and was interrupted before any outcome
    /// was written. The next pass's pre-walk snapshot no longer knew the
    /// path, only_known_failures() read false, and the job retried into
    /// the same LLM spend. With the marker kept at the start of the
    /// attempt, an interruption changes nothing about what the next pass
    /// knows.
    #[tokio::test]
    async fn interrupted_reattempt_keeps_marker_for_the_next_snapshot() {
        let pool = setup_test_db().await;
        insert_file_row(
            &pool,
            "flaky-marker",
            "src/flaky.rs",
            Some(SKIP_MARKER_CONTENT),
            Some(r#"{"index_failed":true,"failure_stage":"summary"}"#),
        )
        .await;
        insert_file_row(
            &pool,
            "flaky-old-chunk",
            "src/flaky.rs",
            Some("old chunk summary"),
            Some(r#"{"content_hash":"old","chunk_index":0}"#),
        )
        .await;

        // The attempt starts the way the pass does (content rows cleared,
        // marker kept) and is then interrupted: no success rows, no
        // mark_file_failed.
        crate::db::delete_memories_by_file_path_except_index_failed(
            &pool,
            "proj-1",
            "src/flaky.rs",
        )
        .await
        .unwrap();

        // A fresh pre-walk snapshot still knows the path...
        let snapshot: std::collections::HashSet<String> =
            list_index_failed_paths(&pool, "proj-1")
                .await
                .unwrap()
                .into_iter()
                .collect();
        assert!(snapshot.contains("src/flaky.rs"));

        // ...so when the next pass fails the file again, the failure
        // counts as previously known and the #48 completion rule holds
        // instead of erroring the job into retry.
        let result = crate::services::IndexResult {
            total_files: 1051,
            indexed_files: 0,
            skipped_files: 1050,
            errors: 1,
            orphans_removed: 0,
            duration_seconds: 1.0,
            error_details: Vec::new(),
            errors_previously_known: usize::from(snapshot.contains("src/flaky.rs")),
            large_files: Vec::new(),
            summary_reuse_hits: 0,
            summary_reuse_misses: 0,
        };
        assert!(result.only_known_failures());
        assert!(!result.errors_should_fail_job());
    }

    #[test]
    fn failure_reasons_drive_the_degraded_verdict() {
        for reason in ["summary_failed", "embedding_failed", "index_failed"] {
            assert!(is_failure_reason(reason), "{reason} should be a failure");
        }
        for reason in [
            "tiny_file",
            "binary_file",
            "no_chunks",
            "file_too_large",
            "excluded_by_pattern",
            "unknown",
            "future_reason",
        ] {
            assert!(!is_failure_reason(reason), "{reason} should be a skip");
        }
    }

    #[test]
    fn only_index_failed_is_transient() {
        assert!(is_transient_reason("index_failed"));
        for reason in [
            "tiny_file",
            "binary_file",
            "no_chunks",
            "file_too_large",
            "summary_failed",
            "embedding_failed",
            "excluded_by_pattern",
            "unknown",
        ] {
            assert!(!is_transient_reason(reason), "{reason} should be settled");
        }
    }

    #[test]
    fn reportable_reasons_cover_the_union_set() {
        for reason in [
            "file_too_large",
            "binary_file",
            "tiny_file",
            "no_chunks",
            "summary_failed",
            "embedding_failed",
            "excluded_by_pattern",
            "index_failed",
        ] {
            assert!(REPORTABLE_SKIP_REASONS.contains(&reason));
        }
    }

    #[tokio::test]
    async fn over_cap_kept_excludes_legacy_and_placeholder_markers() {
        let pool = setup_test_db().await;
        let cap: u64 = 2_000;
        let stamp = format!(r#"{{"hash":"h1","file_size":4000,"max_file_bytes":{cap}}}"#);

        // Real indexed file stamped over_cap_checked: counted and listed.
        insert_file_row(
            &pool,
            "real-kept",
            "src/real.rs",
            Some("Real file summary"),
            Some(&format!(r#"{{"content_hash":"abc","over_cap_checked":{stamp}}}"#)),
        )
        .await;

        // Placeholder marker carrying a stale over_cap_checked stamp: excluded.
        insert_file_row(
            &pool,
            "placeholder-marker",
            "src/placeholder.rs",
            Some(SKIP_MARKER_CONTENT),
            Some(&format!(
                r#"{{"file_too_large":true,"over_cap_checked":{stamp}}}"#
            )),
        )
        .await;

        // Legacy pre-#37 marker whose content drifted from SKIP_MARKER_CONTENT
        // (identified only by its reason flag): must also be excluded so it is
        // never double-counted under both files_skipped and files_over_cap_kept.
        insert_file_row(
            &pool,
            "legacy-binary",
            "src/legacy.bin",
            Some("legacy drifted placeholder"),
            Some(&format!(
                r#"{{"binary_file":true,"over_cap_checked":{stamp}}}"#
            )),
        )
        .await;

        assert_eq!(count_over_cap_kept_files(&pool, "proj-1", cap).await.unwrap(), 1);
        let listed = list_over_cap_kept_files(&pool, "proj-1", cap, 10)
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, "src/real.rs");
    }
}
