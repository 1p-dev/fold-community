//! Memories Routes
//!
//! CRUD and search operations for memories within a project.
//!
//! Routes:
//! - GET /projects/:project_id/memories - List memories
//! - POST /projects/:project_id/memories - Create a memory
//! - GET /projects/:project_id/memories/:id - Get memory details
//! - PUT /projects/:project_id/memories/:id - Update memory
//! - DELETE /projects/:project_id/memories/:id - Delete memory
//! - POST /projects/:project_id/memories/search - Semantic search
//! - GET /projects/:project_id/context/:id - Get context for a memory

use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, StatusCode},
    middleware,
    response::Response,
    routing::{get, post, put},
    Extension, Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::warn;
use uuid::Uuid;

use crate::db;
use crate::middleware::{
    require_project_read, require_project_write, AuthContext, ProjectAccessContext,
};
use crate::models::{MemoryCreate, MemorySource, MemoryType, MemoryUpdate};
use crate::services::MemorySearchFilters;
use crate::{AppState, Error, Result};

/// Build memory routes (project-scoped).
pub fn routes(state: AppState) -> Router<AppState> {
    // Two routers, not one chain: a layer covers every route added before it,
    // so layering write access on the same router would close the reads to
    // viewers as well.
    let read = Router::new()
        .route("/", get(list_memories))
        .route("/search", post(search_memories))
        .route("/context/:memory_id", get(get_context))
        .route("/:memory_id", get(get_memory))
        .route("/:memory_id/source", get(download_source_file))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_project_read,
        ));
    let write = Router::new()
        .route("/", post(create_memory))
        .route("/:memory_id", put(update_memory).delete(delete_memory))
        .route("/flush", post(flush_memories))
        .layer(middleware::from_fn_with_state(state, require_project_write));
    read.merge(write)
}

/// Build global memory routes (cross-project).
///
/// Routes:
/// - GET /memories - List memories across all accessible projects
pub fn global_routes() -> Router<AppState> {
    Router::new().route("/", get(list_all_memories))
}

// ============================================================================
// Request/Response Types
// ============================================================================

/// Query parameters for listing memories.
#[derive(Debug, Deserialize, Default)]
pub struct ListMemoriesQuery {
    /// Filter by source (agent, file, git)
    pub source: Option<MemorySource>,
    /// Filter by author
    pub author: Option<String>,
    /// Filter by tags (comma-separated)
    pub tags: Option<String>,
    /// Search in content (basic text match)
    pub q: Option<String>,
    /// Filter by created_at >= this date (ISO 8601 format)
    pub created_after: Option<String>,
    /// Filter by created_at <= this date (ISO 8601 format)
    pub created_before: Option<String>,
    /// Filter by updated_at >= this date (ISO 8601 format)
    pub updated_after: Option<String>,
    /// Filter by updated_at <= this date (ISO 8601 format)
    pub updated_before: Option<String>,
    /// Pagination offset
    #[serde(default)]
    pub offset: u32,
    /// Pagination limit
    #[serde(default = "default_limit")]
    pub limit: u32,
    /// Sort field (created_at, updated_at, title)
    #[serde(default)]
    pub sort_by: MemorySortField,
    /// Sort direction (asc, desc)
    #[serde(default)]
    pub sort_dir: SortDirection,
}

fn default_limit() -> u32 {
    20
}

#[derive(Debug, Deserialize, Default, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum MemorySortField {
    CreatedAt,
    #[default]
    UpdatedAt,
    Title,
}

impl MemorySortField {
    fn to_db(&self) -> db::MemorySortField {
        match self {
            Self::CreatedAt => db::MemorySortField::CreatedAt,
            Self::UpdatedAt => db::MemorySortField::UpdatedAt,
            Self::Title => db::MemorySortField::Title,
        }
    }
}

#[derive(Debug, Deserialize, Default, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    Asc,
    #[default]
    Desc,
}

impl SortDirection {
    fn to_db(&self) -> db::SortDirection {
        match self {
            Self::Asc => db::SortDirection::Asc,
            Self::Desc => db::SortDirection::Desc,
        }
    }
}

/// Request to create a memory.
#[derive(Debug, Deserialize)]
pub struct CreateMemoryRequest {
    /// Memory title
    pub title: Option<String>,
    /// Main content
    pub content: String,
    /// Author name
    pub author: Option<String>,
    /// Tags for categorization
    #[serde(default)]
    pub tags: Vec<String>,
    /// File path (for file-source memories)
    pub file_path: Option<String>,
    /// Custom slug (optional - auto-generated from title if not provided)
    pub slug: Option<String>,
    /// Additional metadata
    #[serde(default)]
    #[allow(dead_code)]
    pub metadata: serde_json::Value,
}

/// Request to update a memory.
#[derive(Debug, Deserialize)]
pub struct UpdateMemoryRequest {
    pub title: Option<String>,
    pub content: Option<String>,
    pub author: Option<String>,
    pub tags: Option<Vec<String>>,
    pub file_path: Option<String>,
    #[allow(dead_code)]
    pub metadata: Option<serde_json::Value>,
}

/// Request for semantic search.
#[derive(Debug, Deserialize)]
pub struct SearchMemoriesRequest {
    /// Query text for semantic search
    pub query: String,
    /// Filter by source
    pub source: Option<MemorySource>,
    /// Filter by tags
    #[serde(default)]
    pub tags: Vec<String>,
    /// Filter by author
    pub author: Option<String>,
    /// Filter by created_at >= this date (ISO 8601 format)
    pub created_after: Option<String>,
    /// Filter by created_at <= this date (ISO 8601 format)
    pub created_before: Option<String>,
    /// Filter by updated_at >= this date (ISO 8601 format)
    pub updated_after: Option<String>,
    /// Filter by updated_at <= this date (ISO 8601 format)
    pub updated_before: Option<String>,
    /// Maximum results to return
    #[serde(default = "default_search_limit")]
    pub limit: u32,
    /// Minimum similarity score (0.0 - 1.0)
    #[serde(default = "default_min_score")]
    pub min_score: f32,
}

fn default_search_limit() -> u32 {
    10
}

fn default_min_score() -> f32 {
    0.4
}

/// Query parameters for context retrieval.
#[derive(Debug, Deserialize, Default)]
pub struct ContextQuery {
    /// Depth of link traversal (default 1)
    #[serde(default = "default_depth")]
    pub depth: usize,
}

fn default_depth() -> usize {
    1
}

/// Memory response.
#[derive(Debug, Serialize)]
pub struct MemoryResponse {
    pub id: Uuid,
    pub project_id: Uuid,
    #[serde(rename = "type")]
    pub memory_type: String,
    pub title: Option<String>,
    pub content: Option<String>,
    pub source: MemorySource,
    pub author: Option<String>,
    pub tags: Vec<String>,
    /// Keywords stored with the memory. In the embedding input they
    /// follow the content and context, before the tags and title.
    pub keywords: Vec<String>,
    pub file_path: Option<String>,
    pub metadata: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Line range within source file (for chunk memories)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_start: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_end: Option<i32>,
    /// Links to related memories (only populated on get_memory)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<MemoryLink>>,
}

/// A link between memories.
#[derive(Debug, Serialize)]
pub struct MemoryLink {
    pub id: String,
    pub target_id: String,
    pub link_type: String,
    pub context: Option<String>,
}

/// Search result with similarity score.
#[derive(Debug, Serialize)]
pub struct SearchResult {
    #[serde(flatten)]
    pub memory: MemoryResponse,
    /// Semantic similarity score from Qdrant (0.0-1.0)
    pub score: f32,
    /// Further hits from the same file (best hit stays top-level)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related_sections: Vec<SearchResult>,
}

/// List memories response.
#[derive(Debug, Serialize)]
pub struct ListMemoriesResponse {
    pub memories: Vec<MemoryResponse>,
    pub total: u32,
    pub offset: u32,
    pub limit: u32,
}

/// Search memories response.
#[derive(Debug, Serialize)]
pub struct SearchMemoriesResponse {
    pub results: Vec<SearchResult>,
    pub query: String,
}

/// Context response for a memory.
#[derive(Debug, Serialize)]
pub struct ContextResponse {
    /// The memory itself
    pub memory: MemoryResponse,
    /// Related memories via links
    pub related: Vec<RelatedMemory>,
    /// Similar memories via vector search
    pub similar: Vec<SimilarMemory>,
}

/// A related memory via explicit link.
#[derive(Debug, Serialize)]
pub struct RelatedMemory {
    pub id: String,
    pub title: Option<String>,
    pub content_preview: String,
    pub link_type: String,
    pub link_context: Option<String>,
}

/// A similar memory via vector search.
#[derive(Debug, Serialize)]
pub struct SimilarMemory {
    pub id: String,
    pub title: Option<String>,
    pub content_preview: String,
    pub score: f32,
}

/// Request to flush memories by file path pattern.
#[derive(Debug, Deserialize)]
pub struct FlushMemoriesRequest {
    /// Regex pattern to match against file_path (e.g. `\.md$`).
    pub pattern: String,
    /// If true, return matched files and counts without deleting.
    #[serde(default)]
    pub dry_run: bool,
}

/// Response from flush operation.
#[derive(Debug, Serialize)]
pub struct FlushMemoriesResponse {
    /// Total number of memories deleted (or that would be deleted in dry_run).
    pub deleted_memories: usize,
    /// File paths that matched the pattern.
    pub matched_files: Vec<String>,
    /// Number of files matched.
    pub matched_file_count: usize,
    /// Whether this was a dry run.
    pub dry_run: bool,
}

// ============================================================================
// Path Extractors
// ============================================================================

#[derive(Debug, Deserialize)]
pub struct ProjectPath {
    pub project_id: String,
}

#[derive(Debug, Deserialize)]
pub struct MemoryPath {
    pub project_id: String,
    pub memory_id: Uuid,
}

#[derive(Debug, Deserialize)]
pub struct ContextPath {
    pub project_id: String,
    pub memory_id: Uuid,
}

// ============================================================================
// Conversions
// ============================================================================

/// Convert a db::Memory to MemoryResponse.
fn memory_to_response(memory: db::Memory) -> MemoryResponse {
    // Parse timestamps
    let created_at = crate::util::parse_datetime(&memory.created_at);
    let updated_at = crate::util::parse_datetime(&memory.updated_at);

    // Parse UUID from string
    let id = Uuid::parse_str(&memory.id).unwrap_or_else(|_| Uuid::new_v4());
    let project_id = Uuid::parse_str(&memory.project_id).unwrap_or_else(|_| Uuid::new_v4());

    // Parse source - default to agent if not specified
    let source = memory
        .source
        .as_deref()
        .and_then(MemorySource::from_str)
        .unwrap_or(MemorySource::Agent);
    let tags = memory.tags_vec();
    let keywords = memory.keywords_vec();

    // Parse metadata from JSON string
    let metadata = memory
        .metadata
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));

    MemoryResponse {
        id,
        project_id,
        memory_type: memory.memory_type.clone(),
        title: memory.title,
        content: memory.content,
        source,
        author: memory.author,
        tags,
        keywords,
        file_path: memory.file_path,
        metadata,
        created_at,
        updated_at,
        line_start: memory.line_start,
        line_end: memory.line_end,
        links: None,
    }
}

/// Convert a models::Memory to MemoryResponse.
fn memory_to_response_from_model(memory: crate::models::Memory) -> MemoryResponse {
    // Parse UUID from string
    let id = Uuid::parse_str(&memory.id).unwrap_or_else(|_| Uuid::new_v4());
    let project_id = Uuid::parse_str(&memory.project_id).unwrap_or_else(|_| Uuid::new_v4());

    // Parse source
    let source = memory
        .source
        .as_deref()
        .and_then(MemorySource::from_str)
        .unwrap_or(MemorySource::Agent);

    // Call borrowing methods before moving fields
    let tags = memory.tags_vec();
    let keywords = memory.keywords_vec();
    let metadata = memory.metadata_map();

    MemoryResponse {
        id,
        project_id,
        memory_type: memory.memory_type.clone(),
        title: memory.title,
        content: memory.content,
        source,
        author: memory.author,
        tags,
        keywords,
        file_path: memory.file_path,
        metadata: serde_json::Value::Object(metadata.into_iter().collect()),
        created_at: memory.created_at,
        updated_at: memory.updated_at,
        line_start: memory.line_start,
        line_end: memory.line_end,
        links: None,
    }
}

/// Sanitise stored marker `metadata.error` text for non-admin callers and
/// restricted tokens so legacy or fallback failure markers returned on memory
/// endpoints cannot leak provider names, upstream bodies, credentials, or host
/// paths. Unrestricted global admins keep the stored metadata verbatim.
fn sanitise_marker_metadata(metadata: &mut serde_json::Value, root_path: Option<&str>) {
    let Some(obj) = metadata.as_object_mut() else {
        return;
    };
    let is_unreadable = obj.get("unreadable").and_then(|v| v.as_bool()) == Some(true);
    let is_index_failed = obj.get("index_failed").and_then(|v| v.as_bool()) == Some(true)
        || obj.get("summary_failed").and_then(|v| v.as_bool()) == Some(true)
        || obj.get("embedding_failed").and_then(|v| v.as_bool()) == Some(true);
    if !is_unreadable && !is_index_failed {
        return;
    }
    let failure_stage = obj
        .get("failure_stage")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let inferred_stage = failure_stage.as_deref().or_else(|| {
        if obj.get("summary_failed").and_then(|v| v.as_bool()) == Some(true) {
            Some("summary")
        } else if obj.get("embedding_failed").and_then(|v| v.as_bool()) == Some(true) {
            Some("embedding")
        } else {
            None
        }
    });
    let Some(raw_error) = obj
        .get("error")
        .and_then(|v| v.as_str())
        .map(str::to_string)
    else {
        return;
    };
    let clean = if is_unreadable && !is_index_failed {
        db::sanitise_health_row_error(&raw_error, "unreadable", None, root_path)
    } else {
        match inferred_stage {
            Some("summary") => db::sanitise_llm_status_error(&raw_error),
            Some("embedding") => db::sanitise_embedding_status_error(&raw_error),
            Some("vector_store") => "Vector store error".to_string(),
            Some("storage") => "Storage error".to_string(),
            _ => db::sanitise_job_error(&raw_error, root_path),
        }
    };
    obj.insert("error".to_string(), serde_json::Value::String(clean));
}

fn memory_to_response_for_caller(
    memory: db::Memory,
    show_raw_provider: bool,
    root_path: Option<&str>,
) -> MemoryResponse {
    let mut response = memory_to_response(memory);
    if !show_raw_provider {
        sanitise_marker_metadata(&mut response.metadata, root_path);
    }
    response
}

fn memory_to_response_from_model_for_caller(
    memory: crate::models::Memory,
    show_raw_provider: bool,
    root_path: Option<&str>,
) -> MemoryResponse {
    let mut response = memory_to_response_from_model(memory);
    if !show_raw_provider {
        sanitise_marker_metadata(&mut response.metadata, root_path);
    }
    response
}

fn caller_sees_raw_memory_errors(token_auth: Option<&Extension<AuthContext>>) -> bool {
    token_auth.is_some_and(|ext| {
        super::status::caller_sees_raw_provider_detail(ext.0.is_admin, Some(&ext.0))
    })
}

// ============================================================================
// Handlers
// ============================================================================

/// List memories in a project.
///
/// GET /projects/:project_id/memories
#[axum::debug_handler]
async fn list_memories(
    State(state): State<AppState>,
    Path(path): Path<ProjectPath>,
    token_auth: Option<Extension<AuthContext>>,
    Query(query): Query<ListMemoriesQuery>,
) -> Result<Json<ListMemoriesResponse>> {
    let show_raw_provider = caller_sees_raw_memory_errors(token_auth.as_ref());
    // Resolve project by ID or slug
    let project = db::get_project_by_id_or_slug(&state.db, &path.project_id).await?;

    let limit = query.limit.min(100) as i64;
    let offset = query.offset as i64;

    // Parse tags filter (comma-separated, AND logic)
    let required_tags: Vec<String> = query
        .tags
        .as_ref()
        .map(|t| {
            t.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    // Build filter (without tag - we'll filter in-memory for AND logic)
    let filter = db::MemoryFilter {
        project_id: Some(project.id.clone()),
        source: query.source,
        author: query.author.clone(),
        tag: None, // Filter tags in-memory for AND logic
        search_query: query.q.clone(),
        created_after: query.created_after.clone(),
        created_before: query.created_before.clone(),
        updated_after: query.updated_after.clone(),
        updated_before: query.updated_before.clone(),
        sort_by: Some(query.sort_by.to_db()),
        sort_dir: Some(query.sort_dir.to_db()),
        limit: Some(limit * 2), // Fetch more to account for tag filtering
        offset: Some(offset),
        ..Default::default()
    };

    // Fetch memories
    let mut memories = db::list_memories(&state.db, filter).await?;

    // File rows the current indexing rules refuse are not returned.
    crate::services::StoredFileRules::for_project(&project)
        .retain(&mut memories, |m| {
            (m.source.as_deref(), m.file_path.as_deref())
        })
        .await;

    // Resolve content from external storage (fold/)
    let project_root = std::path::PathBuf::from(&project.root_path);

    for memory in &mut memories {
        if memory.content.is_none() || memory.content.as_ref().is_some_and(|c| c.is_empty()) {
            // Use fold storage to read memory content
            if let Ok((_, content)) = state
                .fold_storage
                .read_memory(&project_root, &memory.id)
                .await
            {
                memory.content = Some(content);
            }
        }
    }

    // Filter by tags (AND - must have ALL specified tags)
    if !required_tags.is_empty() {
        memories.retain(|m| {
            let memory_tags = m.tags_vec();
            required_tags.iter().all(|required_tag| {
                memory_tags
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(required_tag))
            })
        });
    }

    // Apply limit after filtering
    memories.truncate(limit as usize);

    // Get total count for pagination
    let total = db::count_project_memories(&state.db, &project.id).await? as u32;

    // Convert to response
    let memory_responses: Vec<MemoryResponse> = memories
        .into_iter()
        .map(|m| memory_to_response_for_caller(m, show_raw_provider, Some(&project.root_path)))
        .collect();

    Ok(Json(ListMemoriesResponse {
        memories: memory_responses,
        total,
        offset: query.offset,
        limit: limit as u32,
    }))
}

/// Create a new memory.
///
/// POST /projects/:project_id/memories
#[axum::debug_handler]
async fn create_memory(
    State(state): State<AppState>,
    Path(path): Path<ProjectPath>,
    Json(request): Json<CreateMemoryRequest>,
) -> Result<Json<MemoryResponse>> {
    // Resolve project by ID or slug
    let db_project = db::get_project_by_id_or_slug(&state.db, &path.project_id).await?;

    // Git-sourced projects do not allow agent memory writes
    if db_project.is_remote() {
        return Err(Error::Validation(
            "Cannot add memories to git-sourced projects. Memories are managed by the indexer."
                .into(),
        ));
    }

    // Validate content
    if request.content.trim().is_empty() {
        return Err(Error::Validation("Content cannot be empty".into()));
    }

    // Create memory via service (handles DB + Qdrant + fold/ storage)
    // This mirrors the MCP memory_add behaviour - source is "agent" and content
    // is written to the fold/ directory as a markdown file
    let memory = state
        .memory
        .add(
            &db_project.id,
            &db_project.slug,
            MemoryCreate {
                memory_type: MemoryType::General,
                content: request.content,
                author: request.author,
                title: request.title,
                tags: request.tags,
                file_path: request.file_path,
                slug: request.slug,
                source: Some(MemorySource::Agent),
                ..Default::default()
            },
            true, // auto-generate metadata via LLM
        )
        .await?;

    Ok(Json(memory_to_response_from_model(memory)))
}

/// Get a memory by ID.
///
/// GET /projects/:project_id/memories/:memory_id
#[axum::debug_handler]
async fn get_memory(
    State(state): State<AppState>,
    Path(path): Path<MemoryPath>,
    token_auth: Option<Extension<AuthContext>>,
) -> Result<Json<MemoryResponse>> {
    let show_raw_provider = caller_sees_raw_memory_errors(token_auth.as_ref());
    // Resolve project (to validate it exists and user has access)
    let project = db::get_project_by_id_or_slug(&state.db, &path.project_id).await?;

    // Fetch memory with content resolved from external storage
    let memory = state
        .memory
        .get(&project.id, &path.memory_id.to_string())
        .await?
        .ok_or_else(|| Error::NotFound("Memory not found".into()))?;

    // Get links for this memory
    let db_links = db::get_memory_links(&state.db, &path.memory_id.to_string()).await?;
    let links: Vec<MemoryLink> = db_links
        .into_iter()
        .map(|l| MemoryLink {
            id: l.id,
            target_id: l.target_id,
            link_type: l.link_type,
            context: l.context,
        })
        .collect();

    let mut response = memory_to_response_from_model_for_caller(
        memory,
        show_raw_provider,
        Some(&project.root_path),
    );
    response.links = Some(links);

    Ok(Json(response))
}

/// Update a memory.
///
/// PUT /projects/:project_id/memories/:memory_id
///
/// Only agent memories may be updated; file and git memories are managed by
/// the indexer and rejected by `MemoryService::update`.
#[axum::debug_handler]
async fn update_memory(
    State(state): State<AppState>,
    Path(path): Path<MemoryPath>,
    Json(request): Json<UpdateMemoryRequest>,
) -> Result<Json<MemoryResponse>> {
    // Resolve project (to validate it exists and user has access)
    let project = db::get_project_by_id_or_slug(&state.db, &path.project_id).await?;

    // Git-sourced projects do not allow agent memory writes
    if project.is_remote() {
        return Err(Error::Validation(
            "Cannot update memories on git-sourced projects. Memories are managed by the indexer."
                .into(),
        ));
    }

    // Build update struct
    let update = MemoryUpdate {
        title: request.title,
        content: request.content,
        keywords: None,
        tags: request.tags,
        context: None,
        status: None,
        assignee: None,
        metadata: None,
    };

    // Use memory service which handles both SQLite and fold/ storage
    let memory = state
        .memory
        .update(
            &project.id,
            &project.slug,
            &path.memory_id.to_string(),
            update,
        )
        .await?;

    Ok(Json(memory_to_response_from_model(memory)))
}

/// Delete a memory.
///
/// DELETE /projects/:project_id/memories/:memory_id
#[axum::debug_handler]
async fn delete_memory(
    State(state): State<AppState>,
    Path(path): Path<MemoryPath>,
) -> Result<Json<serde_json::Value>> {
    // Resolve project (to validate it exists and user has access)
    let project = db::get_project_by_id_or_slug(&state.db, &path.project_id).await?;

    // Git-sourced projects do not allow agent memory writes
    if project.is_remote() {
        return Err(Error::Validation(
            "Cannot delete memories on git-sourced projects. Memories are managed by the indexer."
                .into(),
        ));
    }

    // Verify the memory belongs to the URL's project. Without this check,
    // a caller with write access on project A could delete memories belonging
    // to project B by referencing B's memory_id under A's URL.
    let memory = db::get_memory_optional(&state.db, &path.memory_id.to_string()).await?;
    match memory {
        Some(m) if m.project_id == project.id => {}
        Some(_) | None => return Err(Error::NotFound("Memory not found".into())),
    }

    // Delete memory from database
    db::delete_memory(&state.db, &path.memory_id.to_string()).await?;

    // Delete embedding from Qdrant (non-blocking cleanup)
    if let Err(e) = state
        .qdrant
        .delete(&project.slug, &path.memory_id.to_string())
        .await
    {
        warn!(error = %e, memory_id = %path.memory_id, "Failed to delete embedding from Qdrant");
    }

    Ok(Json(serde_json::json!({
        "deleted": true,
        "id": path.memory_id
    })))
}

/// Semantic search for memories.
///
/// POST /projects/:project_id/memories/search
///
/// Uses Qdrant vector similarity search with query embeddings.
/// Returns results ranked by pure semantic similarity score.
#[axum::debug_handler]
async fn search_memories(
    State(state): State<AppState>,
    Path(path): Path<ProjectPath>,
    token_auth: Option<Extension<AuthContext>>,
    Json(request): Json<SearchMemoriesRequest>,
) -> Result<Json<SearchMemoriesResponse>> {
    let show_raw_provider = caller_sees_raw_memory_errors(token_auth.as_ref());
    // Resolve project by ID or slug
    let project = db::get_project_by_id_or_slug(&state.db, &path.project_id).await?;

    // Validate query
    if request.query.trim().is_empty() {
        return Err(Error::Validation("Query cannot be empty".into()));
    }

    // Push source and date constraints into the vector candidate set before
    // top-K selection. Over-fetch still helps the same-file grouping below.
    let search_results = state
        .memory
        .search_filtered(
            &project.id,
            &project.slug,
            &request.query,
            (request.limit * 3) as usize,
            MemorySearchFilters {
                source: request.source,
                created_after: request.created_after.clone(),
                created_before: request.created_before.clone(),
                updated_after: request.updated_after.clone(),
                updated_before: request.updated_before.clone(),
            },
        )
        .await?;

    // Parse date filters
    let created_after = request.created_after.as_ref();
    let created_before = request.created_before.as_ref();
    let updated_after = request.updated_after.as_ref();
    let updated_before = request.updated_before.as_ref();

    // Filter by source, min_score, and date ranges
    let filtered_results: Vec<_> = search_results
        .into_iter()
        .filter(|r| {
            // Check source filter
            if let Some(source) = request.source {
                let matches_source = r
                    .memory
                    .source
                    .as_deref()
                    .and_then(MemorySource::from_str)
                    .map(|s| s == source)
                    .unwrap_or(false);
                if !matches_source {
                    return false;
                }
            }
            // Check min_score
            if r.score < request.min_score {
                return false;
            }
            // Check date filters
            let created_at = r.memory.created_at.to_rfc3339();
            let updated_at = r.memory.updated_at.to_rfc3339();
            if let Some(after) = created_after {
                if created_at.as_str() < after.as_str() {
                    return false;
                }
            }
            if let Some(before) = created_before {
                if created_at.as_str() > before.as_str() {
                    return false;
                }
            }
            if let Some(after) = updated_after {
                if updated_at.as_str() < after.as_str() {
                    return false;
                }
            }
            if let Some(before) = updated_before {
                if updated_at.as_str() > before.as_str() {
                    return false;
                }
            }
            true
        })
        .collect();

    // Convert to API response format, grouping same-file hits: the best hit
    // per file stays top-level, up to five more nest under it as
    // related_sections, freeing slots for other files within the limit.
    const MAX_RELATED_SECTIONS: usize = 5;
    let limit = request.limit as usize;
    let mut results: Vec<SearchResult> = Vec::new();
    let mut by_file: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for r in filtered_results {
        let item = SearchResult {
            memory: memory_to_response_from_model_for_caller(
                r.memory,
                show_raw_provider,
                Some(&project.root_path),
            ),
            score: r.score,
            related_sections: Vec::new(),
        };
        match item.memory.file_path.clone() {
            Some(fp) => {
                if let Some(&idx) = by_file.get(&fp) {
                    if results[idx].related_sections.len() < MAX_RELATED_SECTIONS {
                        results[idx].related_sections.push(item);
                    }
                } else if results.len() < limit {
                    by_file.insert(fp, results.len());
                    results.push(item);
                }
            }
            None => {
                if results.len() < limit {
                    results.push(item);
                }
            }
        }
    }

    Ok(Json(SearchMemoriesResponse {
        results,
        query: request.query,
    }))
}

/// Get context for a memory.
///
/// GET /projects/:project_id/context/:memory_id
///
/// Returns the memory along with related memories (via links) and similar memories (via vector search).
#[axum::debug_handler]
async fn get_context(
    State(state): State<AppState>,
    Path(path): Path<ContextPath>,
    token_auth: Option<Extension<AuthContext>>,
    Query(_query): Query<ContextQuery>,
) -> Result<Json<ContextResponse>> {
    let show_raw_provider = caller_sees_raw_memory_errors(token_auth.as_ref());
    // Resolve project
    let project = db::get_project_by_id_or_slug(&state.db, &path.project_id).await?;
    let memory_id = path.memory_id.to_string();

    // Get the memory itself
    let memory = state
        .memory
        .get(&project.id, &memory_id)
        .await?
        .ok_or_else(|| Error::NotFound("Memory not found".into()))?;

    // Get linked memories
    let links = db::get_memory_links(&state.db, &memory_id).await?;
    let mut related = Vec::new();

    for link in links {
        if let Ok(Some(linked_memory)) = state.memory.get(&project.id, &link.target_id).await {
            related.push(RelatedMemory {
                id: linked_memory.id.clone(),
                title: linked_memory.title.clone(),
                content_preview: linked_memory
                    .content
                    .as_deref()
                    .unwrap_or("")
                    .chars()
                    .take(200)
                    .collect(),
                link_type: link.link_type,
                link_context: link.context,
            });
        }
    }

    // Get similar memories via vector search
    let content = memory.content.as_deref().unwrap_or("");
    let similar_results = if !content.is_empty() {
        state
            .memory
            .search(&project.id, &project.slug, content, 5)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    // Collect related memory IDs to exclude from similar
    let related_ids: std::collections::HashSet<_> = related.iter().map(|r| r.id.as_str()).collect();

    // Filter out the memory itself AND any already-related memories from similar results
    let similar: Vec<SimilarMemory> = similar_results
        .into_iter()
        .filter(|r| r.memory.id != memory_id && !related_ids.contains(r.memory.id.as_str()))
        .map(|r| SimilarMemory {
            id: r.memory.id,
            title: r.memory.title,
            content_preview: r
                .memory
                .content
                .as_deref()
                .unwrap_or("")
                .chars()
                .take(200)
                .collect(),
            score: r.score,
        })
        .collect();

    Ok(Json(ContextResponse {
        memory: memory_to_response_from_model_for_caller(
            memory,
            show_raw_provider,
            Some(&project.root_path),
        ),
        related,
        similar,
    }))
}

// ============================================================================
// Global Handlers (cross-project)
// ============================================================================

/// Query parameters for listing all memories.
#[derive(Debug, Deserialize, Default)]
pub struct ListAllMemoriesQuery {
    /// Filter by project ID or slug
    pub project: Option<String>,
    /// Filter by source (agent, file, git)
    pub source: Option<MemorySource>,
    /// Filter by author
    pub author: Option<String>,
    /// Filter by tags (comma-separated)
    pub tags: Option<String>,
    /// Search in content (basic text match)
    pub q: Option<String>,
    /// Filter by created_at >= this date (ISO 8601 format)
    pub created_after: Option<String>,
    /// Filter by created_at <= this date (ISO 8601 format)
    pub created_before: Option<String>,
    /// Filter by updated_at >= this date (ISO 8601 format)
    pub updated_after: Option<String>,
    /// Filter by updated_at <= this date (ISO 8601 format)
    pub updated_before: Option<String>,
    /// Sort field (created_at, updated_at, title)
    #[serde(default)]
    pub sort_by: MemorySortField,
    /// Sort direction (asc, desc)
    #[serde(default)]
    pub sort_dir: SortDirection,
    /// Pagination offset
    #[serde(default)]
    pub offset: u32,
    /// Pagination limit
    #[serde(default = "default_limit")]
    pub limit: u32,
}

/// Response for listing all memories.
#[derive(Debug, Serialize)]
pub struct ListAllMemoriesResponse {
    pub memories: Vec<MemoryWithProject>,
    pub total: u32,
    pub offset: u32,
    pub limit: u32,
}

/// Memory response with project info.
#[derive(Debug, Serialize)]
pub struct MemoryWithProject {
    #[serde(flatten)]
    pub memory: MemoryResponse,
    pub project_id: String,
    pub project_slug: String,
    pub project_name: String,
}

/// List memories across all accessible projects.
///
/// GET /memories
#[axum::debug_handler]
async fn list_all_memories(
    State(state): State<AppState>,
    axum::Extension(auth): axum::Extension<AuthContext>,
    Query(query): Query<ListAllMemoriesQuery>,
) -> Result<Json<ListAllMemoriesResponse>> {
    let limit = query.limit.min(100) as i64;
    let offset = query.offset as i64;

    // Token scope is always intersected with the owning user's live authority.
    // Administrators retain their normal all-project authority, but a scoped
    // administrator token still sees only projects named by that token.
    let role = if auth.is_admin { "admin" } else { "member" };
    let permission_service = crate::services::PermissionService::new(state.db.clone());
    let accessible_ids: std::collections::HashSet<String> = permission_service
        .get_accessible_projects(&auth.user_id, role)
        .await?
        .into_iter()
        .collect();
    let accessible_projects: Vec<_> = db::list_projects(&state.db)
        .await?
        .into_iter()
        .filter(|project| accessible_ids.contains(&project.id) && auth.allows_project(&project.id))
        .collect();

    // If filtering by specific project, validate access
    let project_ids: Vec<String> = if let Some(ref project_filter) = query.project {
        let project = db::get_project_by_id_or_slug(&state.db, project_filter).await?;
        if !accessible_projects.iter().any(|p| p.id == project.id) {
            return Err(Error::NotFound(format!(
                "Project not found: {}",
                project_filter
            )));
        }
        vec![project.id]
    } else {
        accessible_projects.iter().map(|p| p.id.clone()).collect()
    };

    if project_ids.is_empty() {
        return Ok(Json(ListAllMemoriesResponse {
            memories: vec![],
            total: 0,
            offset: query.offset,
            limit: limit as u32,
        }));
    }

    // Build filter for memories across projects
    let filter = db::MemoryFilter {
        project_ids: Some(project_ids.clone()),
        source: query.source,
        author: query.author.clone(),
        tag: query
            .tags
            .as_ref()
            .and_then(|t| t.split(',').next().map(|s| s.trim().to_string())),
        search_query: query.q.clone(),
        created_after: query.created_after.clone(),
        created_before: query.created_before.clone(),
        updated_after: query.updated_after.clone(),
        updated_before: query.updated_before.clone(),
        sort_by: Some(query.sort_by.to_db()),
        sort_dir: Some(query.sort_dir.to_db()),
        limit: Some(limit),
        offset: Some(offset),
        ..Default::default()
    };

    // Fetch memories
    let mut memories = db::list_memories(&state.db, filter).await?;

    // Count total across all accessible projects
    let mut total = 0u32;
    for project_id in &project_ids {
        total += db::count_project_memories(&state.db, project_id).await? as u32;
    }

    // Build project lookup map
    let project_map: std::collections::HashMap<String, _> = accessible_projects
        .into_iter()
        .map(|p| (p.id.clone(), p))
        .collect();

    // File rows the current indexing rules of their project refuse are
    // not returned.
    let mut rules_by_project: std::collections::HashMap<String, crate::services::StoredFileRules> =
        std::collections::HashMap::new();
    let mut keep = Vec::with_capacity(memories.len());
    for memory in &memories {
        let admitted = match project_map.get(&memory.project_id) {
            Some(project) if memory.source.as_deref() == Some("file") => {
                rules_by_project
                    .entry(project.id.clone())
                    .or_insert_with(|| crate::services::StoredFileRules::for_project(project))
                    .admits_row(memory.source.as_deref(), memory.file_path.as_deref())
                    .await
            }
            _ => true,
        };
        keep.push(admitted);
    }
    let mut keep = keep.into_iter();
    memories.retain(|_| keep.next().unwrap_or(false));

    // Convert to response with project info
    let show_raw_provider =
        super::status::caller_sees_raw_provider_detail(auth.is_admin, Some(&auth));
    let memory_responses: Vec<MemoryWithProject> = memories
        .into_iter()
        .filter_map(|memory| {
            let project = project_map.get(&memory.project_id)?;
            Some(MemoryWithProject {
                project_id: project.id.clone(),
                project_slug: project.slug.clone(),
                project_name: project.name.clone(),
                memory: memory_to_response_for_caller(
                    memory,
                    show_raw_provider,
                    Some(&project.root_path),
                ),
            })
        })
        .collect();

    Ok(Json(ListAllMemoriesResponse {
        memories: memory_responses,
        total,
        offset: query.offset,
        limit: limit as u32,
    }))
}

/// Download the original source file for a memory.
///
/// GET /projects/:project_id/memories/:memory_id/source
///
/// Returns the raw file content with appropriate Content-Type header.
/// Only works for memories that have a file_path set, and only for a file
/// the project's index holds (see `files::read_indexed_file`).
#[axum::debug_handler]
async fn download_source_file(
    State(state): State<AppState>,
    Path(path): Path<MemoryPath>,
) -> Result<Response> {
    // Resolve project
    let project = db::get_project_by_id_or_slug(&state.db, &path.project_id).await?;

    // Get the memory
    let memory = db::get_memory(&state.db, &path.memory_id.to_string()).await?;

    // Ensure the memory belongs to this project
    if memory.project_id != project.id {
        return Err(Error::NotFound("Memory not found in this project".into()));
    }

    // Check if memory has a file_path
    let file_path = memory
        .file_path
        .ok_or_else(|| Error::NotFound("Memory does not have an associated source file".into()))?;

    // A memory's file_path is only a claim: an agent memory can carry any
    // path, `.env` or `../../etc/passwd` included. Serve the file only if
    // the index holds it, through the same check as the file route. The
    // file is read whole so its hash can be checked before any byte is
    // sent; the check caps it at the size the file route serves, which an
    // indexed file never exceeds.
    let bytes = super::files::read_indexed_file(&state.db, &project, &file_path).await?;
    let file_size = bytes.len();

    // Determine content type based on file extension
    let content_type = mime_guess::from_path(&file_path)
        .first_or_octet_stream()
        .to_string();

    // Get the filename for Content-Disposition
    let filename = std::path::Path::new(&file_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("source");

    // Build response with appropriate headers
    let response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}\"", filename),
        )
        .header(header::CONTENT_LENGTH, file_size)
        .body(Body::from(bytes))
        .map_err(|e| Error::Internal(format!("Failed to build response: {}", e)))?;

    Ok(response)
}

/// Flush memories matching a file path regex pattern.
///
/// POST /projects/:project_id/memories/flush
///
/// Admin-only. Deletes all memories whose file_path matches the given regex
/// from SQLite, Qdrant, and memory_links. Supports dry_run to preview.
#[axum::debug_handler]
async fn flush_memories(
    State(state): State<AppState>,
    Path(path): Path<ProjectPath>,
    Extension(ctx): Extension<ProjectAccessContext>,
    Json(request): Json<FlushMemoriesRequest>,
) -> Result<Json<FlushMemoriesResponse>> {
    // Admin-only
    if ctx.user_role != "admin" {
        return Err(Error::Forbidden);
    }

    // Resolve project
    let project = db::get_project_by_id_or_slug(&state.db, &path.project_id).await?;

    // Validate pattern is not empty
    if request.pattern.trim().is_empty() {
        return Err(Error::Validation("Pattern cannot be empty".into()));
    }

    let (deleted_count, matched_paths) = state
        .memory
        .flush_by_pattern(
            &project.id,
            &project.slug,
            &request.pattern,
            request.dry_run,
        )
        .await?;

    let matched_file_count = matched_paths.len();

    Ok(Json(FlushMemoriesResponse {
        deleted_memories: deleted_count,
        matched_files: matched_paths,
        matched_file_count,
        dry_run: request.dry_run,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Keywords are part of every embedding input, so a client counting
    /// what an embedding (or a heal) sends needs to see them.
    #[test]
    fn memory_responses_carry_the_keywords() {
        let now = Utc::now();
        let memory = crate::models::Memory {
            id: Uuid::new_v4().to_string(),
            project_id: Uuid::new_v4().to_string(),
            slug: None,
            memory_type: "codebase".into(),
            source: Some("file".into()),
            content: Some("Summary.".into()),
            content_hash: None,
            content_storage: None,
            title: Some("t".into()),
            author: None,
            keywords: Some(r#"["cap","heal"]"#.into()),
            tags: Some(r#"["rust"]"#.into()),
            context: None,
            file_path: Some("src/a.rs".into()),
            language: None,
            line_start: None,
            line_end: None,
            status: None,
            assignee: None,
            metadata: None,
            created_at: now,
            updated_at: now,
            retrieval_count: 0,
            last_accessed: None,
        };
        let response = memory_to_response_from_model(memory);
        assert_eq!(response.keywords, vec!["cap", "heal"]);
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["keywords"], serde_json::json!(["cap", "heal"]));

        let db_memory = db::Memory {
            id: Uuid::new_v4().to_string(),
            project_id: Uuid::new_v4().to_string(),
            slug: None,
            memory_type: "codebase".into(),
            source: Some("file".into()),
            title: Some("t".into()),
            content: Some("Summary.".into()),
            content_hash: None,
            content_storage: None,
            file_path: Some("src/a.rs".into()),
            language: None,
            git_branch: None,
            git_commit_sha: None,
            line_start: None,
            line_end: None,
            summary_file_path: None,
            metadata_repo_synced_at: None,
            metadata_repo_commit_sha: None,
            metadata_repo_file_path: None,
            synced_from: None,
            author: None,
            keywords: Some(r#"["cap","heal"]"#.into()),
            tags: Some(r#"["rust"]"#.into()),
            context: None,
            status: None,
            assignee: None,
            metadata: None,
            retrieval_count: Some(0),
            last_accessed: None,
            created_at: now.to_rfc3339(),
            updated_at: now.to_rfc3339(),
        };
        let db_response = memory_to_response(db_memory);
        assert_eq!(db_response.keywords, vec!["cap", "heal"]);
        let db_json = serde_json::to_value(&db_response).unwrap();
        assert_eq!(db_json["keywords"], serde_json::json!(["cap", "heal"]));
    }

    #[test]
    fn marker_metadata_sanitises_provider_errors_for_members_and_keeps_raw_for_admins() {
        let now = Utc::now();
        let make_db_marker = |metadata: &str| db::Memory {
            id: Uuid::new_v4().to_string(),
            project_id: Uuid::new_v4().to_string(),
            slug: None,
            memory_type: "codebase".into(),
            source: Some("file".into()),
            title: Some("t".into()),
            content: Some(crate::models::SKIP_MARKER_CONTENT.into()),
            content_hash: None,
            content_storage: None,
            file_path: Some("docs/guide.md".into()),
            language: None,
            git_branch: None,
            git_commit_sha: None,
            line_start: None,
            line_end: None,
            summary_file_path: None,
            metadata_repo_synced_at: None,
            metadata_repo_commit_sha: None,
            metadata_repo_file_path: None,
            synced_from: None,
            author: None,
            keywords: None,
            tags: None,
            context: None,
            status: None,
            assignee: None,
            metadata: Some(metadata.into()),
            retrieval_count: Some(0),
            last_accessed: None,
            created_at: now.to_rfc3339(),
            updated_at: now.to_rfc3339(),
        };

        let summary_meta = r#"{"index_failed":true,"failure_stage":"summary","error":"LLM error: Provider returned 429 Too Many Requests: Gemini dunning decision is deny for acme-org (key=abc-secret)"}"#;
        let member_summary = memory_to_response_for_caller(
            make_db_marker(summary_meta),
            false,
            Some("/host/secret/proj"),
        );
        assert_eq!(
            member_summary.metadata["error"],
            "LLM provider returned 429 (rate limited)"
        );
        let admin_summary = memory_to_response_for_caller(
            make_db_marker(summary_meta),
            true,
            Some("/host/secret/proj"),
        );
        assert!(admin_summary.metadata["error"]
            .as_str()
            .unwrap()
            .contains("Gemini dunning decision is deny"));

        let custom_meta = r#"{"index_failed":true,"error":"Provider team-billing deferred by upstream Retry-After for 600s more"}"#;
        let member_custom =
            memory_to_response_for_caller(make_db_marker(custom_meta), false, None);
        assert_eq!(
            member_custom.metadata["error"],
            "Provider returned 429 (rate limited)"
        );

        let unreadable_meta = r#"{"unreadable":true,"error":"Failed to open /host/secret/proj/docs/locked.md: Permission denied (os error 13)"}"#;
        let member_unreadable = memory_to_response_for_caller(
            make_db_marker(unreadable_meta),
            false,
            Some("/host/secret/proj"),
        );
        assert_eq!(
            member_unreadable.metadata["error"],
            "Failed to open docs/locked.md: Permission denied (os error 13)"
        );

        // Non-marker memory metadata is untouched for members.
        let regular_meta = r#"{"error":"user-authored note about custom value"}"#;
        let member_regular =
            memory_to_response_for_caller(make_db_marker(regular_meta), false, None);
        assert_eq!(
            member_regular.metadata["error"],
            "user-authored note about custom value"
        );
    }
}
