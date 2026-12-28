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
/// "unreadable", "index_failed") plus reasons only a client can name:
/// "excluded_by_pattern" happens before upload, and "summary_failed" and
/// "embedding_failed" name the failed stage directly because a client
/// report has no failure_stage field. On markers those two do not exist;
/// the indexer writes "index_failed" with the stage in metadata.
pub const REPORTABLE_SKIP_REASONS: &[&str] = &[
    "file_too_large",
    "binary_file",
    "tiny_file",
    "no_chunks",
    "unreadable",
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
    /// Stored error text from marker metadata for `index_failed` and
    /// `unreadable` rows; NULL for deliberate skips and client reports.
    pub error: Option<String>,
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

/// Maximum length of error text stored on markers or surfaced on health rows.
pub const MAX_HEALTH_ERROR_CHARS: usize = 500;

/// Sanitise an indexer [`crate::error::Error`] before storing it on an
/// `index_failed` marker.
///
/// Never stores provider names, model names, upstream response bodies,
/// credentials (`?key=`, `Bearer `, tokens), or absolute host paths.
pub fn sanitise_index_error(error: &crate::error::Error, root_path: Option<&str>) -> String {
    use crate::error::Error;
    let text = match error {
        Error::Llm(msg) => classify_llm_error(msg),
        Error::LlmUnavailable(_) => "LLM provider unavailable".to_string(),
        Error::RateLimitExceeded => "LLM provider returned 429".to_string(),
        Error::Embedding(msg) => classify_embedding_error(msg),
        Error::EmbeddingUnavailable(_) => "Embedding provider unavailable".to_string(),
        Error::VectorStore(_) => "Vector store error".to_string(),
        Error::Database(_) => "Storage error".to_string(),
        _ => sanitise_error_text(&error.to_string(), root_path),
    };
    truncate_chars(&text, MAX_HEALTH_ERROR_CHARS)
}

/// Sanitise a stored marker `$.error` string before returning it on
/// `GET /projects/:id/health`.
///
/// Applied on read in addition to write-time sanitisation so pre-existing
/// markers written by older releases cannot leak credentials, upstream
/// provider responses, or absolute host paths to project viewers.
/// `"unreadable"` rows keep their `"Failed to open <rel_path>: <os error>"`
/// format intact while still stripping any host root prefix or secret tokens.
pub fn sanitise_health_row_error(
    raw: &str,
    reason: &str,
    failure_stage: Option<&str>,
    root_path: Option<&str>,
) -> String {
    let text = if reason == "unreadable" {
        redact_secrets_and_paths(raw, root_path)
    } else {
        match failure_stage {
            Some("summary") => classify_llm_error(raw),
            Some("embedding") => classify_embedding_error(raw),
            Some("vector_store") => "Vector store error".to_string(),
            Some("storage") => "Storage error".to_string(),
            _ => sanitise_error_text(raw, root_path),
        }
    };
    truncate_chars(&text, MAX_HEALTH_ERROR_CHARS)
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn extract_http_status(msg: &str) -> Option<u16> {
    let lower = msg.to_ascii_lowercase();
    for needle in [
        "returned ",
        "status ",
        "status: ",
        "status code ",
        "http ",
        "error (",
    ] {
        let mut start = 0;
        while let Some(rel) = lower[start..].find(needle) {
            let after = start + rel + needle.len();
            let digits: String = lower[after..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if digits.len() == 3 {
                if let Ok(code) = digits.parse::<u16>() {
                    if (400..=599).contains(&code) {
                        return Some(code);
                    }
                }
            }
            start = after;
        }
    }
    None
}

fn http_status_reason(code: u16) -> &'static str {
    match code {
        400 => "bad request",
        401 | 403 => "authentication failed",
        404 => "not found",
        408 | 504 => "request timed out",
        413 => "request too large",
        422 => "invalid request",
        429 => "rate limited",
        500..=599 => "server error",
        _ => "request failed",
    }
}

/// Sanitise a raw LLM provider error for non-admin callers: keep the HTTP
/// status code (when present) and a general reason, never provider names,
/// custom labels, account details, credentials, or raw upstream bodies.
pub fn sanitise_llm_status_error(msg: &str) -> String {
    if let Some(code) = extract_http_status(msg) {
        return format!(
            "LLM provider returned {code} ({})",
            http_status_reason(code)
        );
    }
    let lower = msg.to_ascii_lowercase();
    if lower.contains("rate limit") || lower.contains("retry-after") || lower.contains("429") {
        "LLM provider returned 429 (rate limited)".to_string()
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "LLM request timed out".to_string()
    } else if lower.contains("response too large") || lower.contains("response body too large") {
        "LLM response too large".to_string()
    } else if lower.contains("not valid utf-8") {
        "LLM response was not valid UTF-8".to_string()
    } else if lower.contains("no credentials") {
        "LLM provider authentication not configured".to_string()
    } else if lower.contains("failed to send")
        || lower.contains("sending request")
        || lower.contains("request failed")
        || lower.contains("connect")
        || lower.contains("dns")
        || lower.contains("transport")
    {
        "LLM request failed (transport error)".to_string()
    } else if lower.contains("failed to read") {
        "LLM response read failed".to_string()
    } else if lower.contains("unavailable")
        || lower.contains("all providers failed")
        || lower.contains("no credentialed")
    {
        "LLM provider unavailable".to_string()
    } else {
        "LLM provider error".to_string()
    }
}

/// Sanitise a raw embedding provider error for non-admin callers: keep the
/// HTTP status code (when present) and a general reason, never provider names,
/// account details, credentials, or raw upstream bodies.
pub fn sanitise_embedding_status_error(msg: &str) -> String {
    if let Some(code) = extract_http_status(msg) {
        return format!(
            "Embedding provider returned {code} ({})",
            http_status_reason(code)
        );
    }
    let lower = msg.to_ascii_lowercase();
    if lower.contains("rate limit") || lower.contains("retry-after") || lower.contains("429") {
        "Embedding provider returned 429 (rate limited)".to_string()
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "Embedding request timed out".to_string()
    } else if lower.contains("no credentials") {
        "Embedding provider authentication not configured".to_string()
    } else if lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("api key")
        || lower.contains("authentication")
        || lower.contains("permission denied")
    {
        "Embedding provider authentication failed".to_string()
    } else if lower.contains("failed to send")
        || lower.contains("sending request")
        || lower.contains("request failed")
        || lower.contains("connect")
        || lower.contains("dns")
        || lower.contains("transport")
    {
        "Embedding request failed (transport error)".to_string()
    } else if lower.contains("invalid")
        || lower.contains("context length")
        || lower.contains("token")
        || lower.contains("input")
        || lower.contains("400")
    {
        "Embedding input rejected by provider".to_string()
    } else if lower.contains("unavailable")
        || lower.contains("all providers failed")
        || lower.contains("no credentialed")
    {
        "Embedding provider unavailable".to_string()
    } else {
        "Embedding provider error".to_string()
    }
}

fn classify_provider_error_with_reason(msg: &str) -> String {
    if let Some(code) = extract_http_status(msg) {
        return format!("Provider returned {code} ({})", http_status_reason(code));
    }
    let lower = msg.to_ascii_lowercase();
    if lower.contains("rate limit") || lower.contains("retry-after") || lower.contains("429") {
        "Provider returned 429 (rate limited)".to_string()
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "Provider request timed out".to_string()
    } else if lower.contains("no credentials") {
        "Provider authentication not configured".to_string()
    } else if lower.contains("failed to send")
        || lower.contains("sending request")
        || lower.contains("request failed")
        || lower.contains("connect")
        || lower.contains("dns")
        || lower.contains("transport")
    {
        "Provider request failed (transport error)".to_string()
    } else if lower.contains("unavailable") || lower.contains("all providers failed") {
        "Provider unavailable".to_string()
    } else {
        "Provider request failed".to_string()
    }
}

fn classify_llm_error(msg: &str) -> String {
    if let Some(code) = extract_http_status(msg) {
        return format!("LLM provider returned {code}");
    }
    let lower = msg.to_ascii_lowercase();
    if lower.contains("rate limit") || lower.contains("429") {
        "LLM provider returned 429".to_string()
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "LLM request timed out".to_string()
    } else if lower.contains("response too large") || lower.contains("response body too large") {
        "LLM response too large".to_string()
    } else if lower.contains("not valid utf-8") {
        "LLM response was not valid UTF-8".to_string()
    } else if lower.contains("failed to send")
        || lower.contains("sending request")
        || lower.contains("connect")
        || lower.contains("dns")
        || lower.contains("transport")
    {
        "LLM request failed (transport error)".to_string()
    } else if lower.contains("failed to read") {
        "LLM response read failed".to_string()
    } else if lower.contains("unavailable") || lower.contains("all providers failed") {
        "LLM provider unavailable".to_string()
    } else {
        "LLM summarisation failed".to_string()
    }
}

fn classify_embedding_error(msg: &str) -> String {
    if let Some(code) = extract_http_status(msg) {
        return format!("Embedding provider returned {code}");
    }
    let lower = msg.to_ascii_lowercase();
    if lower.contains("invalid")
        || lower.contains("context length")
        || lower.contains("token")
        || lower.contains("input")
        || lower.contains("400")
    {
        "Embedding input rejected by provider".to_string()
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "Embedding request timed out".to_string()
    } else if lower.contains("unavailable") || lower.contains("all providers failed") {
        "Embedding provider unavailable".to_string()
    } else {
        "Embedding failed".to_string()
    }
}

fn contains_provider_signature(lower: &str) -> bool {
    const SIGNATURES: &[&str] = &[
        "openai",
        "openai_compat",
        "gemini",
        "anthropic",
        "claude",
        "claudecode",
        "ollama",
        "openrouter",
        "cohere",
        "mistral",
        "groq",
        "deepseek",
        "bedrock",
        "vertex",
        "generativelanguage",
        "x-goog-api-key",
        "provider returned",
        "api error (",
    ];
    SIGNATURES.iter().any(|sig| lower.contains(sig))
}

fn looks_like_provider_error(lower: &str) -> bool {
    contains_provider_signature(lower)
        || lower.contains("no credentials for provider")
        || lower.contains("deferred by upstream retry-after")
        || lower.contains("all providers failed")
        || lower.contains("rate limit exceeded")
        || lower.contains("no credentialed")
        || (lower.starts_with("no content in ") && lower.ends_with(" response"))
        || lower.starts_with("failed to parse response:")
        || (lower.starts_with("provider ")
            && (lower.contains(" error")
                || lower.contains(" failed")
                || lower.contains(" deferred")))
}

fn is_known_error_prefix(lower: &str) -> bool {
    [
        "llm error:",
        "llm provider unavailable:",
        "embedding error:",
        "embedding provider unavailable:",
        "database error:",
        "vector store error:",
        "internal error:",
        "github api error:",
        "gitlab api error:",
        "webhook error:",
        "provider ",
        "http ",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

fn sanitise_error_clause(raw: &str, root_path: Option<&str>) -> String {
    let mut trimmed = raw.trim();
    while trimmed
        .as_bytes()
        .get(..15)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"internal error:"))
    {
        trimmed = trimmed[15..].trim();
    }
    let lower = trimmed.to_ascii_lowercase();

    if lower.starts_with("llm error:")
        || lower.starts_with("llm provider unavailable:")
        || (lower.contains("llm")
            && (looks_like_provider_error(&lower)
                || extract_http_status(trimmed).is_some()
                || lower.contains("unavailable")
                || lower.contains("failed")
                || lower.contains("timeout")
                || lower.contains("timed out")
                || lower.contains("rate limit")))
    {
        return sanitise_llm_status_error(trimmed);
    }

    if lower.starts_with("embedding error:")
        || lower.starts_with("embedding provider unavailable:")
        || (lower.contains("embedding")
            && (looks_like_provider_error(&lower)
                || extract_http_status(trimmed).is_some()
                || lower.contains("unavailable")
                || lower.contains("failed")
                || lower.contains("timeout")
                || lower.contains("timed out")
                || lower.contains("rate limit")))
    {
        return sanitise_embedding_status_error(trimmed);
    }

    if lower.starts_with("vector store error:") || lower.starts_with("qdrant error:") {
        return "Vector store error".to_string();
    }
    if lower.starts_with("database error:") {
        return "Storage error".to_string();
    }

    if looks_like_provider_error(&lower) {
        return classify_provider_error_with_reason(trimmed);
    }

    if let Some(code) = extract_http_status(trimmed) {
        return format!(
            "Request failed with status {code} ({})",
            http_status_reason(code)
        );
    }

    redact_secrets_and_paths(trimmed, root_path)
}

fn sanitise_file_error_clause(clause: &str, root_path: Option<&str>) -> String {
    let trimmed = clause.trim();
    let lower = trimmed.to_ascii_lowercase();
    if is_known_error_prefix(&lower) {
        return sanitise_error_clause(trimmed, root_path);
    }
    if let Some((path_part, err_part)) = trimmed.split_once(": ") {
        let path_lower = path_part.to_ascii_lowercase();
        if !looks_like_provider_error(&path_lower) {
            return format!(
                "{}: {}",
                redact_secrets_and_paths(path_part, root_path),
                sanitise_error_clause(err_part, root_path)
            );
        }
    }
    sanitise_error_clause(trimmed, root_path)
}

/// Sanitise a job `error` string for non-admin callers on job list, detail,
/// and cancel endpoints.
///
/// Preserves high-level job context (such as an all-files-failed count and
/// relative file path) while replacing provider/upstream errors with their
/// HTTP status code (when present) and a general reason.
pub fn sanitise_job_error(raw: &str, root_path: Option<&str>) -> String {
    let trimmed = raw.trim();
    if let Some((prefix, first_err)) = trimmed.split_once("; first error: ") {
        let prefix_lower = prefix.to_ascii_lowercase();
        let is_all_failed_prefix =
            prefix_lower.starts_with("all ") || prefix_lower.starts_with("internal error: all ");
        if is_all_failed_prefix && !looks_like_provider_error(&prefix_lower) {
            let clean_prefix = redact_secrets_and_paths(prefix, root_path);
            let clean_first = sanitise_file_error_clause(first_err, root_path);
            return truncate_chars(
                &format!("{clean_prefix}; first error: {clean_first}"),
                MAX_HEALTH_ERROR_CHARS,
            );
        }
    }
    truncate_chars(
        &sanitise_error_clause(trimmed, root_path),
        MAX_HEALTH_ERROR_CHARS,
    )
}

/// Sanitise one job log line for non-admin callers on `GET /status/jobs/:id/logs`.
///
/// Benign progress and completion lines stay intact (with credentials and host
/// paths stripped); provider and upstream error lines keep the HTTP status
/// code (when present) and a general reason without provider names, account
/// details, credentials, or raw response bodies.
pub fn sanitise_job_log_message(level: &str, message: &str, root_path: Option<&str>) -> String {
    let trimmed = message.trim();

    const PAUSED_SUFFIX: &str = ". The job resumes automatically when the provider recovers.";
    if let Some(rest) = trimmed.strip_prefix("Paused: ") {
        if let Some(inner) = rest.strip_suffix(PAUSED_SUFFIX) {
            let clean = sanitise_error_clause(inner, root_path);
            return truncate_chars(
                &format!("Paused: {clean}{PAUSED_SUFFIX}"),
                MAX_HEALTH_ERROR_CHARS,
            );
        }
        if rest == "LLM/embedding providers not available" {
            return trimmed.to_string();
        }
        let clean = sanitise_error_clause(rest, root_path);
        return truncate_chars(&format!("Paused: {clean}"), MAX_HEALTH_ERROR_CHARS);
    }

    if let Some(rest) = trimmed.strip_prefix("Failed to index ") {
        let clean = sanitise_file_error_clause(rest, root_path);
        return truncate_chars(&format!("Failed to index {clean}"), MAX_HEALTH_ERROR_CHARS);
    }

    for (prefix, suffix) in [
        ("Reindex stalled: ", ""),
        ("Reindex failed: ", ""),
        ("Failed to generate summary: ", ""),
        ("Failed to queue reindex for deferred files: ", ""),
        (
            "Failed to pull latest changes: ",
            "; aborting reindex to preserve existing memories",
        ),
        (
            "Local clone is unreadable before reindex: ",
            "; aborting to preserve existing memories",
        ),
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let (inner, kept_suffix) = if !suffix.is_empty() {
                match rest.strip_suffix(suffix) {
                    Some(inner) => (inner, suffix),
                    None => (rest, ""),
                }
            } else {
                (rest, "")
            };
            let clean = sanitise_error_clause(inner, root_path);
            return truncate_chars(
                &format!("{prefix}{clean}{kept_suffix}"),
                MAX_HEALTH_ERROR_CHARS,
            );
        }
    }

    if let Some(rest) = trimmed.strip_prefix("Failed to sync metadata for ") {
        if let Some((proj, err)) = rest.split_once(": ") {
            let clean_proj = redact_secrets_and_paths(proj, root_path);
            let clean_err = sanitise_error_clause(err, root_path);
            return truncate_chars(
                &format!("Failed to sync metadata for {clean_proj}: {clean_err}"),
                MAX_HEALTH_ERROR_CHARS,
            );
        }
    }

    let is_err_or_warn = matches!(
        level.to_ascii_lowercase().as_str(),
        "error" | "warn" | "warning"
    );
    let lower = trimmed.to_ascii_lowercase();
    if is_err_or_warn
        || looks_like_provider_error(&lower)
        || lower.starts_with("llm error:")
        || lower.starts_with("llm provider unavailable:")
        || lower.starts_with("embedding error:")
        || lower.starts_with("embedding provider unavailable:")
    {
        return sanitise_job_error(trimmed, root_path);
    }

    truncate_chars(
        &redact_secrets_and_paths(trimmed, root_path),
        MAX_HEALTH_ERROR_CHARS,
    )
}

fn sanitise_error_text(raw: &str, root_path: Option<&str>) -> String {
    let mut trimmed = raw.trim();
    while trimmed
        .as_bytes()
        .get(..15)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"internal error:"))
    {
        trimmed = trimmed[15..].trim();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("llm error:")
        || lower.starts_with("llm provider unavailable:")
        || (lower.contains("llm")
            && (looks_like_provider_error(&lower)
                || extract_http_status(trimmed).is_some()
                || lower.contains("unavailable")
                || lower.contains("timeout")
                || lower.contains("timed out")
                || lower.contains("rate limit")))
    {
        return classify_llm_error(trimmed);
    }
    if lower.starts_with("embedding error:")
        || lower.starts_with("embedding provider unavailable:")
        || (lower.contains("embedding")
            && (looks_like_provider_error(&lower)
                || extract_http_status(trimmed).is_some()
                || lower.contains("unavailable")
                || lower.contains("timeout")
                || lower.contains("timed out")
                || lower.contains("rate limit")))
    {
        return classify_embedding_error(trimmed);
    }
    if lower.starts_with("vector store error:") || lower.starts_with("qdrant error:") {
        return "Vector store error".to_string();
    }
    if lower.starts_with("database error:") {
        return "Storage error".to_string();
    }
    if looks_like_provider_error(&lower) {
        return match extract_http_status(trimmed) {
            Some(code) => format!("Provider returned {code}"),
            None if lower.contains("rate limit")
                || lower.contains("retry-after")
                || lower.contains("429") =>
            {
                "Provider returned 429".to_string()
            }
            None => "Indexing failed (provider error)".to_string(),
        };
    }
    redact_secrets_and_paths(trimmed, root_path)
}

fn redact_secrets_and_paths(raw: &str, root_path: Option<&str>) -> String {
    let mut text = raw.to_string();

    // 1. Make project-rooted paths relative before general path stripping.
    if let Some(root) = root_path {
        let trimmed = root.trim_end_matches(['/', '\\']);
        if !trimmed.is_empty() {
            let with_slash = format!("{trimmed}/");
            let with_backslash = format!("{trimmed}\\");
            text = text.replace(&with_slash, "");
            text = text.replace(&with_backslash, "");
            text = text.replace(trimmed, ".");
        }
    }

    // 2. Strip query strings from any http(s) URLs so `?key=...` never leaks.
    text = strip_url_queries(&text);

    // 3. Redact `Bearer <token>` tokens (case-insensitive).
    text = redact_bearer_tokens(&text);

    // 4. Redact secret `key=<val>` / `token=<val>` / `api_key=<val>` assignments.
    text = redact_kv_secrets(&text);

    // 5. Redact common standalone API-key prefixes (`sk-`, `AIza`, `ghp_`, ...).
    text = redact_prefixed_tokens(&text);

    // 6. Collapse any remaining absolute Unix paths (`/a/b/file.md` -> `file.md`)
    //    so relocated or external host directories never leak.
    text = strip_remaining_absolute_paths(&text);

    text
}

fn is_url_delimiter(b: u8) -> bool {
    b.is_ascii_whitespace()
        || matches!(b, b')' | b']' | b'>' | b'"' | b'\'' | b',' | b';')
}

fn strip_url_queries(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = find_http_scheme(rest) {
        out.push_str(&rest[..pos]);
        let url_start = &rest[pos..];
        let url_end = url_start
            .as_bytes()
            .iter()
            .position(|&b| is_url_delimiter(b))
            .unwrap_or(url_start.len());
        let url = &url_start[..url_end];
        let without_query = url.split('?').next().unwrap_or(url);
        if let Some(scheme_end) = without_query.find("://") {
            let after_scheme = &without_query[scheme_end + 3..];
            let authority_end = after_scheme.find('/').unwrap_or(after_scheme.len());
            let authority = &after_scheme[..authority_end];
            if let Some(at) = authority.rfind('@') {
                out.push_str(&without_query[..scheme_end + 3]);
                out.push_str(&after_scheme[at + 1..]);
            } else {
                out.push_str(without_query);
            }
        } else {
            out.push_str(without_query);
        }
        rest = &url_start[url_end..];
    }
    out.push_str(rest);
    out
}

fn find_http_scheme(s: &str) -> Option<usize> {
    let lower = s.to_ascii_lowercase();
    match (lower.find("https://"), lower.find("http://")) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn redact_bearer_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(pos) = lower.find("bearer ") else {
            out.push_str(rest);
            break;
        };
        let boundary_ok = pos == 0
            || !rest.as_bytes()[pos - 1].is_ascii_alphanumeric();
        if !boundary_ok {
            out.push_str(&rest[..pos + 7]);
            rest = &rest[pos + 7..];
            continue;
        }
        out.push_str(&rest[..pos]);
        out.push_str("[redacted]");
        let after = &rest[pos + 7..];
        let trimmed = after.trim_start_matches(' ');
        let tok_end = trimmed
            .as_bytes()
            .iter()
            .position(|&b| is_url_delimiter(b))
            .unwrap_or(trimmed.len());
        rest = &trimmed[tok_end..];
    }
    out
}

fn redact_kv_secrets(input: &str) -> String {
    const KEYS: &[&str] = &[
        "api_key=",
        "apikey=",
        "access_token=",
        "auth_token=",
        "refresh_token=",
        "client_secret=",
        "password=",
        "passwd=",
        "secret=",
        "token=",
        "key=",
        "authorization=",
    ];
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let lower = rest.to_ascii_lowercase();
        let best = KEYS
            .iter()
            .filter_map(|k| lower.find(k).map(|p| (p, k.len())))
            .min_by_key(|&(p, _)| p);
        let Some((pos, klen)) = best else {
            out.push_str(rest);
            break;
        };
        let boundary_ok = pos == 0 || !rest.as_bytes()[pos - 1].is_ascii_alphanumeric();
        if !boundary_ok {
            out.push_str(&rest[..pos + klen]);
            rest = &rest[pos + klen..];
            continue;
        }
        out.push_str(&rest[..pos]);
        out.push_str("[redacted]");
        let after = &rest[pos + klen..];
        let val_end = after
            .as_bytes()
            .iter()
            .position(|&b| is_url_delimiter(b) || b == b'&')
            .unwrap_or(after.len());
        rest = &after[val_end..];
    }
    out
}

fn redact_prefixed_tokens(input: &str) -> String {
    const PREFIXES: &[&str] = &[
        "sk-", "AIza", "ghp_", "gho_", "ghs_", "glpat-", "xoxb-", "xoxp-",
    ];
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let best = PREFIXES
            .iter()
            .filter_map(|p| rest.find(p).map(|pos| (pos, p.len())))
            .min_by_key(|&(pos, _)| pos);
        let Some((pos, plen)) = best else {
            out.push_str(rest);
            break;
        };
        let boundary_ok = pos == 0 || !rest.as_bytes()[pos - 1].is_ascii_alphanumeric();
        if !boundary_ok {
            out.push_str(&rest[..pos + plen]);
            rest = &rest[pos + plen..];
            continue;
        }
        out.push_str(&rest[..pos]);
        out.push_str("[redacted]");
        let after = &rest[pos + plen..];
        let val_end = after
            .as_bytes()
            .iter()
            .position(|&b| {
                !(b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            })
            .unwrap_or(after.len());
        rest = &after[val_end..];
    }
    out
}

fn strip_remaining_absolute_paths(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Preserve `scheme://host/path` URLs intact rather than treating the
        // `//` after `:` as an absolute filesystem path.
        if i > 0 && bytes[i - 1] == b':' && bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            let mut end = i;
            while end < bytes.len() && !is_url_delimiter(bytes[end]) {
                end += 1;
            }
            out.push_str(&input[i..end]);
            i = end;
            continue;
        }
        let at_token_start = i == 0
            || bytes[i - 1].is_ascii_whitespace()
            || matches!(bytes[i - 1], b'(' | b'[' | b'"' | b'\'' | b':');
        if at_token_start && bytes[i] == b'/' {
            let mut end = i;
            while end < bytes.len()
                && !bytes[end].is_ascii_whitespace()
                && !matches!(bytes[end], b':' | b')' | b']' | b'"' | b'\'' | b',' | b';')
            {
                end += 1;
            }
            let seg = &input[i..end];
            let slash_count = seg.bytes().filter(|&b| b == b'/').count();
            if slash_count >= 2 {
                if let Some(last) = seg.rfind('/') {
                    let base = &seg[last + 1..];
                    if !base.is_empty() {
                        out.push_str(base);
                    } else {
                        out.push_str("[path]");
                    }
                    i = end;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// One page of the unindexed-file list, ordered by path.
///
/// Marker rows surface the size ($.file_size, the key issue #43 pins for
/// oversize markers and used by unreadable markers too), the job id, the
/// failure stage, and for `index_failed` / `unreadable` markers the sanitised
/// error text ($.error) when the metadata carries them; older markers
/// report NULL. The last attempt is the marker's updated_at, or the time
/// the client reported the skip.
pub async fn list_unindexed_files(
    pool: &DbPool,
    project_id: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<UnindexedFileRow>> {
    let root_path: Option<String> =
        sqlx::query_scalar("SELECT root_path FROM projects WHERE id = ?1")
            .bind(project_id)
            .fetch_optional(pool)
            .await?;

    let sql = format!(
        "SELECT path, size_bytes, reason, failure_stage, error, last_attempt, job_id, origin FROM ( \
            SELECT m.file_path AS path, \
                   CAST(json_extract(m.metadata, '$.file_size') AS INTEGER) AS size_bytes, \
                   {reason} AS reason, \
                   json_extract(m.metadata, '$.failure_stage') AS failure_stage, \
                   CASE \
                       WHEN {reason} IN ('index_failed', 'unreadable') \
                        AND json_type(m.metadata, '$.error') = 'text' \
                       THEN json_extract(m.metadata, '$.error') \
                       ELSE NULL \
                   END AS error, \
                   m.updated_at AS last_attempt, \
                   json_extract(m.metadata, '$.job_id') AS job_id, \
                   'indexer' AS origin \
            FROM memories m \
            WHERE m.project_id = ?1 AND m.source = 'file' AND m.file_path IS NOT NULL \
              AND {marker} \
            UNION ALL \
            SELECT r.file_path, r.size_bytes, r.reason, {stage}, NULL, r.reported_at, NULL, 'client' \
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
    let mut rows = sqlx::query_as::<_, UnindexedFileRow>(&sql)
        .bind(project_id)
        .bind(SKIP_MARKER_CONTENT)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    for row in &mut rows {
        if let Some(ref raw) = row.error {
            row.error = Some(sanitise_health_row_error(
                raw,
                &row.reason,
                row.failure_stage.as_deref(),
                root_path.as_deref(),
            ));
        }
    }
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
            "unreadable",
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
            "unreadable",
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
            "unreadable",
            "summary_failed",
            "embedding_failed",
            "excluded_by_pattern",
            "index_failed",
        ] {
            assert!(REPORTABLE_SKIP_REASONS.contains(&reason));
        }
    }

    #[tokio::test]
    async fn unindexed_list_surfaces_error_for_failed_and_unreadable_rows_only() {
        let pool = setup_test_db().await;
        insert_file_row(
            &pool,
            "m-failed",
            "src/broken.rs",
            Some(SKIP_MARKER_CONTENT),
            Some(
                r#"{"index_failed":true,"failure_stage":"embedding","error":"400 invalid input","job_id":"job-1"}"#,
            ),
        )
        .await;
        insert_file_row(
            &pool,
            "m-unreadable",
            "notes/secret.md",
            Some(SKIP_MARKER_CONTENT),
            Some(
                r#"{"content_hash":"abc","unreadable":true,"file_size":512,"error":"Failed to open notes/secret.md: Permission denied (os error 13)","job_id":"job-2"}"#,
            ),
        )
        .await;
        insert_file_row(
            &pool,
            "m-tiny",
            "notes/empty.md",
            Some(SKIP_MARKER_CONTENT),
            Some(
                r#"{"content_hash":"def","tiny_file":true,"error":"ignored for deliberate skips"}"#,
            ),
        )
        .await;
        upsert_reported_skips(
            &pool,
            "proj-1",
            &[ReportedSkip {
                path: "client/skip.bin".into(),
                size_bytes: Some(128),
                reason: "unreadable".into(),
            }],
        )
        .await
        .unwrap();

        // list_index_failed_paths must exclude unreadable rows (only index_failed).
        assert_eq!(
            list_index_failed_paths(&pool, "proj-1").await.unwrap(),
            vec!["src/broken.rs".to_string()]
        );

        let rows = list_unindexed_files(&pool, "proj-1", 10, 0).await.unwrap();
        assert_eq!(rows.len(), 4);

        assert_eq!(rows[0].path, "client/skip.bin");
        assert_eq!(rows[0].reason, "unreadable");
        assert_eq!(rows[0].origin, "client");
        assert_eq!(rows[0].error, None);

        assert_eq!(rows[1].path, "notes/empty.md");
        assert_eq!(rows[1].reason, "tiny_file");
        assert_eq!(rows[1].error, None);

        assert_eq!(rows[2].path, "notes/secret.md");
        assert_eq!(rows[2].reason, "unreadable");
        assert_eq!(rows[2].size_bytes, Some(512));
        assert_eq!(rows[2].failure_stage, None);
        assert_eq!(
            rows[2].error.as_deref(),
            Some("Failed to open notes/secret.md: Permission denied (os error 13)")
        );
        assert_eq!(rows[2].job_id.as_deref(), Some("job-2"));
        assert_eq!(rows[2].origin, "indexer");

        assert_eq!(rows[3].path, "src/broken.rs");
        assert_eq!(rows[3].reason, "index_failed");
        assert_eq!(rows[3].failure_stage.as_deref(), Some("embedding"));
        assert_eq!(
            rows[3].error.as_deref(),
            Some("Embedding input rejected by provider")
        );
        assert_eq!(rows[3].job_id.as_deref(), Some("job-1"));
        assert_eq!(rows[3].origin, "indexer");
    }

    #[test]
    fn health_error_sanitiser_redacts_secrets_providers_and_host_paths() {
        // Unreadable text keeps its exact relative-path message.
        assert_eq!(
            sanitise_health_row_error(
                "Failed to open notes/secret.md: Permission denied (os error 13)",
                "unreadable",
                None,
                Some("/data/projects/myproj"),
            ),
            "Failed to open notes/secret.md: Permission denied (os error 13)"
        );

        // Legacy unreadable / internal error with host root becomes relative.
        assert_eq!(
            sanitise_health_row_error(
                "Failed to open /data/projects/myproj/notes/secret.md: Permission denied (os error 13)",
                "unreadable",
                None,
                Some("/data/projects/myproj"),
            ),
            "Failed to open notes/secret.md: Permission denied (os error 13)"
        );

        // Provider HTTP error keeps only the short class, dropping provider/body/secret.
        let llm_429 = sanitise_health_row_error(
            "LLM error: Provider returned 429 Too Many Requests: {\"error\":\"OpenAI quota exceeded for sk-secret123\"}",
            "index_failed",
            Some("summary"),
            Some("/data/projects/myproj"),
        );
        assert_eq!(llm_429, "LLM provider returned 429");

        // Gemini URL with ?key= in a transport error loses URL and credential.
        let gemini_url = sanitise_health_row_error(
            "LLM error: Failed to send request: error sending request for url (https://generativelanguage.googleapis.com/v1beta/models/gemini-2.0:generateContent?key=AIzaSuperSecret)",
            "index_failed",
            Some("summary"),
            None,
        );
        assert_eq!(gemini_url, "LLM request failed (transport error)");
        assert!(!gemini_url.contains("AIza"));
        assert!(!gemini_url.to_ascii_lowercase().contains("gemini"));

        // Stage-less legacy marker with URL query, Bearer token, key=, and host path.
        let legacy = sanitise_health_row_error(
            "Failed at https://api.example.com/v1/run?key=abc-secret with Bearer tok-999 and api_key=xyz on /host/private/dir/doc.md",
            "index_failed",
            Some("other"),
            Some("/other/root"),
        );
        for forbidden in [
            "abc-secret",
            "key=",
            "tok-999",
            "Bearer ",
            "api_key=",
            "xyz",
            "/host/private/dir",
        ] {
            assert!(
                !legacy.contains(forbidden),
                "sanitised error leaked {forbidden:?}: {legacy}"
            );
        }
        assert!(
            legacy.contains("https://api.example.com/v1/run"),
            "expected URL path preserved without mangling: {legacy}"
        );
        assert!(legacy.contains("doc.md"), "expected filename kept: {legacy}");

        // Underscore-prefixed env var secrets (*_KEY=, *_TOKEN=, *_SECRET=) are
        // redacted while ordinary words like `monkey=banana` stay intact.
        let env_secrets = sanitise_health_row_error(
            "env GOOGLE_API_KEY=g-secret-1 FOLD_TOKEN=f-tok-2 MY_SECRET=s-3 monkey=banana",
            "index_failed",
            Some("other"),
            None,
        );
        for forbidden in ["g-secret-1", "f-tok-2", "s-3", "API_KEY=", "TOKEN=", "SECRET="] {
            assert!(
                !env_secrets.contains(forbidden),
                "sanitised error leaked {forbidden:?}: {env_secrets}"
            );
        }
        assert!(
            env_secrets.contains("monkey=banana"),
            "ordinary word ending in key= must not be redacted: {env_secrets}"
        );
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

    #[test]
    fn job_and_status_error_sanitisers_keep_status_and_reason_without_provider_detail() {
        assert_eq!(
            sanitise_llm_status_error(
                "Provider returned 429 Too Many Requests: Gemini dunning decision is deny for projects/12345"
            ),
            "LLM provider returned 429 (rate limited)"
        );
        assert_eq!(
            sanitise_llm_status_error(
                "Provider returned 401 Unauthorized: Invalid API key for billing-account"
            ),
            "LLM provider returned 401 (authentication failed)"
        );
        assert_eq!(
            sanitise_llm_status_error(
                "Provider team-alpha deferred by upstream Retry-After for 600s more"
            ),
            "LLM provider returned 429 (rate limited)"
        );
        assert_eq!(
            sanitise_llm_status_error("No credentials for provider team-alpha"),
            "LLM provider authentication not configured"
        );
        assert_eq!(
            sanitise_embedding_status_error(
                "Provider error: Gemini error (503): service overloaded for projects/999"
            ),
            "Embedding provider returned 503 (server error)"
        );
        assert_eq!(
            sanitise_embedding_status_error(
                "Provider error: Gemini batch error (400): input too large for openai-proxy"
            ),
            "Embedding provider returned 400 (bad request)"
        );
        assert_eq!(
            sanitise_embedding_status_error(
                "Provider error: OpenAI error: Incorrect API key provided for org-123"
            ),
            "Embedding provider authentication failed"
        );
        assert_eq!(
            sanitise_embedding_status_error("Embedding provider probe timed out after 10s"),
            "Embedding request timed out"
        );
        assert_eq!(
            sanitise_job_error(
                "Qdrant error: connection refused to http://10.0.0.5:6334",
                None,
            ),
            "Vector store error"
        );

        // All-files-failed job error keeps count and relative path while hiding
        // the upstream provider name, account details, and credentials.
        let all_failed = sanitise_job_error(
            "Internal error: All 3 files that needed indexing failed; first error: docs/guide.md: LLM error: Provider returned 429 Too Many Requests: Gemini quota exceeded key=abc-secret",
            Some("/data/repos/app"),
        );
        assert_eq!(
            all_failed,
            "Internal error: All 3 files that needed indexing failed; first error: docs/guide.md: LLM provider returned 429 (rate limited)"
        );

        // Crafted provider text after `; first error: ` cannot smuggle a provider
        // name through the file-path split.
        let crafted = sanitise_job_error(
            "All 1 files failed; first error: Gemini API: secret billing account",
            None,
        );
        assert!(!crafted.to_ascii_lowercase().contains("gemini"));
        assert!(!crafted.contains("secret billing"));

        // Provider error body containing `; first error: ` cannot smuggle
        // upstream text through the all-files-failed prefix split.
        let spoofed_split = sanitise_job_error(
            "LLM error: Provider returned 500: Gemini batch failed; first error: key=abc-secret",
            None,
        );
        assert_eq!(spoofed_split, "LLM provider returned 500 (server error)");

        // Custom provider labels in LLM/provider errors are never echoed.
        let custom_label = sanitise_job_error(
            "Provider team-billing deferred by upstream Retry-After for 900s more",
            None,
        );
        assert_eq!(custom_label, "Provider returned 429 (rate limited)");
        assert!(!custom_label.contains("team-billing"));

        // Job log lines keep relative file paths, progress lines, and guard
        // refusals intact while sanitising provider errors and URL credentials.
        assert_eq!(
            sanitise_job_log_message(
                "error",
                "Failed to index src/lib.rs: LLM error: Provider returned 403 Forbidden: OpenAI key revoked for org-123",
                Some("/data/repos/app"),
            ),
            "Failed to index src/lib.rs: LLM provider returned 403 (authentication failed)"
        );
        assert_eq!(
            sanitise_job_log_message(
                "warn",
                "Paused: LLM provider unavailable: Provider returned 503 Service Unavailable: Anthropic overloaded. The job resumes automatically when the provider recovers.",
                None,
            ),
            "Paused: LLM provider returned 503 (server error). The job resumes automatically when the provider recovers."
        );
        assert_eq!(
            sanitise_job_log_message(
                "info",
                "Scanning files and generating embeddings...",
                Some("/data/repos/app"),
            ),
            "Scanning files and generating embeddings..."
        );
        assert_eq!(
            sanitise_job_log_message(
                "warn",
                "Skipped: the in-place vector heal was not started because the embedding provider is failing. Nothing was re-embedded; it is reconsidered on the next attempt.",
                None,
            ),
            "Skipped: the in-place vector heal was not started because the embedding provider is failing. Nothing was re-embedded; it is reconsidered on the next attempt."
        );
        assert_eq!(
            sanitise_job_log_message(
                "error",
                "Failed to pull latest changes: https://x-access-token:secret-val@github.com/org/repo.git unreachable; aborting reindex to preserve existing memories",
                None,
            ),
            "Failed to pull latest changes: https://github.com/org/repo.git unreachable; aborting reindex to preserve existing memories"
        );
        // Provider errors logged even at info level are still sanitised.
        assert_eq!(
            sanitise_job_log_message(
                "info",
                "OpenAI returned 502 Bad Gateway: internal proxy detail",
                None,
            ),
            "Provider returned 502 (server error)"
        );

        // Stage-less health markers and fallback sanitise_index_error paths
        // hide custom provider labels and *Unavailable prefixes.
        for (raw, expected) in [
            (
                "Provider team-billing deferred by upstream Retry-After for 600s more",
                "Provider returned 429",
            ),
            (
                "Internal error: Provider team-billing deferred by upstream Retry-After for 600s more",
                "Provider returned 429",
            ),
            (
                "No credentials for provider team-billing",
                "Indexing failed (provider error)",
            ),
            (
                "No content in team-billing response",
                "Indexing failed (provider error)",
            ),
            (
                "Failed to parse response: {\"account\":\"acme-org\"}",
                "Indexing failed (provider error)",
            ),
            (
                "LLM provider unavailable: Provider team-billing error: billing denied",
                "LLM provider unavailable",
            ),
            (
                "Embedding provider unavailable: Provider team-emb returned 403 Forbidden: key revoked",
                "Embedding provider returned 403",
            ),
        ] {
            let health_clean = sanitise_health_row_error(raw, "index_failed", None, None);
            assert_eq!(health_clean, expected, "raw={raw}");
            assert!(!health_clean.contains("team-billing"));
            assert!(!health_clean.contains("team-emb"));
            assert!(!health_clean.contains("acme-org"));

            let index_clean =
                sanitise_index_error(&crate::error::Error::Internal(raw.to_string()), None);
            assert_eq!(index_clean, expected, "index_error raw={raw}");
        }
    }
}
