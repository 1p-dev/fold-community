//! Memory database queries.
//!
//! Memories are the core knowledge units in Fold - they can represent
//! code files, sessions, specs, decisions, tasks, commits, PRs, and general notes.

use crate::models::SKIP_MARKER_REASONS;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;

use super::DbPool;

// ============================================================================
// Types
// ============================================================================

/// Memory type enumeration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryType {
    Codebase,
    Session,
    Spec,
    Decision,
    Task,
    General,
    Commit,
    Pr,
}

impl MemoryType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Codebase => "codebase",
            Self::Session => "session",
            Self::Spec => "spec",
            Self::Decision => "decision",
            Self::Task => "task",
            Self::General => "general",
            Self::Commit => "commit",
            Self::Pr => "pr",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "codebase" => Some(Self::Codebase),
            "session" => Some(Self::Session),
            "spec" => Some(Self::Spec),
            "decision" => Some(Self::Decision),
            "task" => Some(Self::Task),
            "general" => Some(Self::General),
            "commit" => Some(Self::Commit),
            "pr" => Some(Self::Pr),
            _ => None,
        }
    }

    pub fn all() -> &'static [Self] {
        &[
            Self::Codebase,
            Self::Session,
            Self::Spec,
            Self::Decision,
            Self::Task,
            Self::General,
            Self::Commit,
            Self::Pr,
        ]
    }
}

/// Metadata sync source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncSource {
    Fold,
    GitHub,
    GitLab,
}

impl SyncSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Fold => "fold",
            Self::GitHub => "github",
            Self::GitLab => "gitlab",
        }
    }
}

/// Memory record from the database.
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct Memory {
    pub id: String,
    pub project_id: String,
    /// Human-readable slug for agent memories
    pub slug: Option<String>,

    #[sqlx(rename = "type")]
    pub memory_type: String,
    /// Source of the memory: 'agent', 'file', 'git'
    pub source: Option<String>,
    pub title: Option<String>,
    /// Content is stored externally (filesystem or source file).
    /// This field is nullable in the database.
    pub content: Option<String>,
    pub content_hash: Option<String>,
    /// Where content is stored: 'filesystem' or 'source_file'
    pub content_storage: Option<String>,

    // Source info (for codebase type)
    pub file_path: Option<String>,
    pub language: Option<String>,
    pub git_branch: Option<String>,
    pub git_commit_sha: Option<String>,
    #[sqlx(default)]
    pub line_start: Option<i32>,
    #[sqlx(default)]
    pub line_end: Option<i32>,

    // For commit type
    pub summary_file_path: Option<String>,

    // Metadata repo sync status
    pub metadata_repo_synced_at: Option<String>,
    pub metadata_repo_commit_sha: Option<String>,
    pub metadata_repo_file_path: Option<String>,
    pub synced_from: Option<String>,

    // Metadata
    pub author: Option<String>,
    pub keywords: Option<String>, // JSON array
    pub tags: Option<String>,     // JSON array
    #[sqlx(default)]
    pub context: Option<String>,
    #[sqlx(default)]
    pub status: Option<String>,
    #[sqlx(default)]
    pub assignee: Option<String>,
    #[sqlx(default)]
    pub metadata: Option<String>,

    // Usage tracking
    #[sqlx(default)]
    pub retrieval_count: Option<i32>,
    #[sqlx(default)]
    pub last_accessed: Option<String>,

    pub created_at: String,
    pub updated_at: String,
}

impl Memory {
    /// Get the memory type as enum.
    pub fn memory_type_enum(&self) -> Option<MemoryType> {
        MemoryType::from_str(&self.memory_type)
    }

    /// Parse keywords JSON into a vector.
    pub fn keywords_vec(&self) -> Vec<String> {
        self.keywords
            .as_ref()
            .and_then(|k| serde_json::from_str(k).ok())
            .unwrap_or_default()
    }

    /// Parse tags JSON into a vector.
    pub fn tags_vec(&self) -> Vec<String> {
        self.tags
            .as_ref()
            .and_then(|t| serde_json::from_str(t).ok())
            .unwrap_or_default()
    }
}

/// Input for creating a new memory.
#[derive(Debug, Clone)]
pub struct CreateMemory {
    pub id: String,
    pub project_id: String,
    pub memory_type: MemoryType,
    /// Source of the memory: agent, file, git
    pub source: Option<crate::models::MemorySource>,
    pub title: Option<String>,
    /// Content is stored externally, not in SQLite.
    /// This is kept for backwards compatibility but should be None.
    pub content: Option<String>,
    pub content_hash: Option<String>,
    /// Where content is stored: 'filesystem' or 'source_file'
    pub content_storage: String,
    pub file_path: Option<String>,
    pub language: Option<String>,
    pub git_branch: Option<String>,
    pub git_commit_sha: Option<String>,
    pub author: Option<String>,
    pub keywords: Option<Vec<String>>,
    pub tags: Option<Vec<String>>,
}

/// Input for updating a memory.
#[derive(Debug, Clone, Default)]
pub struct UpdateMemory {
    pub title: Option<String>,
    pub content: Option<String>,
    pub content_hash: Option<String>,
    pub git_branch: Option<String>,
    pub git_commit_sha: Option<String>,
    pub author: Option<String>,
    pub keywords: Option<Vec<String>>,
    pub tags: Option<Vec<String>>,
}

/// Sort field for memory queries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MemorySortField {
    #[default]
    UpdatedAt,
    CreatedAt,
    Title,
}

impl MemorySortField {
    pub fn as_column(&self) -> &'static str {
        match self {
            Self::UpdatedAt => "updated_at",
            Self::CreatedAt => "created_at",
            Self::Title => "title",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "updated_at" => Some(Self::UpdatedAt),
            "created_at" => Some(Self::CreatedAt),
            "title" => Some(Self::Title),
            _ => None,
        }
    }
}

/// Sort direction for memory queries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SortDirection {
    Asc,
    #[default]
    Desc,
}

impl SortDirection {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Asc => "ASC",
            Self::Desc => "DESC",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "asc" => Some(Self::Asc),
            "desc" => Some(Self::Desc),
            _ => None,
        }
    }
}

/// Filter options for listing memories.
#[derive(Debug, Clone, Default)]
pub struct MemoryFilter {
    pub project_id: Option<String>,
    /// Filter by multiple project IDs (for cross-project queries)
    pub project_ids: Option<Vec<String>>,
    pub memory_type: Option<MemoryType>,
    pub memory_types: Option<Vec<MemoryType>>,
    /// Filter by source (agent, file, git)
    pub source: Option<crate::models::MemorySource>,
    pub author: Option<String>,
    pub file_path_prefix: Option<String>,
    pub tag: Option<String>,
    pub search_query: Option<String>,
    /// Filter by created_at >= this date (ISO 8601 format)
    pub created_after: Option<String>,
    /// Filter by created_at <= this date (ISO 8601 format)
    pub created_before: Option<String>,
    /// Filter by updated_at >= this date (ISO 8601 format)
    pub updated_after: Option<String>,
    /// Filter by updated_at <= this date (ISO 8601 format)
    pub updated_before: Option<String>,
    /// Sort field (default: updated_at)
    pub sort_by: Option<MemorySortField>,
    /// Sort direction (default: desc)
    pub sort_dir: Option<SortDirection>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// Update for metadata repo sync status.
#[derive(Debug, Clone)]
pub struct MetadataSyncUpdate {
    pub synced_at: String,
    pub commit_sha: String,
    pub file_path: String,
    pub source: SyncSource,
}

// ============================================================================
// Queries
// ============================================================================

/// Create a new memory.
pub async fn create_memory(pool: &DbPool, input: CreateMemory) -> Result<Memory> {
    let keywords_json = input
        .keywords
        .map(|k| serde_json::to_string(&k).unwrap_or_default());
    let tags_json = input
        .tags
        .map(|t| serde_json::to_string(&t).unwrap_or_default());
    let source_str = input.source.map(|s| s.as_str().to_string());

    sqlx::query_as::<_, Memory>(
        r#"
        INSERT INTO memories (
            id, project_id, type, source, title, content, content_hash, content_storage,
            file_path, language, git_branch, git_commit_sha, author, keywords, tags
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        RETURNING *
        "#,
    )
    .bind(&input.id)
    .bind(&input.project_id)
    .bind(input.memory_type.as_str())
    .bind(&source_str)
    .bind(&input.title)
    .bind(&input.content)
    .bind(&input.content_hash)
    .bind(&input.content_storage)
    .bind(&input.file_path)
    .bind(&input.language)
    .bind(&input.git_branch)
    .bind(&input.git_commit_sha)
    .bind(&input.author)
    .bind(&keywords_json)
    .bind(&tags_json)
    .fetch_one(pool)
    .await
    .map_err(|e| match e {
        sqlx::Error::Database(ref db_err) if db_err.is_unique_violation() => {
            Error::AlreadyExists(format!("Memory already exists: {}", input.id))
        }
        _ => Error::Database(e),
    })
}

/// Get a memory by ID.
pub async fn get_memory(pool: &DbPool, id: &str) -> Result<Memory> {
    sqlx::query_as::<_, Memory>("SELECT * FROM memories WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Memory not found: {}", id)))
}

/// Get a memory by ID (optional).
pub async fn get_memory_optional(pool: &DbPool, id: &str) -> Result<Option<Memory>> {
    sqlx::query_as::<_, Memory>("SELECT * FROM memories WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(Error::Database)
}

/// Get a memory by content hash.
/// Uses idx_memories_content_hash index.
pub async fn get_memory_by_hash(
    pool: &DbPool,
    project_id: &str,
    content_hash: &str,
) -> Result<Option<Memory>> {
    sqlx::query_as::<_, Memory>(
        r#"
        SELECT * FROM memories
        WHERE project_id = ? AND content_hash = ?
        "#,
    )
    .bind(project_id)
    .bind(content_hash)
    .fetch_optional(pool)
    .await
    .map_err(Error::Database)
}

/// Get a codebase memory by file path.
/// Uses idx_memories_file index.
pub async fn get_memory_by_file_path(
    pool: &DbPool,
    project_id: &str,
    file_path: &str,
) -> Result<Option<Memory>> {
    sqlx::query_as::<_, Memory>(
        r#"
        SELECT * FROM memories
        WHERE project_id = ? AND file_path = ?
        "#,
    )
    .bind(project_id)
    .bind(file_path)
    .fetch_optional(pool)
    .await
    .map_err(Error::Database)
}

/// Get all memories for a file path (summary + chunk memories).
/// Uses idx_memories_file index.
pub async fn get_memories_by_file_path(
    pool: &DbPool,
    project_id: &str,
    file_path: &str,
) -> Result<Vec<Memory>> {
    sqlx::query_as::<_, Memory>(
        r#"
        SELECT * FROM memories
        WHERE project_id = ? AND file_path = ?
        ORDER BY line_start ASC NULLS FIRST
        "#,
    )
    .bind(project_id)
    .bind(file_path)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// Delete all memories for a file path. Returns the IDs of deleted memories
/// so callers can clean up Qdrant vectors.
pub async fn delete_memories_by_file_path(
    pool: &DbPool,
    project_id: &str,
    file_path: &str,
) -> Result<Vec<String>> {
    let rows: Vec<(String,)> = sqlx::query_as(
        r#"
        DELETE FROM memories
        WHERE project_id = ? AND file_path = ?
        RETURNING id
        "#,
    )
    .bind(project_id)
    .bind(file_path)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)?;

    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// Delete a file path's `source = 'file'` memories EXCEPT an `index_failed`
/// marker.
///
/// The per-file re-attempt and skip-marker paths use this instead of
/// [`delete_memories_by_file_path`]. Non-`file` rows (such as `fold/*.md`
/// agent memories or agent/git memories referencing a path) are never
/// deleted here. The `index_failed` marker is the durable record that
/// the file is a known failure (issue #48): the pre-walk snapshot reads it
/// to tell inherited failures from new ones. Deleting it at the start of a
/// re-attempt opens a hole — an attempt interrupted before any outcome is
/// written (container restart, provider stall) strips the marker, and the
/// next job re-buys LLM work for a failure it knew about a minute earlier.
/// So the marker stays until the re-attempt resolves: success upserts the
/// real rows over the marker's deterministic id, failure rewrites the
/// marker in place. Returns the IDs of deleted rows for Qdrant cleanup;
/// the kept marker carries no vector (issue #37), so keeping the row
/// leaves no stale points behind.
pub async fn delete_memories_by_file_path_except_index_failed(
    pool: &DbPool,
    project_id: &str,
    file_path: &str,
) -> Result<Vec<String>> {
    let rows: Vec<(String,)> = sqlx::query_as(
        r#"
        DELETE FROM memories
        WHERE project_id = ? AND file_path = ?
          AND source = 'file'
          AND COALESCE(json_extract(metadata, '$.index_failed'), 0) != 1
        RETURNING id
        "#,
    )
    .bind(project_id)
    .bind(file_path)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)?;

    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// Update a memory.
pub async fn update_memory(pool: &DbPool, id: &str, input: UpdateMemory) -> Result<Memory> {
    let mut updates = Vec::new();
    let mut bindings: Vec<Option<String>> = Vec::new();

    if let Some(title) = input.title {
        updates.push("title = ?");
        bindings.push(Some(title));
    }
    if let Some(content) = input.content {
        updates.push("content = ?");
        bindings.push(Some(content));
    }
    if let Some(hash) = input.content_hash {
        updates.push("content_hash = ?");
        bindings.push(Some(hash));
    }
    if let Some(branch) = input.git_branch {
        updates.push("git_branch = ?");
        bindings.push(Some(branch));
    }
    if let Some(sha) = input.git_commit_sha {
        updates.push("git_commit_sha = ?");
        bindings.push(Some(sha));
    }
    if let Some(author) = input.author {
        updates.push("author = ?");
        bindings.push(Some(author));
    }
    if let Some(keywords) = input.keywords {
        updates.push("keywords = ?");
        bindings.push(Some(serde_json::to_string(&keywords)?));
    }
    if let Some(tags) = input.tags {
        updates.push("tags = ?");
        bindings.push(Some(serde_json::to_string(&tags)?));
    }

    if updates.is_empty() {
        return get_memory(pool, id).await;
    }

    updates.push("updated_at = datetime('now')");

    let query = format!(
        "UPDATE memories SET {} WHERE id = ? RETURNING *",
        updates.join(", ")
    );

    let mut q = sqlx::query_as::<_, Memory>(&query);
    for binding in &bindings {
        q = q.bind(binding);
    }
    q = q.bind(id);

    q.fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Memory not found: {}", id)))
}

/// Update memory content and hash.
pub async fn update_memory_content(
    pool: &DbPool,
    id: &str,
    content: &str,
    content_hash: &str,
) -> Result<Memory> {
    sqlx::query_as::<_, Memory>(
        r#"
        UPDATE memories SET
            content = ?,
            content_hash = ?,
            updated_at = datetime('now')
        WHERE id = ?
        RETURNING *
        "#,
    )
    .bind(content)
    .bind(content_hash)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("Memory not found: {}", id)))
}

/// Update metadata repo sync status.
pub async fn update_memory_sync_status(
    pool: &DbPool,
    id: &str,
    update: MetadataSyncUpdate,
) -> Result<Memory> {
    sqlx::query_as::<_, Memory>(
        r#"
        UPDATE memories SET
            metadata_repo_synced_at = ?,
            metadata_repo_commit_sha = ?,
            metadata_repo_file_path = ?,
            synced_from = ?,
            updated_at = datetime('now')
        WHERE id = ?
        RETURNING *
        "#,
    )
    .bind(&update.synced_at)
    .bind(&update.commit_sha)
    .bind(&update.file_path)
    .bind(update.source.as_str())
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("Memory not found: {}", id)))
}

/// Delete a memory.
pub async fn delete_memory(pool: &DbPool, id: &str) -> Result<()> {
    let result = sqlx::query("DELETE FROM memories WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;

    if result.rows_affected() == 0 {
        return Err(Error::NotFound(format!("Memory not found: {}", id)));
    }

    Ok(())
}

/// Delete memories by project.
pub async fn delete_memories_by_project(pool: &DbPool, project_id: &str) -> Result<u64> {
    let result = sqlx::query("DELETE FROM memories WHERE project_id = ?")
        .bind(project_id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

/// List memories with filters.
/// Uses various indexes based on filter parameters.
pub async fn list_memories(pool: &DbPool, filter: MemoryFilter) -> Result<Vec<Memory>> {
    let mut conditions: Vec<String> = Vec::new();
    let mut bindings: Vec<String> = Vec::new();

    if let Some(project_id) = &filter.project_id {
        conditions.push("project_id = ?".to_string());
        bindings.push(project_id.clone());
    }

    // Handle multiple project IDs (for cross-project queries)
    if let Some(project_ids) = &filter.project_ids {
        if !project_ids.is_empty() {
            let placeholders: Vec<&str> = project_ids.iter().map(|_| "?").collect();
            conditions.push(format!("project_id IN ({})", placeholders.join(", ")));
            for id in project_ids {
                bindings.push(id.clone());
            }
        }
    }

    if let Some(memory_type) = &filter.memory_type {
        conditions.push("type = ?".to_string());
        bindings.push(memory_type.as_str().to_string());
    }

    if let Some(types) = &filter.memory_types {
        if !types.is_empty() {
            let placeholders: Vec<&str> = types.iter().map(|_| "?").collect();
            conditions.push(format!("type IN ({})", placeholders.join(", ")));
            for t in types {
                bindings.push(t.as_str().to_string());
            }
        }
    }

    if let Some(source) = &filter.source {
        conditions.push("source = ?".to_string());
        bindings.push(source.as_str().to_string());
    }

    if let Some(author) = &filter.author {
        conditions.push("author = ?".to_string());
        bindings.push(author.clone());
    }

    if let Some(prefix) = &filter.file_path_prefix {
        conditions.push("file_path LIKE ?".to_string());
        bindings.push(format!("{}%", prefix));
    }

    if let Some(tag) = &filter.tag {
        // JSON contains check for SQLite
        conditions.push("tags LIKE ?".to_string());
        bindings.push(format!("%\"{}%", tag));
    }

    if let Some(search) = &filter.search_query {
        conditions.push("(title LIKE ? OR content LIKE ?)".to_string());
        let pattern = format!("%{}%", search);
        bindings.push(pattern.clone());
        bindings.push(pattern);
    }

    // Date filters
    if let Some(created_after) = &filter.created_after {
        conditions.push("created_at >= ?".to_string());
        bindings.push(created_after.clone());
    }
    if let Some(created_before) = &filter.created_before {
        conditions.push("created_at <= ?".to_string());
        bindings.push(created_before.clone());
    }
    if let Some(updated_after) = &filter.updated_after {
        conditions.push("updated_at >= ?".to_string());
        bindings.push(updated_after.clone());
    }
    if let Some(updated_before) = &filter.updated_before {
        conditions.push("updated_at <= ?".to_string());
        bindings.push(updated_before.clone());
    }

    let where_clause = if conditions.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conditions.join(" AND "))
    };

    // Sorting
    let sort_field = filter.sort_by.unwrap_or_default().as_column();
    let sort_dir = filter.sort_dir.unwrap_or_default().as_str();

    let limit = filter.limit.unwrap_or(100);
    let offset = filter.offset.unwrap_or(0);

    let query = format!(
        r#"
        SELECT * FROM memories
        {}
        ORDER BY {} {}
        LIMIT ? OFFSET ?
        "#,
        where_clause, sort_field, sort_dir
    );

    let mut q = sqlx::query_as::<_, Memory>(&query);
    for binding in &bindings {
        q = q.bind(binding);
    }
    q = q.bind(limit).bind(offset);

    q.fetch_all(pool).await.map_err(Error::Database)
}

/// List every memory ID in a project's date range.
///
/// Semantic search uses this unbounded ID set as a Qdrant candidate filter so
/// date-restricted results are selected before vector top-K truncation.
pub async fn list_memory_ids_by_date_range(
    pool: &DbPool,
    project_id: &str,
    created_after: Option<&str>,
    created_before: Option<&str>,
    updated_after: Option<&str>,
    updated_before: Option<&str>,
) -> Result<Vec<String>> {
    let mut conditions = vec!["project_id = ?".to_string()];
    let mut bindings = vec![project_id.to_string()];

    for (column, operator, value) in [
        ("created_at", ">=", created_after),
        ("created_at", "<=", created_before),
        ("updated_at", ">=", updated_after),
        ("updated_at", "<=", updated_before),
    ] {
        if let Some(value) = value {
            conditions.push(format!("datetime({column}) {operator} datetime(?)"));
            bindings.push(value.to_string());
        }
    }

    let query = format!(
        "SELECT id FROM memories WHERE {} ORDER BY id",
        conditions.join(" AND ")
    );
    let mut q = sqlx::query_scalar::<_, String>(&query);
    for binding in bindings {
        q = q.bind(binding);
    }

    q.fetch_all(pool).await.map_err(Error::Database)
}

/// List memories for a project.
/// Uses idx_memories_project index.
pub async fn list_project_memories(
    pool: &DbPool,
    project_id: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<Memory>> {
    sqlx::query_as::<_, Memory>(
        r#"
        SELECT * FROM memories
        WHERE project_id = ?
        ORDER BY updated_at DESC
        LIMIT ? OFFSET ?
        "#,
    )
    .bind(project_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// List memories by type for a project.
/// Uses idx_memories_type index (project_id, type).
pub async fn list_project_memories_by_type(
    pool: &DbPool,
    project_id: &str,
    memory_type: MemoryType,
    limit: i64,
    offset: i64,
) -> Result<Vec<Memory>> {
    sqlx::query_as::<_, Memory>(
        r#"
        SELECT * FROM memories
        WHERE project_id = ? AND type = ?
        ORDER BY updated_at DESC
        LIMIT ? OFFSET ?
        "#,
    )
    .bind(project_id)
    .bind(memory_type.as_str())
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// List codebase memories for a project.
/// Uses idx_memories_file index (project_id, file_path).
pub async fn list_project_files(
    pool: &DbPool,
    project_id: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<Memory>> {
    sqlx::query_as::<_, Memory>(
        r#"
        SELECT * FROM memories
        WHERE project_id = ? AND type = 'codebase'
        ORDER BY file_path ASC
        LIMIT ? OFFSET ?
        "#,
    )
    .bind(project_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// Count memories for a project.
pub async fn count_project_memories(pool: &DbPool, project_id: &str) -> Result<i64> {
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM memories WHERE project_id = ?")
        .bind(project_id)
        .fetch_one(pool)
        .await?;
    Ok(count)
}

/// Count indexer skip markers (files seen but not indexed) by reason.
///
/// Returns (reason, count) pairs over [`SKIP_MARKER_REASONS`]. The CASE and
/// the WHERE are generated from that one list, so a reason added to the
/// indexer cannot be left out of the numbers an operator reads.
pub async fn count_skipped_files_by_reason(
    pool: &DbPool,
    project_id: &str,
) -> Result<Vec<(String, i64)>> {
    let cases: String = SKIP_MARKER_REASONS
        .iter()
        .map(|reason| format!("WHEN json_extract(metadata, '$.{reason}') = 1 THEN '{reason}' "))
        .collect();
    let tests: Vec<String> = SKIP_MARKER_REASONS
        .iter()
        .map(|reason| format!("json_extract(metadata, '$.{reason}') = 1"))
        .collect();

    // Reasons are compile-time literals from SKIP_MARKER_REASONS, never
    // user input; project_id stays bound.
    let sql = format!(
        "SELECT CASE {cases}ELSE 'unknown' END AS reason, COUNT(*)
         FROM memories
         WHERE project_id = ? AND ({tests})
         GROUP BY reason",
        cases = cases,
        tests = tests.join(" OR "),
    );

    let rows: Vec<(String, i64)> = sqlx::query_as(&sql)
        .bind(project_id)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Distinct file paths whose file-source rows carry an `index_version`
/// stamp older than `current` but not 0 (0 is an explicit rebuild request).
/// Change detection skips such files on purpose because rebuilds are
/// opt-in (issue #42); this count shows operators how many files a force
/// reindex would bring up to the current format.
pub async fn count_stale_format_files(
    pool: &DbPool,
    project_id: &str,
    current: u32,
) -> Result<i64> {
    let count: i64 = sqlx::query_scalar(
        r#"
        SELECT COUNT(DISTINCT file_path) FROM memories
        WHERE project_id = ?
          AND source = 'file'
          AND file_path IS NOT NULL
          AND json_extract(metadata, '$.index_version') IS NOT NULL
          AND json_extract(metadata, '$.index_version') > 0
          AND json_extract(metadata, '$.index_version') < ?
        "#,
    )
    .bind(project_id)
    .bind(current as i64)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

/// Count memories for multiple projects in a single query.
/// Returns a map of project_id -> count.
pub async fn count_memories_batch(
    pool: &DbPool,
    project_ids: &[String],
) -> Result<std::collections::HashMap<String, u32>> {
    if project_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }

    // Build IN clause with positional params
    let placeholders: Vec<&str> = project_ids.iter().map(|_| "?").collect();
    let sql = format!(
        "SELECT project_id, COUNT(*) as cnt FROM memories WHERE project_id IN ({}) GROUP BY project_id",
        placeholders.join(", ")
    );

    let mut query = sqlx::query_as::<_, (String, i64)>(&sql);
    for id in project_ids {
        query = query.bind(id);
    }

    let rows = query.fetch_all(pool).await?;
    Ok(rows.into_iter().map(|(id, cnt)| (id, cnt as u32)).collect())
}

/// Count memories by type for a project.
pub async fn count_project_memories_by_type(
    pool: &DbPool,
    project_id: &str,
    memory_type: MemoryType,
) -> Result<i64> {
    let (count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM memories WHERE project_id = ? AND type = ?")
            .bind(project_id)
            .bind(memory_type.as_str())
            .fetch_one(pool)
            .await?;
    Ok(count)
}

/// Count memories by source for a project.
pub async fn count_project_memories_by_source(
    pool: &DbPool,
    project_id: &str,
    source: &str,
) -> Result<i64> {
    let (count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM memories WHERE project_id = ? AND source = ?")
            .bind(project_id)
            .bind(source)
            .fetch_one(pool)
            .await?;
    Ok(count)
}

/// Count distinct file paths indexed for a project.
///
/// Only `source = 'file'` rows — the same population orphan cleanup
/// maintains and the filesystem estimate walks. Agent, git, and session
/// memories also carry file paths (including long-deleted files) and are
/// never cleaned up, so counting them inflates this stat past the number
/// of indexable files on disk (#32).
pub async fn count_distinct_indexed_files(pool: &DbPool, project_id: &str) -> Result<i64> {
    let (count,): (i64,) = sqlx::query_as(
        "SELECT COUNT(DISTINCT file_path) FROM memories WHERE project_id = ? AND file_path IS NOT NULL AND source = 'file'",
    )
    .bind(project_id)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

/// List all distinct file paths that have file-source memories for a project.
///
/// Used by orphan cleanup after a full reindex: paths present here but
/// absent from the walk belong to deleted, renamed, or newly-excluded
/// files. Only `source = 'file'` rows — agent, git, and session memories
/// are never cleanup candidates.
pub async fn list_distinct_indexed_file_paths(
    pool: &DbPool,
    project_id: &str,
) -> Result<Vec<String>> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT file_path FROM memories WHERE project_id = ? AND file_path IS NOT NULL AND source = 'file'",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(p,)| p).collect())
}

/// Get the most recently created memory for a project.
pub async fn get_latest_project_memory(pool: &DbPool, project_id: &str) -> Result<Memory> {
    sqlx::query_as::<_, Memory>(
        r#"
        SELECT * FROM memories
        WHERE project_id = ?
        ORDER BY created_at DESC
        LIMIT 1
        "#,
    )
    .bind(project_id)
    .fetch_one(pool)
    .await
    .map_err(Error::Database)
}

/// Get memories that need metadata sync (changed since last sync).
pub async fn list_memories_needing_sync(pool: &DbPool, project_id: &str) -> Result<Vec<Memory>> {
    sqlx::query_as::<_, Memory>(
        r#"
        SELECT * FROM memories
        WHERE project_id = ?
        AND (
            metadata_repo_synced_at IS NULL
            OR updated_at > metadata_repo_synced_at
        )
        ORDER BY updated_at DESC
        "#,
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// Upsert a memory (insert or update if exists).
/// Useful for codebase indexing where we update existing files.
pub async fn upsert_memory(pool: &DbPool, input: CreateMemory) -> Result<Memory> {
    let keywords_json = input
        .keywords
        .map(|k| serde_json::to_string(&k).unwrap_or_default());
    let tags_json = input
        .tags
        .map(|t| serde_json::to_string(&t).unwrap_or_default());

    sqlx::query_as::<_, Memory>(
        r#"
        INSERT INTO memories (
            id, project_id, type, title, content, content_hash, content_storage,
            file_path, language, git_branch, git_commit_sha, author, keywords, tags
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(id) DO UPDATE SET
            content = excluded.content,
            content_hash = excluded.content_hash,
            content_storage = excluded.content_storage,
            git_branch = excluded.git_branch,
            git_commit_sha = excluded.git_commit_sha,
            keywords = excluded.keywords,
            tags = excluded.tags,
            updated_at = datetime('now')
        RETURNING *
        "#,
    )
    .bind(&input.id)
    .bind(&input.project_id)
    .bind(input.memory_type.as_str())
    .bind(&input.title)
    .bind(&input.content)
    .bind(&input.content_hash)
    .bind(&input.content_storage)
    .bind(&input.file_path)
    .bind(&input.language)
    .bind(&input.git_branch)
    .bind(&input.git_commit_sha)
    .bind(&input.author)
    .bind(&keywords_json)
    .bind(&tags_json)
    .fetch_one(pool)
    .await
    .map_err(Error::Database)
}

/// Batch get memories by IDs.
pub async fn get_memories_by_ids(pool: &DbPool, ids: &[String]) -> Result<Vec<Memory>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }

    let placeholders: Vec<&str> = ids.iter().map(|_| "?").collect();
    let query = format!(
        "SELECT * FROM memories WHERE id IN ({})",
        placeholders.join(", ")
    );

    let mut q = sqlx::query_as::<_, Memory>(&query);
    for id in ids {
        q = q.bind(id);
    }

    q.fetch_all(pool).await.map_err(Error::Database)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{create_project, init_pool, migrate, CreateProject};

    async fn setup_test_db() -> DbPool {
        let pool = init_pool(":memory:").await.unwrap();
        migrate(&pool).await.unwrap();

        // Create test project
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

    /// Every reason in the canonical list must reach the breakdown an
    /// operator reads. An oversize file that is counted nowhere is the
    /// whole of issue #43: stats called a project complete while 190 MB of
    /// it had never been read.
    #[tokio::test]
    async fn skipped_by_reason_counts_every_canonical_reason() {
        let pool = setup_test_db().await;

        for (i, reason) in SKIP_MARKER_REASONS.iter().enumerate() {
            sqlx::query(
                "INSERT INTO memories (id, project_id, type, source, file_path, metadata)
                 VALUES (?, 'proj-1', 'codebase', 'file', ?, ?)",
            )
            .bind(format!("marker-{i}"))
            .bind(format!("exports/{reason}.json"))
            .bind(format!(r#"{{"{reason}": true}}"#))
            .execute(&pool)
            .await
            .unwrap();
        }
        // A normally indexed file must not be counted as skipped.
        sqlx::query(
            "INSERT INTO memories (id, project_id, type, source, file_path, metadata)
             VALUES ('indexed', 'proj-1', 'codebase', 'file', 'src/main.rs', '{\"content_hash\": \"abc\"}')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let counts: std::collections::HashMap<String, i64> =
            count_skipped_files_by_reason(&pool, "proj-1")
                .await
                .unwrap()
                .into_iter()
                .collect();

        for reason in SKIP_MARKER_REASONS {
            assert_eq!(
                counts.get(reason).copied(),
                Some(1),
                "reason {reason} missing from the breakdown: {counts:?}"
            );
        }
        assert_eq!(
            counts.values().sum::<i64>(),
            SKIP_MARKER_REASONS.len() as i64
        );
        assert!(!counts.contains_key("unknown"));
    }

    /// An oversize marker carries the numbers behind the decision, so an
    /// operator can see what to raise the cap to without listing the
    /// directory by hand.
    #[tokio::test]
    async fn file_too_large_markers_carry_their_size_and_cap() {
        let pool = setup_test_db().await;

        sqlx::query(
            "INSERT INTO memories (id, project_id, type, source, file_path, metadata)
             VALUES ('big', 'proj-1', 'codebase', 'file', 'exports/chat.json', ?)",
        )
        .bind(
            r#"{"file_too_large": true, "file_size": 40800000, "max_file_bytes": 26214400,
                "would_be_chunks": 2685, "would_be_summary_tokens": 10740000}"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        let counts: std::collections::HashMap<String, i64> =
            count_skipped_files_by_reason(&pool, "proj-1")
                .await
                .unwrap()
                .into_iter()
                .collect();
        assert_eq!(counts.get("file_too_large").copied(), Some(1));

        let (size, cap): (i64, i64) = sqlx::query_as(
            "SELECT json_extract(metadata, '$.file_size'),
                    json_extract(metadata, '$.max_file_bytes')
             FROM memories WHERE id = 'big'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(size, 40_800_000);
        assert_eq!(cap, 26_214_400);
    }

    #[tokio::test]
    async fn test_create_and_get_memory() {
        let pool = setup_test_db().await;

        let memory = create_memory(
            &pool,
            CreateMemory {
                id: "mem-1".to_string(),
                project_id: "proj-1".to_string(),
                memory_type: MemoryType::General,
                source: None,
                title: Some("Test Memory".to_string()),
                content: None, // Content stored externally
                content_hash: Some("abc123".to_string()),
                content_storage: "filesystem".to_string(),
                file_path: None,
                language: None,
                git_branch: None,
                git_commit_sha: None,
                author: Some("test".to_string()),
                keywords: Some(vec!["test".to_string(), "memory".to_string()]),
                tags: Some(vec!["important".to_string()]),
            },
        )
        .await
        .unwrap();

        assert_eq!(memory.id, "mem-1");
        assert_eq!(memory.memory_type, "general");
        assert_eq!(memory.content_storage, Some("filesystem".to_string()));

        let fetched = get_memory(&pool, "mem-1").await.unwrap();
        assert!(fetched.content.is_none()); // Content stored externally
        assert_eq!(fetched.keywords_vec(), vec!["test", "memory"]);
    }

    #[tokio::test]
    async fn test_list_memories_by_type() {
        let pool = setup_test_db().await;

        // Create different types of memories
        for (i, mem_type) in [MemoryType::Decision, MemoryType::Task, MemoryType::Decision]
            .iter()
            .enumerate()
        {
            create_memory(
                &pool,
                CreateMemory {
                    id: format!("mem-{}", i),
                    project_id: "proj-1".to_string(),
                    memory_type: *mem_type,
                    source: None,
                    title: Some(format!("Memory {}", i)),
                    content: None,
                    content_hash: None,
                    content_storage: "filesystem".to_string(),
                    file_path: None,
                    language: None,
                    git_branch: None,
                    git_commit_sha: None,
                    author: None,
                    keywords: None,
                    tags: None,
                },
            )
            .await
            .unwrap();
        }

        let decisions = list_project_memories_by_type(&pool, "proj-1", MemoryType::Decision, 10, 0)
            .await
            .unwrap();
        assert_eq!(decisions.len(), 2);

        let tasks = list_project_memories_by_type(&pool, "proj-1", MemoryType::Task, 10, 0)
            .await
            .unwrap();
        assert_eq!(tasks.len(), 1);
    }

    #[tokio::test]
    async fn test_list_memory_ids_by_date_range() {
        let pool = setup_test_db().await;

        for (id, created_at, updated_at) in [
            ("mem-old", "2026-06-01 00:00:00", "2026-06-02 00:00:00"),
            ("mem-new", "2026-07-27 08:00:00", "2026-07-27 09:00:00"),
            ("mem-updated", "2026-05-01 00:00:00", "2026-07-27 10:00:00"),
        ] {
            create_memory(
                &pool,
                CreateMemory {
                    id: id.to_string(),
                    project_id: "proj-1".to_string(),
                    memory_type: MemoryType::General,
                    source: None,
                    title: Some(id.to_string()),
                    content: None,
                    content_hash: None,
                    content_storage: "filesystem".to_string(),
                    file_path: None,
                    language: None,
                    git_branch: None,
                    git_commit_sha: None,
                    author: None,
                    keywords: None,
                    tags: None,
                },
            )
            .await
            .unwrap();

            sqlx::query("UPDATE memories SET created_at = ?, updated_at = ? WHERE id = ?")
                .bind(created_at)
                .bind(updated_at)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }

        let created = list_memory_ids_by_date_range(
            &pool,
            "proj-1",
            Some("2026-07-27T00:00:00Z"),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(created, vec!["mem-new"]);

        let updated = list_memory_ids_by_date_range(
            &pool,
            "proj-1",
            None,
            None,
            Some("2026-07-27T00:00:00Z"),
            None,
        )
        .await
        .unwrap();
        assert_eq!(updated, vec!["mem-new", "mem-updated"]);

        let combined = list_memory_ids_by_date_range(
            &pool,
            "proj-1",
            None,
            Some("2026-06-30T23:59:59Z"),
            Some("2026-07-27T00:00:00Z"),
            None,
        )
        .await
        .unwrap();
        assert_eq!(combined, vec!["mem-updated"]);
    }

    #[tokio::test]
    async fn test_upsert_memory() {
        let pool = setup_test_db().await;

        let input = CreateMemory {
            id: "mem-1".to_string(),
            project_id: "proj-1".to_string(),
            memory_type: MemoryType::Codebase,
            source: Some(crate::models::MemorySource::File),
            title: Some("File".to_string()),
            content: None, // Content in source file
            content_hash: Some("hash1".to_string()),
            content_storage: "source_file".to_string(),
            file_path: Some("src/main.rs".to_string()),
            language: Some("rust".to_string()),
            git_branch: None,
            git_commit_sha: None,
            author: None,
            keywords: None,
            tags: None,
        };

        // First insert
        let mem1 = upsert_memory(&pool, input.clone()).await.unwrap();
        assert!(mem1.content.is_none());
        assert_eq!(mem1.content_storage, Some("source_file".to_string()));

        // Update via upsert
        let mut updated_input = input;
        updated_input.content_hash = Some("hash2".to_string());

        let mem2 = upsert_memory(&pool, updated_input).await.unwrap();
        assert!(mem2.content.is_none()); // Content still stored externally
        assert_eq!(mem2.content_hash, Some("hash2".to_string()));
    }
}
