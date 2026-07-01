//! Projects Routes
//!
//! CRUD operations for projects in the Fold system.
//!
//! Routes:
//! - GET /projects - List all projects
//! - POST /projects - Create a new project
//! - GET /projects/:id - Get project details
//! - PUT /projects/:id - Update project
//! - DELETE /projects/:id - Delete project

use axum::{
    extract::{Path, Query, State},
    middleware,
    routing::{get, post, put},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use uuid::Uuid;

use crate::middleware::{require_auth, require_project_read, require_project_write};
use crate::{AppState, Error, Result};

use super::normalize_path;

/// Validate glob patterns for include/exclude lists.
fn validate_patterns(patterns: &[String]) -> Result<()> {
    if patterns.len() > 200 {
        return Err(Error::Validation(
            "Maximum 200 patterns allowed".into(),
        ));
    }
    for pattern in patterns {
        if pattern.len() > 500 {
            return Err(Error::Validation(format!(
                "Pattern too long (max 500 chars): {}...",
                &pattern[..pattern.len().min(50)]
            )));
        }
        if glob::Pattern::new(pattern).is_err() {
            return Err(Error::Validation(format!(
                "Invalid glob pattern: {}",
                pattern
            )));
        }
    }
    Ok(())
}

/// Reject root_paths that point at the server's own state (database directory
/// or cloned-repos directory) for non-admin users.
///
/// Without this a non-admin could point a project at server-managed files and
/// exfiltrate them via the file-read endpoint. Admins are trusted to point
/// projects wherever they want. `root_path` should already be absolute.
///
/// Shared by project creation and relocation so the rule can't drift between
/// the two entry points.
fn reject_server_state_root_path(is_admin: bool, root_path: &str) -> Result<()> {
    if is_admin {
        return Ok(());
    }

    let config = crate::config();
    let abs_root = normalize_path(std::path::PathBuf::from(root_path));
    let mut forbidden: Vec<std::path::PathBuf> = Vec::new();

    let db_path = std::path::PathBuf::from(&config.database.path);
    if let Some(parent) = db_path.parent() {
        let p = if parent.as_os_str().is_empty() {
            std::path::PathBuf::from(".")
        } else {
            parent.to_path_buf()
        };
        forbidden.push(normalize_path(
            std::env::current_dir().unwrap_or_default().join(&p),
        ));
    }
    let repos_path = std::path::PathBuf::from(&config.storage.repos_path);
    forbidden.push(normalize_path(
        std::env::current_dir().unwrap_or_default().join(&repos_path),
    ));

    for f in &forbidden {
        if abs_root == *f || abs_root.starts_with(f) || f.starts_with(&abs_root) {
            return Err(Error::Forbidden);
        }
    }
    Ok(())
}

/// Resolve a user-supplied path to an absolute, normalised string, mirroring
/// the resolution used at project creation (relative paths are joined onto the
/// server's cwd; `.`/`..` are collapsed). Does not require the path to exist.
fn resolve_absolute_root_path(input: &str) -> std::path::PathBuf {
    let p = std::path::Path::new(input);
    if p.is_absolute() {
        normalize_path(p.to_path_buf())
    } else {
        normalize_path(std::env::current_dir().unwrap_or_default().join(p))
    }
}

/// Build project routes.
pub fn routes(state: AppState) -> Router<AppState> {
    let auth_layer = middleware::from_fn_with_state(state.clone(), require_auth);

    // Collection routes (no project-level auth, just require_auth)
    let collection = Router::new()
        .route("/", get(list_projects).post(create_project))
        .route("/groups", get(list_project_groups))
        .layer(auth_layer.clone());

    // Project-scoped read routes
    let read_routes = Router::new()
        .route("/:id", get(get_project))
        .route("/:id/stats", get(get_project_stats))
        .route("/:id/status", get(get_project_status))
        .route("/:id/jobs", get(crate::api::status::list_project_jobs))
        .route("/:id/branches", get(list_project_branches))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_project_read,
        ))
        .layer(auth_layer.clone());

    // Project-scoped write routes
    let write_routes = Router::new()
        .route("/:id", put(update_project).delete(delete_project))
        .route("/:id/reindex", post(reindex_project))
        .route("/:id/sync", post(sync_project))
        .route("/:id/sync-commits", post(sync_commits))
        .route("/:id/notify-changes", post(notify_changes))
        .route("/:id/relocate", post(relocate_project))
        .route(
            "/:id/webhook",
            get(get_webhook_status)
                .post(register_webhook)
                .delete(delete_webhook),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_project_write,
        ))
        .layer(auth_layer);

    collection.merge(read_routes).merge(write_routes)
}

// ============================================================================
// Request/Response Types
// ============================================================================

/// Query parameters for listing projects.
#[derive(Debug, Deserialize, Default)]
pub struct ListProjectsQuery {
    /// Filter by name (partial match)
    pub name: Option<String>,
    /// Filter by project group
    pub group: Option<String>,
    /// Pagination offset
    #[serde(default)]
    pub offset: u32,
    /// Pagination limit (default 20, max 100)
    #[serde(default = "default_limit")]
    pub limit: u32,
    /// Sort field
    #[serde(default)]
    #[allow(dead_code)]
    pub sort_by: ProjectSortField,
    /// Sort direction
    #[serde(default)]
    #[allow(dead_code)]
    pub sort_dir: SortDirection,
}

fn default_limit() -> u32 {
    20
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProjectSortField {
    #[default]
    Name,
    CreatedAt,
    UpdatedAt,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    #[default]
    Asc,
    Desc,
}

/// Request to create a new project.
#[derive(Debug, Deserialize)]
pub struct CreateProjectRequest {
    /// Unique slug for the project (URL-friendly)
    pub slug: String,
    /// Human-readable name
    pub name: String,
    /// Project description
    pub description: Option<String>,
    /// Provider type: 'local', 'github', or 'gitlab'
    pub provider: String,
    /// Local path where the project root (and fold/) lives.
    /// Required for local provider. Auto-generated for github/gitlab if omitted.
    pub root_path: Option<String>,
    /// Remote repository owner (for github/gitlab)
    pub remote_owner: Option<String>,
    /// Remote repository name (for github/gitlab)
    pub remote_repo: Option<String>,
    /// Remote branch (default: main)
    pub remote_branch: Option<String>,
    /// Access token for remote provider (manual PAT entry)
    pub access_token: Option<String>,
    /// ID of a connected account to use for auth (alternative to access_token)
    pub connected_account_id: Option<String>,
    /// Optional group label for organizing projects
    pub project_group: Option<String>,
    /// Glob patterns for files to include (defaults to ["**/*"] if omitted)
    pub include: Option<Vec<String>>,
    /// Glob patterns for files to exclude (additive on top of built-in safety ignores)
    pub exclude: Option<Vec<String>>,
}

/// Request to update a project.
#[derive(Debug, Deserialize)]
pub struct UpdateProjectRequest {
    /// Human-readable name
    pub name: Option<String>,
    /// Project description
    pub description: Option<String>,
    /// Author patterns to ignore during webhook processing (prevents loops)
    pub ignored_commit_authors: Option<Vec<String>>,
    /// Remote branch to track (for github/gitlab providers)
    pub remote_branch: Option<String>,
    /// Optional group label (empty string clears the group)
    pub project_group: Option<String>,
    /// Glob patterns for files to include (replaces existing; defaults to ["**/*"])
    pub include: Option<Vec<String>>,
    /// Glob patterns for files to exclude (replaces existing; additive on top of safety ignores)
    pub exclude: Option<Vec<String>>,
}

/// Optional body for POST /projects/:id/reindex.
#[derive(Debug, Default, Deserialize)]
pub struct ReindexRequest {
    /// Bypass content-hash change detection and re-summarise every file.
    #[serde(default)]
    pub force: bool,
}

/// Project response.
#[derive(Debug, Serialize)]
pub struct ProjectResponse {
    pub id: Uuid,
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    /// Provider type: 'local', 'github', or 'gitlab'
    pub provider: String,
    /// Local path where the project root (and fold/) lives
    pub root_path: String,
    /// Remote repository owner (for github/gitlab)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_owner: Option<String>,
    /// Remote repository name (for github/gitlab)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_repo: Option<String>,
    /// Remote branch
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_branch: Option<String>,
    pub memory_count: u32,
    /// Optional group label
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_group: Option<String>,
    /// Author patterns to ignore during webhook processing
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ignored_commit_authors: Vec<String>,
    /// Whether a webhook is registered on the remote provider
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook_registered: Option<bool>,
    /// Glob patterns for files to include (effective patterns, defaults to ["**/*"])
    pub include: Vec<String>,
    /// User-configured exclude patterns (does NOT include safety ignores)
    pub exclude: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// List of projects response.
#[derive(Debug, Serialize)]
pub struct ListProjectsResponse {
    pub projects: Vec<ProjectResponse>,
    pub total: u32,
    pub offset: u32,
    pub limit: u32,
}

/// Result of running post-creation setup for a project.
pub(crate) struct PostCreationResult {
    /// Whether a webhook was successfully registered (None for local projects).
    pub webhook_registered: Option<bool>,
    /// The reindex job queued for remote projects, if any.
    pub reindex_job: Option<crate::db::Job>,
}

/// Shared post-creation setup: creates root dir, adds member, initialises
/// Qdrant collection, queues sync/reindex jobs, registers webhook, and
/// emits the project-created event.  All steps are non-blocking -- failures
/// are logged but do not fail project creation.
pub(crate) async fn setup_project_post_creation(
    state: &AppState,
    project: &crate::db::Project,
    user_id: &str,
) -> PostCreationResult {
    // Ensure root_path directory exists. For remote projects the clone hasn't
    // happened yet, but creating the directory now means the health check won't
    // report "root path does not exist" and the path is always valid on disk.
    if let Err(e) = tokio::fs::create_dir_all(&project.root_path).await {
        warn!(
            error = %e,
            path = %project.root_path,
            "Failed to create project root directory"
        );
    }

    // Add the creating user as a member with write access
    let _ = crate::db::add_project_member(&state.db, &project.id, user_id, "member", Some(user_id))
        .await;

    // Initialize Qdrant collection for project (non-blocking)
    match state
        .qdrant
        .create_collection(&project.slug, state.embeddings.dimension().await)
        .await
    {
        Ok(()) => info!(slug = %project.slug, "Created Qdrant collection"),
        Err(e) => {
            warn!(error = %e, slug = %project.slug, "Failed to create Qdrant collection, search unavailable")
        }
    }

    let mut reindex_job = None;

    // Auto-sync commits and reindex for remote projects (non-blocking, deduplicated).
    // No limit: the first sync backfills the entire commit history.
    if project.is_remote() {
        let job_id = crate::models::new_id();
        match crate::db::create_project_job_deduplicated(
            &state.db,
            crate::db::CreateJob::new(job_id.clone(), crate::db::JobType::SyncCommits)
                .with_project(&project.id),
        )
        .await
        {
            Ok(r) if r.is_created() => {
                info!(project_slug = %project.slug, job_id, "Queued auto commit sync for new project")
            }
            Ok(r) => {
                info!(project_slug = %project.slug, existing_job_id = %r.job().id, "Commit sync already queued for project")
            }
            Err(e) => {
                warn!(error = %e, project_slug = %project.slug, "Failed to queue commit sync job")
            }
        }

        // Clone and index all files for remote projects
        let reindex_job_id = crate::models::new_id();
        match crate::db::create_project_job_deduplicated(
            &state.db,
            crate::db::CreateJob::new(reindex_job_id.clone(), crate::db::JobType::ReindexRepo)
                .with_project(&project.id),
        )
        .await
        {
            Ok(r) if r.is_created() => {
                info!(project_slug = %project.slug, job_id = reindex_job_id, "Queued initial reindex for new project");
                reindex_job = Some(r.into_job());
            }
            Ok(r) => {
                info!(project_slug = %project.slug, existing_job_id = %r.job().id, "Reindex already queued for project");
                reindex_job = Some(r.into_job());
            }
            Err(e) => {
                warn!(error = %e, project_slug = %project.slug, "Failed to queue reindex job")
            }
        }
    }

    // Register webhook for remote projects (non-blocking -- warn on failure, don't fail creation)
    let mut webhook_registered_flag = false;
    if project.is_remote() {
        if let (Some(owner), Some(repo)) = (&project.remote_owner, &project.remote_repo) {
            if let Ok(token) = resolve_project_access_token(&state, &project).await {
                let webhook_secret = nanoid::nanoid!(32);
                let config = crate::config();
                let provider_path = match project.provider.as_str() {
                    "github" => "github",
                    "gitlab" => "gitlab",
                    _ => "",
                };
                let webhook_url = format!(
                    "{}/webhooks/{}/{}",
                    config.server.public_url.trim_end_matches('/'),
                    provider_path,
                    project.id
                );

                let result = match project.provider.as_str() {
                    "github" => state
                        .github
                        .register_webhook(
                            owner,
                            repo,
                            &webhook_url,
                            &webhook_secret,
                            vec!["push".to_string(), "pull_request".to_string()],
                            &token,
                        )
                        .await
                        .map(|wh| wh.id.to_string()),
                    "gitlab" => state
                        .gitlab
                        .register_webhook(owner, repo, &webhook_url, &webhook_secret, &token)
                        .await
                        .map(|wh| wh.id.to_string()),
                    _ => Err(crate::Error::Validation("Unknown provider".into())),
                };

                match result {
                    Ok(wh_id) => {
                        if let Err(e) = crate::db::set_webhook_info(
                            &state.db,
                            &project.id,
                            Some(&wh_id),
                            Some(&webhook_secret),
                        )
                        .await
                        {
                            warn!(error = %e, project_slug = %project.slug, "Failed to store webhook info");
                        } else {
                            webhook_registered_flag = true;
                            info!(project_slug = %project.slug, webhook_id = %wh_id, "Registered webhook");
                        }
                    }
                    Err(e) => {
                        warn!(
                            project_slug = %project.slug,
                            error = %e,
                            "Failed to register webhook -- can be retried via API"
                        );
                    }
                }
            }
        }
    }

    // Notify services (e.g. FileWatcher) about the new project
    state.events.project_created(
        &project.id,
        &project.name,
        &project.provider,
        Some(project.root_path.as_str()),
    );

    PostCreationResult {
        webhook_registered: if project.is_remote() {
            Some(webhook_registered_flag)
        } else {
            None
        },
        reindex_job,
    }
}

/// Project statistics response.
#[derive(Debug, Serialize)]
pub struct ProjectStatsResponse {
    pub project_id: Uuid,
    pub project_slug: String,
    /// Total number of memories in the project.
    pub total_memories: u64,
    /// Memories by type (codebase, session, decision, etc.)
    pub memories_by_type: MemoryTypeCounts,
    /// Memories by source (file, agent, git)
    pub memories_by_source: MemorySourceCounts,
    /// Total number of links between memories.
    pub total_links: u64,
    /// Total number of vectors in Qdrant.
    pub total_vectors: u64,
}

/// Memory counts by type.
#[derive(Debug, Serialize, Default)]
pub struct MemoryTypeCounts {
    pub codebase: u64,
    pub session: u64,
    pub decision: u64,
    pub spec: u64,
    pub commit: u64,
    pub pr: u64,
    pub task: u64,
    pub general: u64,
}

/// Memory counts by source.
#[derive(Debug, Serialize, Default)]
pub struct MemorySourceCounts {
    pub file: u64,
    pub agent: u64,
    pub git: u64,
}

// ============================================================================
// Project Status Types (comprehensive status endpoint)
// ============================================================================

/// Comprehensive project status response.
/// Returns detailed status information about all aspects of a project.
#[derive(Debug, Serialize)]
pub struct ProjectStatusResponse {
    /// Project identification
    pub project: ProjectInfo,
    /// Overall health status
    pub health: HealthInfo,
    /// SQLite database statistics
    pub database: DatabaseStats,
    /// Qdrant vector database statistics
    pub vector_db: VectorDbStats,
    /// Job queue statistics for this project
    pub jobs: JobStats,
    /// Recent job history
    pub recent_jobs: Vec<RecentJob>,
    /// File system status (if local project)
    pub filesystem: Option<FilesystemStats>,
    /// Indexing status
    pub indexing: IndexingStatus,
    /// Timestamps
    pub timestamps: ProjectTimestamps,
}

/// Project identification info.
#[derive(Debug, Serialize)]
pub struct ProjectInfo {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    pub provider: String,
    pub root_path: Option<String>,
    pub remote_owner: Option<String>,
    pub remote_repo: Option<String>,
    pub remote_branch: Option<String>,
}

/// Health status for the project.
#[derive(Debug, Serialize)]
pub struct HealthInfo {
    /// Overall status: healthy, degraded, unhealthy
    pub status: String,
    /// Is the project accessible (root_path exists)?
    pub accessible: bool,
    /// Is the vector collection healthy?
    pub vector_collection_exists: bool,
    /// Are there any failed jobs in the last 24h?
    pub has_recent_failures: bool,
    /// Is indexing currently in progress?
    pub indexing_in_progress: bool,
    /// Issues detected
    pub issues: Vec<String>,
}

/// SQLite database statistics for the project.
#[derive(Debug, Serialize)]
pub struct DatabaseStats {
    /// Total memories in the project
    pub total_memories: u64,
    /// Memories by type
    pub memories_by_type: MemoryTypeCounts,
    /// Memories by source
    pub memories_by_source: MemorySourceCounts,
    /// Total links between memories
    pub total_links: u64,
    /// Total attachments
    pub total_attachments: u64,
    /// Database size in bytes (estimated)
    pub estimated_size_bytes: u64,
}

/// Qdrant vector database statistics.
#[derive(Debug, Serialize)]
pub struct VectorDbStats {
    /// Collection name in Qdrant
    pub collection_name: String,
    /// Whether the collection exists
    pub exists: bool,
    /// Total vectors/points stored
    pub total_vectors: u64,
    /// Memory-level vectors (one per memory)
    pub memory_vectors: u64,
    /// Vector dimension
    pub dimension: usize,
    /// Sync status: vectors vs expected
    pub sync_status: VectorSyncStatus,
}

/// Vector sync status.
#[derive(Debug, Serialize)]
pub struct VectorSyncStatus {
    /// Expected vectors (memories)
    pub expected_count: u64,
    /// Actual vectors in Qdrant
    pub vector_count: u64,
    /// Whether counts match
    pub in_sync: bool,
    /// Difference (positive = missing vectors, negative = orphan vectors)
    pub difference: i64,
}

/// Job queue statistics for the project.
#[derive(Debug, Serialize)]
pub struct JobStats {
    /// Total jobs ever created for this project
    pub total: u64,
    /// Currently pending jobs
    pub pending: u64,
    /// Currently running jobs
    pub running: u64,
    /// Completed jobs
    pub completed: u64,
    /// Failed jobs
    pub failed: u64,
    /// Paused jobs (waiting for resources)
    pub paused: u64,
    /// Jobs completed in last 24h
    pub completed_24h: u64,
    /// Jobs failed in last 24h
    pub failed_24h: u64,
    /// Jobs by type
    pub by_type: JobTypeCounts,
}

/// Job counts by type.
#[derive(Debug, Serialize, Default)]
pub struct JobTypeCounts {
    pub index_repo: u64,
    pub reindex_repo: u64,
    pub index_history: u64,
    pub sync_metadata: u64,
    pub process_webhook: u64,
    pub generate_summary: u64,
    pub custom: u64,
}

/// Recent job info.
#[derive(Debug, Serialize)]
pub struct RecentJob {
    pub id: String,
    pub job_type: String,
    pub status: String,
    pub progress: Option<u32>,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub error: Option<String>,
}

/// Filesystem statistics (for local projects).
#[derive(Debug, Serialize)]
pub struct FilesystemStats {
    /// Whether the root path exists
    pub root_exists: bool,
    /// Whether the fold/ directory exists
    pub fold_dir_exists: bool,
    /// Number of files matching index patterns (estimate)
    pub indexable_files_estimate: u64,
    /// Number of distinct files that have been indexed (from DB)
    pub indexed_files_count: u64,
    /// Total size of fold/ directory in bytes
    pub fold_dir_size_bytes: u64,
}

/// Indexing status.
#[derive(Debug, Serialize)]
pub struct IndexingStatus {
    /// Is indexing currently running?
    pub in_progress: bool,
    /// Current job ID if running
    pub current_job_id: Option<String>,
    /// Progress percentage if running
    pub progress: Option<u32>,
    /// Last successful index time
    pub last_indexed_at: Option<DateTime<Utc>>,
    /// Last index job duration in seconds
    pub last_duration_secs: Option<u64>,
}

/// Project timestamps.
#[derive(Debug, Serialize)]
pub struct ProjectTimestamps {
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_indexed_at: Option<DateTime<Utc>>,
    pub last_job_completed_at: Option<DateTime<Utc>>,
    pub last_job_failed_at: Option<DateTime<Utc>>,
    pub last_memory_created_at: Option<DateTime<Utc>>,
}

// ============================================================================
// Handlers
// ============================================================================

/// List all projects.
///
/// GET /projects
///
/// Returns a paginated list of projects the user has access to.
/// Users see only projects they have direct or group membership in.
/// Admins see all projects.
#[axum::debug_handler]
async fn list_projects(
    State(state): State<AppState>,
    Query(query): Query<ListProjectsQuery>,
    axum::extract::Extension(auth): axum::extract::Extension<crate::middleware::AuthUser>,
) -> Result<Json<ListProjectsResponse>> {
    let limit = query.limit.min(100);
    let name = query.name.as_deref();
    let group = query.group.as_deref();

    // Fetch projects and count -- admin sees all, non-admin uses permission-aware query
    let (projects, total) = if auth.is_admin() {
        let projects = crate::db::list_projects_filtered(
            &state.db, name, group, limit as i64, query.offset as i64,
        ).await?;
        let total = crate::db::count_projects_filtered(
            &state.db, name, group,
        ).await.unwrap_or(0) as u32;
        (projects, total)
    } else {
        let projects = crate::db::list_accessible_projects(
            &state.db, &auth.user_id, name, group, limit as i64, query.offset as i64,
        ).await?;
        let total = crate::db::count_accessible_projects(
            &state.db, &auth.user_id, name, group,
        ).await.unwrap_or(0) as u32;
        (projects, total)
    };

    // Batch-fetch memory counts for this page of projects
    let project_ids: Vec<String> = projects.iter().map(|p| p.id.clone()).collect();
    let memory_counts = crate::db::count_memories_batch(&state.db, &project_ids)
        .await
        .unwrap_or_default();

    let project_responses: Vec<ProjectResponse> = projects
        .into_iter()
        .map(|p| {
            let ignored_authors = p
                .ignored_commit_authors
                .as_ref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            let webhook_registered = if p.is_remote() {
                Some(p.webhook_id.is_some())
            } else {
                None
            };
            let include = p.index_patterns_vec();
            let exclude = p.ignore_patterns_vec();
            let mem_count = memory_counts.get(&p.id).copied().unwrap_or(0);
            ProjectResponse {
                id: p.id.parse().unwrap_or_default(),
                slug: p.slug,
                name: p.name,
                description: p.description,
                provider: p.provider,
                root_path: p.root_path,
                remote_owner: p.remote_owner,
                remote_repo: p.remote_repo,
                remote_branch: p.remote_branch,
                memory_count: mem_count,
                project_group: p.project_group.clone(),
                ignored_commit_authors: ignored_authors,
                webhook_registered,
                include,
                exclude,
                created_at: p.created_at.parse().unwrap_or_else(|_| Utc::now()),
                updated_at: p.updated_at.parse().unwrap_or_else(|_| Utc::now()),
            }
        })
        .collect();

    Ok(Json(ListProjectsResponse {
        projects: project_responses,
        total,
        offset: query.offset,
        limit,
    }))
}

/// List distinct project group names.
///
/// GET /projects/groups
///
/// Returns an array of distinct project_group labels visible to the caller.
///
/// Admins see all labels. Non-admins see only labels attached to projects
/// they have access to -- without this scoping, the endpoint enumerates the
/// internal naming taxonomy of every tenant.
#[axum::debug_handler]
async fn list_project_groups(
    State(state): State<AppState>,
    axum::extract::Extension(auth): axum::extract::Extension<crate::middleware::AuthUser>,
) -> Result<Json<serde_json::Value>> {
    let groups: Vec<String> = if auth.is_admin() {
        crate::db::list_project_groups(&state.db).await?
    } else {
        let rows: Vec<(String,)> = sqlx::query_as(
            r#"
            SELECT DISTINCT p.project_group FROM projects p
            WHERE p.project_group IS NOT NULL AND p.project_group != ''
              AND (
                p.id IN (SELECT project_id FROM project_members WHERE user_id = ?)
                OR p.id IN (
                    SELECT pgm.project_id FROM project_group_members pgm
                    INNER JOIN group_members gm ON pgm.group_id = gm.group_id
                    WHERE gm.user_id = ?
                )
              )
            ORDER BY p.project_group ASC
            "#,
        )
        .bind(&auth.user_id)
        .bind(&auth.user_id)
        .fetch_all(&state.db)
        .await
        .map_err(Error::Database)?;
        rows.into_iter().map(|(g,)| g).collect()
    };
    Ok(Json(serde_json::json!({ "groups": groups })))
}

/// Create a new project.
///
/// POST /projects
///
/// Creates a new project with the given details.
/// The creating user is automatically added as a member with write access.
#[axum::debug_handler]
async fn create_project(
    State(state): State<AppState>,
    axum::extract::Extension(auth): axum::extract::Extension<crate::middleware::AuthUser>,
    Json(request): Json<CreateProjectRequest>,
) -> Result<Json<ProjectResponse>> {
    // Validate slug format
    if !is_valid_slug(&request.slug) {
        return Err(Error::Validation(
            "Slug must be lowercase alphanumeric with hyphens only".into(),
        ));
    }

    // Validate provider
    let valid_providers = ["local", "github", "gitlab"];
    if !valid_providers.contains(&request.provider.as_str()) {
        return Err(Error::Validation(
            "Provider must be 'local', 'github', or 'gitlab'".into(),
        ));
    }

    // Validate project_group length
    if let Some(ref group) = request.project_group {
        if group.len() > 255 {
            return Err(Error::Validation(
                "project_group must be 255 characters or fewer".into(),
            ));
        }
    }

    // For remote providers, require owner and repo
    if request.provider != "local"
        && (request.remote_owner.is_none() || request.remote_repo.is_none())
    {
        return Err(Error::Validation(
            "remote_owner and remote_repo are required for github/gitlab providers".into(),
        ));
    }

    // For local provider, root_path is required
    if request.provider == "local" && request.root_path.is_none() {
        return Err(Error::Validation(
            "root_path is required for local provider".into(),
        ));
    }

    // Validate include/exclude patterns
    if let Some(ref patterns) = request.include {
        validate_patterns(patterns)?;
    }
    if let Some(ref patterns) = request.exclude {
        validate_patterns(patterns)?;
    }

    // Resolve root_path: use provided value, or auto-generate for remote providers.
    // Always resolve to an absolute path so it doesn't break when the server's
    // working directory changes (fixes #12).
    let root_path = match request.root_path {
        Some(provided) => resolve_absolute_root_path(&provided)
            .to_string_lossy()
            .to_string(),
        None => {
            let config = crate::config();
            let owner = request.remote_owner.as_deref().unwrap_or("unknown");
            let repo = request.remote_repo.as_deref().unwrap_or("unknown");
            let base = std::path::Path::new(&config.storage.repos_path);
            let abs_base = if base.is_absolute() {
                normalize_path(base.to_path_buf())
            } else {
                normalize_path(std::env::current_dir().unwrap_or_default().join(base))
            };
            format!("{}/{}/{}-{}", abs_base.display(), request.slug, owner, repo)
        }
    };

    // Reject root_paths that point at the server's own state (db dir / cloned
    // repos dir) for non-admin users — otherwise they could read server-managed
    // files via the file-read endpoint.
    reject_server_state_root_path(auth.is_admin(), &root_path)?;

    // Resolve access token: manual PAT > connected account (with refresh) > auto-resolve from user's connections > none
    let (resolved_token, resolved_account_id) = if request.access_token.is_some() {
        (request.access_token, None)
    } else if let Some(ref account_id) = request.connected_account_id {
        let account =
            crate::db::get_connected_account_for_user(&state.db, account_id, &auth.user_id)
                .await
                .unwrap_or(None);
        if let Some(account) = account {
            let token = crate::services::get_valid_token(&state.db, &account)
                .await
                .ok();
            (token, Some(account_id.clone()))
        } else {
            (None, None)
        }
    } else if request.provider == "github" || request.provider == "gitlab" {
        // Auto-resolve: look up the user's first connected account for this provider
        let accounts = crate::db::list_user_connected_accounts_by_provider(
            &state.db,
            &auth.user_id,
            &request.provider,
        )
        .await
        .unwrap_or_default();
        if let Some(account) = accounts.into_iter().next() {
            let account_id = account.id.clone();
            let token = crate::services::get_valid_token(&state.db, &account)
                .await
                .ok();
            (token, Some(account_id))
        } else {
            return Err(Error::Validation(
                "No connected GitHub/GitLab account found for your user. \
                 Connect your account via the Fold UI first, or provide an \
                 access_token or connected_account_id in the request."
                    .into(),
            ));
        }
    } else {
        (None, None)
    };

    // Serialise include/exclude patterns to JSON for storage
    let index_patterns = request
        .include
        .map(|p| serde_json::to_string(&p).unwrap());
    let ignore_patterns = request
        .exclude
        .map(|p| serde_json::to_string(&p).unwrap());

    // Create project in database
    let input = crate::db::CreateProject {
        id: Uuid::new_v4().to_string(),
        slug: request.slug,
        name: request.name,
        description: request.description,
        provider: request.provider,
        root_path,
        remote_owner: request.remote_owner,
        remote_repo: request.remote_repo,
        remote_branch: request.remote_branch,
        access_token: resolved_token,
        connected_account_id: resolved_account_id,
        project_group: request.project_group,
        index_patterns,
        ignore_patterns,
    };

    let project = crate::db::create_project(&state.db, input).await?;

    let setup = setup_project_post_creation(&state, &project, &auth.user_id).await;

    let ignored_authors = project
        .ignored_commit_authors
        .as_ref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();

    let include = project.index_patterns_vec();
    let exclude = project.ignore_patterns_vec();

    Ok(Json(ProjectResponse {
        id: project.id.parse().unwrap_or_default(),
        slug: project.slug,
        name: project.name,
        description: project.description,
        provider: project.provider,
        root_path: project.root_path,
        remote_owner: project.remote_owner,
        remote_repo: project.remote_repo,
        remote_branch: project.remote_branch,
        memory_count: 0,
        ignored_commit_authors: ignored_authors,
        webhook_registered: setup.webhook_registered,
        project_group: project.project_group.clone(),
        include,
        exclude,
        created_at: project.created_at.parse().unwrap_or_else(|_| Utc::now()),
        updated_at: project.updated_at.parse().unwrap_or_else(|_| Utc::now()),
    }))
}

/// Get a project by ID or slug.
///
/// GET /projects/:id
///
/// Returns the full details for a single project.
#[axum::debug_handler]
async fn get_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProjectResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;
    Ok(Json(build_project_response(&state, project).await))
}

/// Update a project.
///
/// PUT /projects/:id
///
/// Updates the project with the given ID.
#[axum::debug_handler]
async fn update_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<UpdateProjectRequest>,
) -> Result<Json<ProjectResponse>> {
    // First fetch the project to get its actual ID (in case user passed a slug)
    let existing = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;

    // Validate branch name if provided
    if let Some(ref branch) = request.remote_branch {
        if branch.is_empty()
            || branch.contains("..")
            || branch.contains('\0')
            || branch.starts_with('-')
            || branch.starts_with('.')
            || branch.ends_with('.')
            || branch.ends_with(".lock")
            || branch.contains(|c: char| {
                c.is_ascii_control() || c == ' ' || c == '~' || c == '^' || c == ':'
            })
        {
            return Err(Error::Validation(format!(
                "Invalid branch name: {}",
                branch
            )));
        }
    }

    // Validate project_group length
    if let Some(ref group) = request.project_group {
        if group.len() > 255 {
            return Err(Error::Validation(
                "project_group must be 255 characters or fewer".into(),
            ));
        }
    }

    // Validate include/exclude patterns
    if let Some(ref patterns) = request.include {
        validate_patterns(patterns)?;
    }
    if let Some(ref patterns) = request.exclude {
        validate_patterns(patterns)?;
    }

    // Serialize ignored_commit_authors if provided
    let ignored_authors_json = request
        .ignored_commit_authors
        .and_then(|authors| serde_json::to_string(&authors).ok());

    // Check if branch is changing (triggers reindex)
    let branch_changed = request
        .remote_branch
        .as_ref()
        .is_some_and(|new_branch| existing.remote_branch.as_deref() != Some(new_branch.as_str()));

    // Check if patterns are changing (triggers reindex)
    let patterns_changed = request.include.is_some() || request.exclude.is_some();

    // Serialise include/exclude patterns to JSON for storage
    let index_patterns_json = request
        .include
        .map(|p| serde_json::to_string(&p).unwrap());
    let ignore_patterns_json = request
        .exclude
        .map(|p| serde_json::to_string(&p).unwrap());

    let input = crate::db::UpdateProject {
        slug: None, // Don't allow slug changes via this endpoint
        name: request.name,
        description: request.description,
        ignored_commit_authors: ignored_authors_json,
        remote_branch: request.remote_branch,
        project_group: request.project_group,
        index_patterns: index_patterns_json,
        ignore_patterns: ignore_patterns_json,
    };

    let project = crate::db::update_project(&state.db, &existing.id, input).await?;

    // Queue a reindex job when the branch or patterns change
    if branch_changed || patterns_changed {
        let reason = if branch_changed { "branch change" } else { "pattern change" };
        let job_id = crate::models::new_id();
        match crate::db::create_project_job_deduplicated(
            &state.db,
            crate::db::CreateJob::new(job_id, crate::db::JobType::IndexRepo)
                .with_project(project.id.clone()),
        )
        .await
        {
            Ok(result) if !result.is_created() => {
                tracing::info!(
                    existing_job_id = %result.job().id,
                    reason = reason,
                    "Skipped reindex after {} -- active job already queued", reason
                );
            }
            Err(e) => {
                tracing::warn!(error = %e, reason = reason, "Failed to queue reindex job after {}", reason);
            }
            _ => {}
        }
    }

    let ignored_authors = project
        .ignored_commit_authors
        .as_ref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();

    // Get actual memory count
    let memory_count = crate::db::count_project_memories(&state.db, &project.id)
        .await
        .unwrap_or(0) as u32;

    let webhook_registered = if project.is_remote() {
        Some(project.webhook_id.is_some())
    } else {
        None
    };

    let include = project.index_patterns_vec();
    let exclude = project.ignore_patterns_vec();

    Ok(Json(ProjectResponse {
        id: project.id.parse().unwrap_or_default(),
        slug: project.slug,
        name: project.name,
        description: project.description,
        provider: project.provider,
        root_path: project.root_path,
        remote_owner: project.remote_owner,
        remote_repo: project.remote_repo,
        remote_branch: project.remote_branch,
        memory_count,
        project_group: project.project_group.clone(),
        ignored_commit_authors: ignored_authors,
        webhook_registered,
        include,
        exclude,
        created_at: project.created_at.parse().unwrap_or_else(|_| Utc::now()),
        updated_at: project.updated_at.parse().unwrap_or_else(|_| Utc::now()),
    }))
}

/// List branches for a remote project.
///
/// GET /projects/:id/branches
///
/// Returns the available branches for a remote project using its stored
/// connected account credentials. Returns 400 for local projects or
/// projects without a connected account.
#[axum::debug_handler]
async fn list_project_branches(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;

    if project.provider == "local" {
        return Err(Error::Validation(
            "Branch listing is not available for local projects".into(),
        ));
    }

    let account_id = project
        .connected_account_id
        .as_deref()
        .ok_or_else(|| Error::Validation("Project has no connected account".into()))?;
    let owner = project
        .remote_owner
        .as_deref()
        .ok_or_else(|| Error::Validation("Project has no remote owner".into()))?;
    let repo = project
        .remote_repo
        .as_deref()
        .ok_or_else(|| Error::Validation("Project has no remote repository".into()))?;

    let account = crate::db::get_connected_account(&state.db, account_id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Connected account {}", account_id)))?;
    let token = crate::services::get_valid_token(&state.db, &account).await?;

    let branches = state.github.list_branches(owner, repo, 100, &token).await?;

    let branches_json: Vec<serde_json::Value> = branches
        .into_iter()
        .map(|b| {
            serde_json::json!({
                "name": b.name,
                "sha": b.commit.sha,
                "protected": b.is_protected,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "branches": branches_json,
    })))
}

/// Delete a project.
///
/// DELETE /projects/:id
///
/// Deletes the project and all associated data:
/// - Cancels all pending/running jobs
/// - Deletes all jobs for the project
/// - Deletes the project (cascades to memories, links, chunks, etc.)
/// - Deletes the Qdrant vector collection
///
/// This action is irreversible.
#[axum::debug_handler]
async fn delete_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>> {
    // First fetch the project to get its actual ID (in case user passed a slug)
    let existing = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;

    info!(project_id = %existing.id, slug = %existing.slug, "Deleting project and all associated data");

    // Notify services (e.g. FileWatcher) before data is removed
    state
        .events
        .project_deleted(&existing.id, &existing.name, &existing.provider);

    // Clean up webhook on the remote provider (best-effort)
    if existing.is_remote() {
        if let Some(ref webhook_id_str) = existing.webhook_id {
            if let Ok(wh_id) = webhook_id_str.parse::<i64>() {
                let token = resolve_project_access_token(&state, &existing).await.ok();
                if let (Some(owner), Some(repo), Some(token)) =
                    (&existing.remote_owner, &existing.remote_repo, token)
                {
                    let result = match existing.provider.as_str() {
                        "github" => {
                            state
                                .github
                                .delete_webhook(owner, repo, wh_id, &token)
                                .await
                        }
                        "gitlab" => {
                            state
                                .gitlab
                                .delete_webhook(owner, repo, wh_id, &token)
                                .await
                        }
                        _ => Ok(()),
                    };
                    match result {
                        Ok(()) => {
                            info!(project_id = %existing.id, "Deleted webhook from remote provider")
                        }
                        Err(e) => warn!(
                            project_id = %existing.id,
                            error = %e,
                            "Failed to delete webhook from remote -- may need manual cleanup"
                        ),
                    }
                }
            }
        }
    }

    // 1. Cancel all pending/running jobs for this project
    let cancelled_jobs =
        crate::db::cancel_project_jobs(&state.db, &existing.id, "Project deleted").await?;
    if cancelled_jobs > 0 {
        info!(project_id = %existing.id, count = cancelled_jobs, "Cancelled pending jobs");
    }

    // 2. Delete all jobs for this project (including completed/failed)
    let deleted_jobs = crate::db::delete_project_jobs(&state.db, &existing.id).await?;
    if deleted_jobs > 0 {
        info!(project_id = %existing.id, count = deleted_jobs, "Deleted jobs");
    }

    // 3. Delete project and all associated data (cascade handled by DB)
    // This deletes: memories, memory_links, chunks, project_members, etc.
    crate::db::delete_project(&state.db, &existing.id).await?;

    // 4. Delete Qdrant collection (vector database cleanup)
    match state.qdrant.delete_collection(&existing.slug).await {
        Ok(()) => info!(slug = %existing.slug, "Deleted Qdrant collection"),
        Err(e) => warn!(error = %e, slug = %existing.slug, "Failed to delete Qdrant collection"),
    }

    info!(
        project_id = %existing.id,
        slug = %existing.slug,
        "Project deletion complete"
    );

    Ok(Json(serde_json::json!({
        "deleted": true,
        "id": existing.id,
        "jobs_cancelled": cancelled_jobs,
        "jobs_deleted": deleted_jobs
    })))
}

/// Get project statistics.
///
/// GET /projects/:id/stats
///
/// Returns detailed statistics for a project including memory counts,
/// vector counts, and more.
#[axum::debug_handler]
async fn get_project_stats(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProjectStatsResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;

    // Get total memories
    let total_memories = crate::db::count_project_memories(&state.db, &project.id).await? as u64;

    // Get memories by type
    use crate::db::MemoryType;
    let memories_by_type = MemoryTypeCounts {
        codebase: crate::db::count_project_memories_by_type(
            &state.db,
            &project.id,
            MemoryType::Codebase,
        )
        .await
        .unwrap_or(0) as u64,
        session: crate::db::count_project_memories_by_type(
            &state.db,
            &project.id,
            MemoryType::Session,
        )
        .await
        .unwrap_or(0) as u64,
        decision: crate::db::count_project_memories_by_type(
            &state.db,
            &project.id,
            MemoryType::Decision,
        )
        .await
        .unwrap_or(0) as u64,
        spec: crate::db::count_project_memories_by_type(&state.db, &project.id, MemoryType::Spec)
            .await
            .unwrap_or(0) as u64,
        commit: crate::db::count_project_memories_by_type(
            &state.db,
            &project.id,
            MemoryType::Commit,
        )
        .await
        .unwrap_or(0) as u64,
        pr: crate::db::count_project_memories_by_type(&state.db, &project.id, MemoryType::Pr)
            .await
            .unwrap_or(0) as u64,
        task: crate::db::count_project_memories_by_type(&state.db, &project.id, MemoryType::Task)
            .await
            .unwrap_or(0) as u64,
        general: crate::db::count_project_memories_by_type(
            &state.db,
            &project.id,
            MemoryType::General,
        )
        .await
        .unwrap_or(0) as u64,
    };

    // Get memories by source
    let memories_by_source = MemorySourceCounts {
        file: crate::db::count_project_memories_by_source(&state.db, &project.id, "file")
            .await
            .unwrap_or(0) as u64,
        agent: crate::db::count_project_memories_by_source(&state.db, &project.id, "agent")
            .await
            .unwrap_or(0) as u64,
        git: crate::db::count_project_memories_by_source(&state.db, &project.id, "git")
            .await
            .unwrap_or(0) as u64,
    };

    // Get total links
    let total_links = crate::db::count_project_links(&state.db, &project.id)
        .await
        .unwrap_or(0) as u64;

    // Get vector count from Qdrant
    let total_vectors = state
        .qdrant
        .collection_info(&project.slug)
        .await
        .map(|info| info.points_count)
        .unwrap_or(0);

    Ok(Json(ProjectStatsResponse {
        project_id: project.id.parse().unwrap_or_default(),
        project_slug: project.slug,
        total_memories,
        memories_by_type,
        memories_by_source,
        total_links,
        total_vectors,
    }))
}

/// Get comprehensive project status.
///
/// GET /projects/:id/status
///
/// Returns complete status information including:
/// - Project info and health
/// - SQLite database statistics (memories, links, attachments)
/// - Qdrant vector database statistics
/// - Job queue status and recent jobs
/// - Filesystem status (for local projects)
/// - Indexing status
/// - All relevant timestamps
#[axum::debug_handler]
async fn get_project_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProjectStatusResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;

    // ========================================================================
    // Project Info
    // ========================================================================
    let project_info = ProjectInfo {
        id: project.id.clone(),
        slug: project.slug.clone(),
        name: project.name.clone(),
        description: project.description.clone(),
        provider: project.provider.clone(),
        root_path: Some(project.root_path.clone()),
        remote_owner: project.remote_owner.clone(),
        remote_repo: project.remote_repo.clone(),
        remote_branch: project.remote_branch.clone(),
    };

    // ========================================================================
    // Database Stats
    // ========================================================================
    let total_memories = crate::db::count_project_memories(&state.db, &project.id).await? as u64;

    use crate::db::MemoryType;
    let memories_by_type = MemoryTypeCounts {
        codebase: crate::db::count_project_memories_by_type(
            &state.db,
            &project.id,
            MemoryType::Codebase,
        )
        .await
        .unwrap_or(0) as u64,
        session: crate::db::count_project_memories_by_type(
            &state.db,
            &project.id,
            MemoryType::Session,
        )
        .await
        .unwrap_or(0) as u64,
        decision: crate::db::count_project_memories_by_type(
            &state.db,
            &project.id,
            MemoryType::Decision,
        )
        .await
        .unwrap_or(0) as u64,
        spec: crate::db::count_project_memories_by_type(&state.db, &project.id, MemoryType::Spec)
            .await
            .unwrap_or(0) as u64,
        commit: crate::db::count_project_memories_by_type(
            &state.db,
            &project.id,
            MemoryType::Commit,
        )
        .await
        .unwrap_or(0) as u64,
        pr: crate::db::count_project_memories_by_type(&state.db, &project.id, MemoryType::Pr)
            .await
            .unwrap_or(0) as u64,
        task: crate::db::count_project_memories_by_type(&state.db, &project.id, MemoryType::Task)
            .await
            .unwrap_or(0) as u64,
        general: crate::db::count_project_memories_by_type(
            &state.db,
            &project.id,
            MemoryType::General,
        )
        .await
        .unwrap_or(0) as u64,
    };

    let memories_by_source = MemorySourceCounts {
        file: crate::db::count_project_memories_by_source(&state.db, &project.id, "file")
            .await
            .unwrap_or(0) as u64,
        agent: crate::db::count_project_memories_by_source(&state.db, &project.id, "agent")
            .await
            .unwrap_or(0) as u64,
        git: crate::db::count_project_memories_by_source(&state.db, &project.id, "git")
            .await
            .unwrap_or(0) as u64,
    };

    let total_links = crate::db::count_project_links(&state.db, &project.id)
        .await
        .unwrap_or(0) as u64;
    let total_attachments = crate::db::count_project_attachments(&state.db, &project.id)
        .await
        .unwrap_or(0) as u64;

    // Estimate database size (rough calculation based on row counts)
    let estimated_db_size = (total_memories * 2048) + (total_links * 128);

    let database_stats = DatabaseStats {
        total_memories,
        memories_by_type,
        memories_by_source,
        total_links,
        total_attachments,
        estimated_size_bytes: estimated_db_size,
    };

    // ========================================================================
    // Vector DB Stats
    // ========================================================================
    let collection_info = state.qdrant.collection_info(&project.slug).await;
    let (collection_exists, total_vectors, dimension) = match &collection_info {
        Ok(info) => (info.exists, info.points_count, info.dimension),
        Err(_) => (false, 0, 0),
    };

    // Expected vectors = one per memory (chunks are now memories too)
    let expected_vectors = total_memories;
    let vector_sync_status = VectorSyncStatus {
        expected_count: expected_vectors,
        vector_count: total_vectors,
        in_sync: expected_vectors == total_vectors,
        difference: expected_vectors as i64 - total_vectors as i64,
    };

    let vector_db_stats = VectorDbStats {
        collection_name: format!("fold_{}", project.slug),
        exists: collection_exists,
        total_vectors,
        memory_vectors: total_memories,
        dimension,
        sync_status: vector_sync_status,
    };

    // ========================================================================
    // Job Stats
    // ========================================================================
    let job_stats_raw = crate::db::get_project_job_stats(&state.db, &project.id).await?;

    use crate::db::JobType;
    let jobs_by_type = JobTypeCounts {
        index_repo: crate::db::count_project_jobs_by_type(
            &state.db,
            &project.id,
            JobType::IndexRepo,
        )
        .await
        .unwrap_or(0) as u64,
        reindex_repo: crate::db::count_project_jobs_by_type(
            &state.db,
            &project.id,
            JobType::ReindexRepo,
        )
        .await
        .unwrap_or(0) as u64,
        index_history: crate::db::count_project_jobs_by_type(
            &state.db,
            &project.id,
            JobType::IndexHistory,
        )
        .await
        .unwrap_or(0) as u64,
        sync_metadata: crate::db::count_project_jobs_by_type(
            &state.db,
            &project.id,
            JobType::SyncMetadata,
        )
        .await
        .unwrap_or(0) as u64,
        process_webhook: crate::db::count_project_jobs_by_type(
            &state.db,
            &project.id,
            JobType::ProcessWebhook,
        )
        .await
        .unwrap_or(0) as u64,
        generate_summary: crate::db::count_project_jobs_by_type(
            &state.db,
            &project.id,
            JobType::GenerateSummary,
        )
        .await
        .unwrap_or(0) as u64,
        custom: crate::db::count_project_jobs_by_type(&state.db, &project.id, JobType::Custom)
            .await
            .unwrap_or(0) as u64,
    };

    let job_stats = JobStats {
        total: job_stats_raw.total as u64,
        pending: job_stats_raw.pending as u64,
        running: job_stats_raw.running as u64,
        completed: job_stats_raw.completed as u64,
        failed: job_stats_raw.failed as u64,
        paused: job_stats_raw.paused as u64,
        completed_24h: job_stats_raw.completed_24h as u64,
        failed_24h: job_stats_raw.failed_24h as u64,
        by_type: jobs_by_type,
    };

    // Get recent jobs
    let recent_jobs_raw = crate::db::list_project_jobs(&state.db, &project.id, 10, 0).await?;
    let recent_jobs: Vec<RecentJob> = recent_jobs_raw
        .into_iter()
        .map(|j| {
            let progress = j.total_items.map(|total| {
                if total == 0 {
                    100
                } else {
                    ((j.processed_items as f64 / total as f64) * 100.0) as u32
                }
            });
            RecentJob {
                id: j.id,
                job_type: j.job_type,
                status: j.status,
                progress,
                created_at: parse_datetime(&j.created_at),
                completed_at: j.completed_at.map(|s| parse_datetime(&s)),
                error: j.error,
            }
        })
        .collect();

    // ========================================================================
    // Filesystem Stats (for local projects)
    // ========================================================================
    let filesystem = {
        let root_path = &project.root_path;
        let root = std::path::Path::new(root_path);
        let root_exists = root.exists();
        let fold_dir = root.join("fold");
        let fold_dir_exists = fold_dir.exists();

        // Estimate indexable files using the project's actual patterns
        let indexable_estimate = if root_exists {
            let include = project.index_patterns_vec();
            let exclude = project.effective_ignore_patterns();
            count_indexable_files(root_path, &include, &exclude).unwrap_or(0)
        } else {
            0
        };

        // Count distinct files already indexed in the DB
        let indexed_files = crate::db::count_distinct_indexed_files(&state.db, &project.id)
            .await
            .unwrap_or(0) as u64;

        // Get fold/ directory size
        let fold_size = if fold_dir_exists {
            dir_size(&fold_dir).unwrap_or(0)
        } else {
            0
        };

        Some(FilesystemStats {
            root_exists,
            fold_dir_exists,
            indexable_files_estimate: indexable_estimate,
            indexed_files_count: indexed_files,
            fold_dir_size_bytes: fold_size,
        })
    };

    // ========================================================================
    // Indexing Status
    // ========================================================================
    let running_index_job =
        crate::db::get_running_project_job(&state.db, &project.id, JobType::ReindexRepo).await?;

    let (indexing_in_progress, current_job_id, index_progress) = match &running_index_job {
        Some(job) => {
            let progress = job.total_items.map(|total| {
                if total == 0 {
                    0
                } else {
                    ((job.processed_items as f64 / total as f64) * 100.0) as u32
                }
            });
            (true, Some(job.id.clone()), progress)
        }
        None => (false, None, None),
    };

    // Get last successful index job
    let last_index_job = crate::db::list_project_jobs(&state.db, &project.id, 50, 0)
        .await?
        .into_iter()
        .find(|j| {
            (j.job_type == "reindex_repo" || j.job_type == "index_repo") && j.status == "completed"
        });

    let (last_indexed_at, last_duration_secs) = match last_index_job {
        Some(job) => {
            let completed = job.completed_at.map(|s| parse_datetime(&s));
            let started = job.started_at.map(|s| parse_datetime(&s));
            let duration = match (started, completed) {
                (Some(s), Some(c)) => Some((c - s).num_seconds() as u64),
                _ => None,
            };
            (completed, duration)
        }
        None => (None, None),
    };

    let indexing_status = IndexingStatus {
        in_progress: indexing_in_progress,
        current_job_id,
        progress: index_progress,
        last_indexed_at,
        last_duration_secs,
    };

    // ========================================================================
    // Health Assessment
    // ========================================================================
    let mut issues = Vec::new();
    let accessible = std::path::Path::new(&project.root_path).exists();

    if !accessible {
        if project.is_remote() {
            issues.push(format!(
                "Local clone does not exist yet at {} (will be created on first index)",
                project.root_path
            ));
        } else {
            issues.push(format!(
                "Project root path does not exist: {}",
                project.root_path
            ));
        }
    }
    if !collection_exists {
        issues.push("Vector collection not found in Qdrant".to_string());
    }
    // Vector sync mismatch is not an issue — it just means embedding is in progress.
    // The sync_status fields (expected_count, vector_count, difference) are already
    // exposed in the API response for the UI to show as a percentage.
    if job_stats_raw.failed_24h > 0 {
        issues.push(format!(
            "{} failed jobs in last 24h",
            job_stats_raw.failed_24h
        ));
    }
    if job_stats_raw.paused > 0 {
        issues.push(format!(
            "{} jobs paused (waiting for resources)",
            job_stats_raw.paused
        ));
    }

    let health_status = if issues.is_empty() {
        "healthy"
    } else if issues.len() == 1 && job_stats_raw.paused > 0 {
        "degraded"
    } else if !accessible || !collection_exists {
        "unhealthy"
    } else {
        "degraded"
    };

    let health = HealthInfo {
        status: health_status.to_string(),
        accessible,
        vector_collection_exists: collection_exists,
        has_recent_failures: job_stats_raw.failed_24h > 0,
        indexing_in_progress,
        issues,
    };

    // ========================================================================
    // Timestamps
    // ========================================================================
    // Get last memory created timestamp
    let last_memory = crate::db::get_latest_project_memory(&state.db, &project.id)
        .await
        .ok();
    let last_memory_created_at = last_memory.map(|m| parse_datetime(&m.created_at));

    let timestamps = ProjectTimestamps {
        created_at: parse_datetime(&project.created_at),
        updated_at: parse_datetime(&project.updated_at),
        last_indexed_at,
        last_job_completed_at: job_stats_raw.last_completed_at.map(|s| parse_datetime(&s)),
        last_job_failed_at: job_stats_raw.last_failed_at.map(|s| parse_datetime(&s)),
        last_memory_created_at,
    };

    Ok(Json(ProjectStatusResponse {
        project: project_info,
        health,
        database: database_stats,
        vector_db: vector_db_stats,
        jobs: job_stats,
        recent_jobs,
        filesystem,
        indexing: indexing_status,
        timestamps,
    }))
}

/// Parse a datetime string to DateTime<Utc>.
fn parse_datetime(s: &str) -> DateTime<Utc> {
    use chrono::NaiveDateTime;
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").map(|ndt| ndt.and_utc()))
        .unwrap_or_else(|_| Utc::now())
}

/// Count indexable files using the project's actual index/ignore patterns.
///
/// Mirrors the indexer's `find_files` logic so the estimate matches reality.
fn count_indexable_files(
    root: &str,
    include_patterns: &[String],
    exclude_patterns: &[String],
) -> Option<u64> {
    fn matches_glob(path: &str, patterns: &[String]) -> bool {
        for pattern in patterns {
            if glob::Pattern::new(pattern)
                .map(|p| p.matches(path))
                .unwrap_or(false)
            {
                return true;
            }
        }
        false
    }

    fn visit_dir(
        path: &std::path::Path,
        root: &std::path::Path,
        include: &[String],
        exclude: &[String],
        count: &mut u64,
    ) {
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");

            // Check exclusions first (same as indexer)
            if matches_glob(&rel_path, exclude) {
                continue;
            }

            // Skip .fold/ metadata directory (same as indexer)
            if rel_path == ".fold" || rel_path.starts_with(".fold/") {
                continue;
            }

            if path.is_dir() {
                visit_dir(&path, root, include, exclude, count);
            } else if path.is_file() && matches_glob(&rel_path, include) {
                *count += 1;
            }
        }
    }

    let mut count = 0u64;
    let root_path = std::path::Path::new(root);
    visit_dir(
        root_path,
        root_path,
        include_patterns,
        exclude_patterns,
        &mut count,
    );
    Some(count)
}

/// Calculate directory size in bytes.
fn dir_size(path: &std::path::Path) -> Option<u64> {
    let mut size = 0u64;

    fn visit(path: &std::path::Path, size: &mut u64) {
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    visit(&path, size);
                } else if let Ok(meta) = path.metadata() {
                    *size += meta.len();
                }
            }
        }
    }

    visit(path, &mut size);
    Some(size)
}

// ============================================================================
// Helper Functions
// ============================================================================

/// Parse a project ID from either UUID or slug format.
#[allow(dead_code)]
fn parse_project_id(id: &str) -> Result<ProjectIdent> {
    if let Ok(uuid) = Uuid::parse_str(id) {
        Ok(ProjectIdent::Id(uuid))
    } else {
        Ok(ProjectIdent::Slug(id.to_string()))
    }
}

/// Project identifier - either UUID or slug.
#[derive(Debug)]
#[allow(dead_code)]
pub enum ProjectIdent {
    Id(Uuid),
    Slug(String),
}

/// Check if a string is a valid project slug.
fn is_valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

// ============================================================================
// Project Members Routes
// ============================================================================

/// Build project members routes.
///
/// These routes use the full path pattern /:project_id/members.
///
/// Read operations require project read access; write operations require
/// project write access. Membership management without these guards would
/// let any authenticated user enumerate or modify the members of any
/// project (cross-tenant IDOR).
pub fn members_routes(state: AppState) -> Router<AppState> {
    let read = Router::new()
        .route("/:project_id/members", get(list_members))
        .route("/:project_id/members/:user_id", get(get_member))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_project_read,
        ));
    let write = Router::new()
        .route("/:project_id/members", post(add_member))
        .route(
            "/:project_id/members/:user_id",
            put(update_member)
                .patch(update_member)
                .delete(remove_member),
        )
        .layer(middleware::from_fn_with_state(
            state,
            require_project_write,
        ));
    read.merge(write)
}

// ============================================================================
// Member Request/Response Types
// ============================================================================

/// Request to add a member to a project.
#[derive(Debug, Deserialize)]
pub struct AddMemberRequest {
    /// User ID to add
    pub user_id: String,
    /// Role: "member" (read/write) or "viewer" (read-only)
    #[serde(default = "default_role")]
    pub role: String,
}

fn default_role() -> String {
    "viewer".to_string()
}

/// Request to update a member's role.
#[derive(Debug, Deserialize)]
pub struct UpdateMemberRequest {
    /// Role: "member" (read/write) or "viewer" (read-only)
    pub role: String,
}

/// Member response.
#[derive(Debug, Serialize)]
pub struct MemberResponse {
    pub user_id: String,
    pub project_id: String,
    pub role: String,
    pub can_write: bool,
    pub added_by: Option<String>,
    pub created_at: DateTime<Utc>,
    // User info (when available)
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
}

/// List members response.
#[derive(Debug, Serialize)]
pub struct ListMembersResponse {
    pub members: Vec<MemberResponse>,
    pub total: u32,
}

// ============================================================================
// Member Handlers
// ============================================================================

/// List all members of a project.
///
/// GET /projects/:project_id/members
#[axum::debug_handler]
async fn list_members(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
) -> Result<Json<ListMembersResponse>> {
    // Verify project exists
    let project = crate::db::get_project_by_id_or_slug(&state.db, &project_id).await?;

    // Get members with user details
    let members = crate::db::list_project_members_with_users(&state.db, &project.id).await?;

    let member_responses: Vec<MemberResponse> = members
        .into_iter()
        .map(|m| MemberResponse {
            user_id: m.user_id,
            project_id: m.project_id,
            role: m.role.clone(),
            can_write: m.role == "member",
            added_by: m.added_by,
            created_at: m.created_at.parse().unwrap_or_else(|_| Utc::now()),
            email: m.email,
            display_name: m.display_name,
            avatar_url: m.avatar_url,
        })
        .collect();

    let total = member_responses.len() as u32;

    Ok(Json(ListMembersResponse {
        members: member_responses,
        total,
    }))
}

/// Add a member to a project.
///
/// POST /projects/:project_id/members
#[axum::debug_handler]
async fn add_member(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    axum::Extension(auth): axum::Extension<crate::middleware::AuthContext>,
    Json(request): Json<AddMemberRequest>,
) -> Result<Json<MemberResponse>> {
    // Verify project exists
    let project = crate::db::get_project_by_id_or_slug(&state.db, &project_id).await?;

    // Verify user exists
    let _ = crate::db::get_user(&state.db, &request.user_id).await?;

    // Validate role
    if request.role != "member" && request.role != "viewer" {
        return Err(Error::Validation(
            "Role must be 'member' or 'viewer'".into(),
        ));
    }

    let added_by = Some(auth.user_id.as_str());

    let member = crate::db::add_project_member(
        &state.db,
        &project.id,
        &request.user_id,
        &request.role,
        added_by,
    )
    .await?;

    Ok(Json(MemberResponse {
        user_id: member.user_id,
        project_id: member.project_id,
        role: member.role.clone(),
        can_write: member.role == "member",
        added_by: member.added_by,
        created_at: member.created_at.parse().unwrap_or_else(|_| Utc::now()),
        email: None,
        display_name: None,
        avatar_url: None,
    }))
}

/// Get a specific member of a project.
///
/// GET /projects/:project_id/members/:user_id
#[axum::debug_handler]
async fn get_member(
    State(state): State<AppState>,
    Path((project_id, user_id)): Path<(String, String)>,
) -> Result<Json<MemberResponse>> {
    // Verify project exists
    let project = crate::db::get_project_by_id_or_slug(&state.db, &project_id).await?;

    let member = crate::db::get_project_member(&state.db, &project.id, &user_id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Member not found: {}", user_id)))?;

    Ok(Json(MemberResponse {
        user_id: member.user_id,
        project_id: member.project_id,
        role: member.role.clone(),
        can_write: member.role == "member",
        added_by: member.added_by,
        created_at: member.created_at.parse().unwrap_or_else(|_| Utc::now()),
        email: None,
        display_name: None,
        avatar_url: None,
    }))
}

/// Update a member's role.
///
/// PUT/PATCH /projects/:project_id/members/:user_id
#[axum::debug_handler]
async fn update_member(
    State(state): State<AppState>,
    Path((project_id, user_id)): Path<(String, String)>,
    Json(request): Json<UpdateMemberRequest>,
) -> Result<Json<MemberResponse>> {
    // Verify project exists
    let project = crate::db::get_project_by_id_or_slug(&state.db, &project_id).await?;

    // Validate role
    if request.role != "member" && request.role != "viewer" {
        return Err(Error::Validation(
            "Role must be 'member' or 'viewer'".into(),
        ));
    }

    let member =
        crate::db::update_project_member_role(&state.db, &project.id, &user_id, &request.role)
            .await?
            .ok_or_else(|| Error::NotFound(format!("Member not found: {}", user_id)))?;

    Ok(Json(MemberResponse {
        user_id: member.user_id,
        project_id: member.project_id,
        role: member.role.clone(),
        can_write: member.role == "member",
        added_by: member.added_by,
        created_at: member.created_at.parse().unwrap_or_else(|_| Utc::now()),
        email: None,
        display_name: None,
        avatar_url: None,
    }))
}

/// Remove a member from a project.
///
/// DELETE /projects/:project_id/members/:user_id
#[axum::debug_handler]
async fn remove_member(
    State(state): State<AppState>,
    Path((project_id, user_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>> {
    // Verify project exists
    let project = crate::db::get_project_by_id_or_slug(&state.db, &project_id).await?;

    let removed = crate::db::remove_project_member(&state.db, &project.id, &user_id).await?;

    if !removed {
        return Err(Error::NotFound(format!("Member not found: {}", user_id)));
    }

    Ok(Json(serde_json::json!({
        "removed": true,
        "user_id": user_id,
        "project_id": project.id
    })))
}

// ============================================================================
// Project Group Members Routes
// ============================================================================

/// Build project group members routes.
///
/// Same isolation rationale as `members_routes`: read = project_read,
/// write = project_write. Without these layers, any authenticated user
/// could list or modify which groups a foreign project belongs to.
pub fn group_members_routes(state: AppState) -> Router<AppState> {
    let read = Router::new()
        .route("/:project_id/group-members", get(list_group_members))
        .route(
            "/:project_id/group-members/:group_id",
            get(get_group_member),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_project_read,
        ));
    let write = Router::new()
        .route("/:project_id/group-members", post(add_group_member))
        .route(
            "/:project_id/group-members/:group_id",
            put(update_group_member)
                .patch(update_group_member)
                .delete(remove_group_member),
        )
        .layer(middleware::from_fn_with_state(
            state,
            require_project_write,
        ));
    read.merge(write)
}

// ============================================================================
// Group Member Request/Response Types
// ============================================================================

/// Request to add a group to a project.
#[derive(Debug, Deserialize)]
pub struct AddGroupMemberRequest {
    /// Group ID to add
    pub group_id: String,
    /// Role: "member" (read/write) or "viewer" (read-only)
    #[serde(default = "default_role")]
    pub role: String,
}

/// Group member response.
#[derive(Debug, Serialize)]
pub struct GroupMemberResponse {
    pub group_id: String,
    pub project_id: String,
    pub role: String,
    pub can_write: bool,
    pub added_by: Option<String>,
    pub created_at: DateTime<Utc>,
    pub name: String,
    pub description: Option<String>,
}

/// List group members response.
#[derive(Debug, Serialize)]
pub struct ListGroupMembersResponse {
    pub group_members: Vec<GroupMemberResponse>,
    pub total: u32,
}

// ============================================================================
// Group Member Handlers
// ============================================================================

/// List all group members of a project.
///
/// GET /projects/:project_id/group-members
#[axum::debug_handler]
async fn list_group_members(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
) -> Result<Json<ListGroupMembersResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &project_id).await?;
    let members = crate::db::list_project_group_members_with_groups(&state.db, &project.id).await?;

    let group_members: Vec<GroupMemberResponse> = members
        .into_iter()
        .map(|m| GroupMemberResponse {
            group_id: m.group_id,
            project_id: m.project_id,
            role: m.role.clone(),
            can_write: m.role == "member",
            added_by: m.added_by,
            created_at: m.created_at.parse().unwrap_or_else(|_| Utc::now()),
            name: m.name,
            description: m.description,
        })
        .collect();

    let total = group_members.len() as u32;

    Ok(Json(ListGroupMembersResponse {
        group_members,
        total,
    }))
}

/// Add a group to a project.
///
/// POST /projects/:project_id/group-members
#[axum::debug_handler]
async fn add_group_member(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    axum::Extension(auth): axum::Extension<crate::middleware::AuthContext>,
    Json(request): Json<AddGroupMemberRequest>,
) -> Result<Json<GroupMemberResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &project_id).await?;

    // Verify group exists
    let group = crate::db::get_group(&state.db, &request.group_id).await?;

    // Validate role
    if request.role != "member" && request.role != "viewer" {
        return Err(Error::Validation(
            "Role must be 'member' or 'viewer'".into(),
        ));
    }

    let added_by = Some(auth.user_id.as_str());

    let member = crate::db::add_project_group_member(
        &state.db,
        &project.id,
        &request.group_id,
        &request.role,
        added_by,
    )
    .await?;

    Ok(Json(GroupMemberResponse {
        group_id: member.group_id,
        project_id: member.project_id,
        role: member.role.clone(),
        can_write: member.role == "member",
        added_by: member.added_by,
        created_at: member.created_at.parse().unwrap_or_else(|_| Utc::now()),
        name: group.name,
        description: group.description,
    }))
}

/// Get a specific group member of a project.
///
/// GET /projects/:project_id/group-members/:group_id
#[axum::debug_handler]
async fn get_group_member(
    State(state): State<AppState>,
    Path((project_id, group_id)): Path<(String, String)>,
) -> Result<Json<GroupMemberResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &project_id).await?;

    let member = crate::db::get_project_group_member(&state.db, &project.id, &group_id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Group member not found: {}", group_id)))?;

    let group = crate::db::get_group(&state.db, &group_id).await?;

    Ok(Json(GroupMemberResponse {
        group_id: member.group_id,
        project_id: member.project_id,
        role: member.role.clone(),
        can_write: member.role == "member",
        added_by: member.added_by,
        created_at: member.created_at.parse().unwrap_or_else(|_| Utc::now()),
        name: group.name,
        description: group.description,
    }))
}

/// Update a group member's role.
///
/// PUT/PATCH /projects/:project_id/group-members/:group_id
#[axum::debug_handler]
async fn update_group_member(
    State(state): State<AppState>,
    Path((project_id, group_id)): Path<(String, String)>,
    Json(request): Json<UpdateMemberRequest>,
) -> Result<Json<GroupMemberResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &project_id).await?;

    if request.role != "member" && request.role != "viewer" {
        return Err(Error::Validation(
            "Role must be 'member' or 'viewer'".into(),
        ));
    }

    let member = crate::db::update_project_group_member_role(
        &state.db,
        &project.id,
        &group_id,
        &request.role,
    )
    .await?
    .ok_or_else(|| Error::NotFound(format!("Group member not found: {}", group_id)))?;

    let group = crate::db::get_group(&state.db, &group_id).await?;

    Ok(Json(GroupMemberResponse {
        group_id: member.group_id,
        project_id: member.project_id,
        role: member.role.clone(),
        can_write: member.role == "member",
        added_by: member.added_by,
        created_at: member.created_at.parse().unwrap_or_else(|_| Utc::now()),
        name: group.name,
        description: group.description,
    }))
}

/// Remove a group from a project.
///
/// DELETE /projects/:project_id/group-members/:group_id
#[axum::debug_handler]
async fn remove_group_member(
    State(state): State<AppState>,
    Path((project_id, group_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &project_id).await?;

    let removed = crate::db::remove_project_group_member(&state.db, &project.id, &group_id).await?;

    if !removed {
        return Err(Error::NotFound(format!(
            "Group member not found: {}",
            group_id
        )));
    }

    Ok(Json(serde_json::json!({
        "removed": true,
        "group_id": group_id,
        "project_id": project.id
    })))
}

// ============================================================================
// Algorithm Configuration Routes
// ============================================================================

/// Build algorithm configuration routes.
///
/// Mounted under /projects/:project_id/config. Read requires project read
/// access, write requires project write access. Without these layers any
/// authenticated user could read or, worse, *rewrite* the decay algorithm
/// parameters of any project (an integrity attack on search ranking).
pub fn config_routes(state: AppState) -> Router<AppState> {
    let read = Router::new()
        .route("/algorithm", get(get_algorithm_config))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_project_read,
        ));
    let write = Router::new()
        .route("/algorithm", put(update_algorithm_config))
        .layer(middleware::from_fn_with_state(
            state,
            require_project_write,
        ));
    read.merge(write)
}

// ============================================================================
// Algorithm Config Request/Response Types
// ============================================================================

/// Algorithm configuration response.
#[derive(Debug, Serialize)]
pub struct AlgorithmConfigResponse {
    /// Weight for retrieval strength vs semantic similarity (0.0-1.0)
    /// 0.0 = pure semantic, 1.0 = pure strength-based
    pub strength_weight: f64,
    /// Half-life in days for memory decay
    /// Shorter values favour very recent memories
    pub decay_half_life_days: f64,
    /// Recency-curve floor (0.0-1.0). Strength decays toward this value instead
    /// of 0, so age costs a bounded amount and then plateaus. 0.0 = unbounded
    /// decay, 1.0 = recency ignored.
    pub decay_strength_floor: f64,
    /// Author patterns to ignore during webhook processing
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ignored_commit_authors: Vec<String>,
}

/// Request to update algorithm configuration.
#[derive(Debug, Deserialize)]
pub struct UpdateAlgorithmConfigRequest {
    /// Weight for retrieval strength vs semantic similarity (0.0-1.0)
    pub strength_weight: Option<f64>,
    /// Half-life in days for memory decay
    pub decay_half_life_days: Option<f64>,
    /// Recency-curve floor (0.0-1.0); see AlgorithmConfigResponse.
    pub decay_strength_floor: Option<f64>,
    /// Author patterns to ignore during webhook processing
    pub ignored_commit_authors: Option<Vec<String>>,
}

// ============================================================================
// Algorithm Config Handlers
// ============================================================================

/// Get algorithm configuration for a project.
///
/// GET /projects/:project_id/config/algorithm
///
/// Returns the decay algorithm parameters and ignored commit authors.
#[axum::debug_handler]
async fn get_algorithm_config(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
) -> Result<Json<AlgorithmConfigResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &project_id).await?;

    let ignored_authors = project
        .ignored_commit_authors
        .as_ref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();

    Ok(Json(AlgorithmConfigResponse {
        strength_weight: project.decay_strength_weight.unwrap_or(0.3),
        decay_half_life_days: project.decay_half_life_days.unwrap_or(30.0),
        decay_strength_floor: project
            .decay_strength_floor
            .unwrap_or(crate::services::decay::DEFAULT_STRENGTH_FLOOR),
        ignored_commit_authors: ignored_authors,
    }))
}

/// Update algorithm configuration for a project.
///
/// PUT /projects/:project_id/config/algorithm
///
/// Updates the decay algorithm parameters and/or ignored commit authors.
#[axum::debug_handler]
async fn update_algorithm_config(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    Json(request): Json<UpdateAlgorithmConfigRequest>,
) -> Result<Json<AlgorithmConfigResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &project_id).await?;

    // Validate strength_weight range
    if let Some(weight) = request.strength_weight {
        if !(0.0..=1.0).contains(&weight) {
            return Err(Error::Validation(
                "strength_weight must be between 0.0 and 1.0".into(),
            ));
        }
    }

    // Validate decay_half_life_days
    if let Some(half_life) = request.decay_half_life_days {
        if half_life < 1.0 {
            return Err(Error::Validation(
                "decay_half_life_days must be at least 1.0".into(),
            ));
        }
    }

    // Validate decay_strength_floor range
    if let Some(floor) = request.decay_strength_floor {
        if !(0.0..=1.0).contains(&floor) {
            return Err(Error::Validation(
                "decay_strength_floor must be between 0.0 and 1.0".into(),
            ));
        }
    }

    // Build update
    let input = crate::db::UpdateAlgorithmConfig {
        decay_strength_weight: request.strength_weight,
        decay_half_life_days: request.decay_half_life_days,
        decay_strength_floor: request.decay_strength_floor,
        ignored_commit_authors: request
            .ignored_commit_authors
            .and_then(|authors| serde_json::to_string(&authors).ok()),
    };

    let updated = crate::db::update_algorithm_config(&state.db, &project.id, input).await?;

    let ignored_authors = updated
        .ignored_commit_authors
        .as_ref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();

    Ok(Json(AlgorithmConfigResponse {
        strength_weight: updated.decay_strength_weight.unwrap_or(0.3),
        decay_half_life_days: updated.decay_half_life_days.unwrap_or(30.0),
        decay_strength_floor: updated
            .decay_strength_floor
            .unwrap_or(crate::services::decay::DEFAULT_STRENGTH_FLOOR),
        ignored_commit_authors: ignored_authors,
    }))
}

// ============================================================================
// Reindex and Sync Endpoints
// ============================================================================

/// Response for reindex operation.
#[derive(Debug, Serialize)]
pub struct ReindexResponse {
    pub job_id: Uuid,
    pub status: String,
    pub message: String,
}

/// Response for sync operation.
#[derive(Debug, Serialize)]
pub struct SyncResponse {
    pub project_id: Uuid,
    pub new_commits: usize,
    pub job_id: Option<Uuid>,
    pub message: String,
}

/// Reindex all files in a project.
///
/// POST /projects/:id/reindex
///
/// Starts a background job to scan and re-index all files in the project's root path.
#[axum::debug_handler]
async fn reindex_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<ReindexRequest>>,
) -> Result<Json<ReindexResponse>> {
    // Verify project exists
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;

    // `force` bypasses content-hash change detection: every file is
    // re-summarised and re-embedded. Use after chunker/summariser changes.
    let force = body.map(|Json(b)| b.force).unwrap_or(false);

    // Create background job for reindexing (deduplicated per project)
    let job_id = crate::models::new_id();
    let result = crate::db::create_project_job_deduplicated(
        &state.db,
        crate::db::CreateJob::new(job_id.clone(), crate::db::JobType::ReindexRepo)
            .with_project(&project.id)
            .with_payload(serde_json::json!({ "force": force })),
    )
    .await?;

    // A force reindex also resets the commit-sync cursor and queues a full
    // commit history re-sync, so commit memories are rebuilt alongside files.
    if force && project.is_remote() {
        crate::db::reset_project_sync_cursor(&state.db, &project.id).await?;

        let sync_job_id = crate::models::new_id();
        match crate::db::create_project_job_deduplicated(
            &state.db,
            crate::db::CreateJob::new(sync_job_id, crate::db::JobType::SyncCommits)
                .with_project(&project.id)
                .with_payload(serde_json::json!({ "force": true })),
        )
        .await
        {
            Ok(r) if r.is_created() => {
                info!(
                    project_slug = %project.slug,
                    job_id = %r.job().id,
                    "Queued full commit re-sync alongside force reindex"
                )
            }
            Ok(r) => {
                info!(
                    project_slug = %project.slug,
                    existing_job_id = %r.job().id,
                    "Commit sync already queued; cursor reset so it will walk the full history"
                )
            }
            Err(e) => {
                warn!(error = %e, project_slug = %project.slug, "Failed to queue commit re-sync for force reindex")
            }
        }
    }

    let job = result.job();
    let message = if result.is_created() {
        info!(
            project_id = %project.id,
            project_slug = %project.slug,
            job_id = %job.id,
            force,
            "Queued reindex job for project"
        );
        if force {
            format!(
                "Force reindex job queued for project {} (every file will be re-summarised)",
                project.slug
            )
        } else {
            format!("Reindex job queued for project {}", project.slug)
        }
    } else {
        info!(
            project_id = %project.id,
            project_slug = %project.slug,
            existing_job_id = %job.id,
            "Reindex already queued for project"
        );
        format!(
            "Reindex already in progress for project {} (job {})",
            project.slug, job.id
        )
    };

    Ok(Json(ReindexResponse {
        job_id: Uuid::parse_str(&job.id).unwrap_or_else(|_| Uuid::new_v4()),
        status: job.status.clone(),
        message,
    }))
}

/// Sync project with remote (for github/gitlab providers).
///
/// POST /projects/:id/sync
///
/// For remote providers: fetches new commits and queues indexing.
/// For local providers: triggers a file scan.
#[axum::debug_handler]
async fn sync_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<SyncResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;
    let project_uuid = Uuid::parse_str(&project.id).unwrap_or_else(|_| Uuid::new_v4());

    match project.provider.as_str() {
        "local" => {
            // For local projects, just trigger a reindex (file scan)
            let job_id = crate::models::new_id();
            let result = crate::db::create_project_job_deduplicated(
                &state.db,
                crate::db::CreateJob::new(job_id.clone(), crate::db::JobType::IndexRepo)
                    .with_project(&project.id),
            )
            .await?;

            let job = result.job();
            let message = if result.is_created() {
                info!(
                    project_id = %project.id,
                    project_slug = %project.slug,
                    job_id = %job.id,
                    "Queued index job for local project"
                );
                format!("Scan job queued for local project {}", project.slug)
            } else {
                info!(
                    project_id = %project.id,
                    project_slug = %project.slug,
                    existing_job_id = %job.id,
                    "Index already queued for local project"
                );
                format!(
                    "Index already in progress for project {} (job {})",
                    project.slug, job.id
                )
            };

            Ok(Json(SyncResponse {
                project_id: project_uuid,
                new_commits: 0,
                job_id: Some(Uuid::parse_str(&job.id).unwrap_or_else(|_| Uuid::new_v4())),
                message,
            }))
        }
        "github" | "gitlab" => {
            // Queue a file index job; the worker pulls the repo and indexes
            // changed files. Commit memories are handled by the SyncCommits
            // job, which tracks its own cursor (projects.sync_cursor).
            let job_id = crate::models::new_id();
            let result = crate::db::create_project_job_deduplicated(
                &state.db,
                crate::db::CreateJob::new(job_id.clone(), crate::db::JobType::IndexRepo)
                    .with_project(&project.id),
            )
            .await?;

            // Queue a commit sync (deduplicated): picks up everything newer
            // than the cursor, paginating as far back as needed.
            let sync_job_id = crate::models::new_id();
            match crate::db::create_project_job_deduplicated(
                &state.db,
                crate::db::CreateJob::new(sync_job_id, crate::db::JobType::SyncCommits)
                    .with_project(&project.id),
            )
            .await
            {
                Ok(r) if r.is_created() => {
                    info!(project_slug = %project.slug, job_id = %r.job().id, "Queued commit sync for remote project")
                }
                Ok(r) => {
                    info!(project_slug = %project.slug, existing_job_id = %r.job().id, "Commit sync already queued for remote project")
                }
                Err(e) => {
                    warn!(error = %e, project_slug = %project.slug, "Failed to queue commit sync job")
                }
            }

            let job = result.job();
            let message = if result.is_created() {
                info!(
                    project_id = %project.id,
                    project_slug = %project.slug,
                    job_id = %job.id,
                    "Queued index job for remote project"
                );
                format!(
                    "Sync queued for {}: file index and commit sync jobs running in background",
                    project.slug
                )
            } else {
                info!(
                    project_id = %project.id,
                    project_slug = %project.slug,
                    existing_job_id = %job.id,
                    "Index already queued for remote project"
                );
                format!(
                    "Sync already in progress for {} (job {})",
                    project.slug, job.id
                )
            };

            Ok(Json(SyncResponse {
                project_id: project_uuid,
                new_commits: 0,
                job_id: Some(Uuid::parse_str(&job.id).unwrap_or_else(|_| Uuid::new_v4())),
                message,
            }))
        }
        _ => Err(Error::Validation(format!(
            "Unknown provider: {}",
            project.provider
        ))),
    }
}

/// Request body for the notify-changes endpoint.
#[derive(Debug, Deserialize)]
struct NotifyChangesRequest {
    /// Files that were created or modified (relative paths from project root).
    #[serde(default)]
    changed: Vec<String>,
    /// Files that were deleted (relative paths from project root).
    #[serde(default)]
    removed: Vec<String>,
}

/// Response for the notify-changes endpoint.
#[derive(Debug, Serialize)]
struct NotifyChangesResponse {
    job_id: Option<Uuid>,
    message: String,
}

/// Notify Fold of file changes in a local project.
///
/// POST /projects/:id/notify-changes
///
/// Designed for environments where the OS-level file watcher cannot detect
/// changes (e.g. Docker with network/shared filesystems). An external system
/// (cron job, CI hook, inotifywait wrapper, etc.) can call this endpoint to
/// push granular file change notifications.
///
/// If both `changed` and `removed` are empty, a full scan is queued instead.
///
/// Request body:
/// ```json
/// {
///   "changed": ["src/main.rs", "Cargo.toml"],
///   "removed": ["old_file.rs"]
/// }
/// ```
#[axum::debug_handler]
async fn notify_changes(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<NotifyChangesRequest>,
) -> Result<Json<NotifyChangesResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;

    if !project.is_local() {
        return Err(Error::Validation(
            "notify-changes is only for local projects".into(),
        ));
    }

    let job_id = crate::models::new_id();

    // If no specific files provided, queue a full scan (IndexRepo without file list)
    let payload = if body.changed.is_empty() && body.removed.is_empty() {
        None
    } else {
        Some(serde_json::json!({
            "files": body.changed,
            "removed": body.removed,
        }))
    };

    let total_items = body.changed.len() + body.removed.len();

    let mut create_job =
        crate::db::CreateJob::new(job_id.clone(), crate::db::JobType::IndexRepo)
            .with_project(&project.id);

    if let Some(payload) = payload {
        create_job = create_job.with_payload(payload);
        create_job = create_job.with_total_items(total_items as i32);
    }

    let result =
        crate::db::create_project_job_deduplicated(&state.db, create_job).await?;

    let job = result.job();
    let message = if result.is_created() {
        let desc = if total_items > 0 {
            format!(
                "{} changed, {} removed",
                body.changed.len(),
                body.removed.len()
            )
        } else {
            "full scan".to_string()
        };
        info!(
            project_id = %project.id,
            project_slug = %project.slug,
            job_id = %job.id,
            files = total_items,
            "Queued index job from notify-changes ({desc})"
        );
        format!("Index job queued for {} ({desc})", project.slug)
    } else {
        info!(
            project_id = %project.id,
            project_slug = %project.slug,
            existing_job_id = %job.id,
            "Index already queued, skipping notify-changes"
        );
        format!(
            "Index already in progress for {} (job {})",
            project.slug, job.id
        )
    };

    // Emit SSE event for real-time UI feedback (same as file watcher)
    if !body.changed.is_empty() || !body.removed.is_empty() {
        let created_files: Vec<String> = Vec::new();
        state.events.file_changed(
            &project.id,
            &project.name,
            created_files,
            body.changed,
            body.removed,
        );
    }

    Ok(Json(NotifyChangesResponse {
        job_id: Some(Uuid::parse_str(&job.id).unwrap_or_else(|_| Uuid::new_v4())),
        message,
    }))
}

/// Build the public `ProjectResponse` (with a live memory count) for a project.
async fn build_project_response(
    state: &AppState,
    project: crate::db::Project,
) -> ProjectResponse {
    let ignored_commit_authors = project
        .ignored_commit_authors
        .as_ref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();

    let memory_count = crate::db::count_project_memories(&state.db, &project.id)
        .await
        .unwrap_or(0) as u32;

    let webhook_registered = if project.is_remote() {
        Some(project.webhook_id.is_some())
    } else {
        None
    };

    let include = project.index_patterns_vec();
    let exclude = project.ignore_patterns_vec();

    ProjectResponse {
        id: project.id.parse().unwrap_or_default(),
        slug: project.slug,
        name: project.name,
        description: project.description,
        provider: project.provider,
        root_path: project.root_path,
        remote_owner: project.remote_owner,
        remote_repo: project.remote_repo,
        remote_branch: project.remote_branch,
        memory_count,
        project_group: project.project_group.clone(),
        ignored_commit_authors,
        webhook_registered,
        include,
        exclude,
        created_at: project.created_at.parse().unwrap_or_else(|_| Utc::now()),
        updated_at: project.updated_at.parse().unwrap_or_else(|_| Utc::now()),
    }
}

/// Request body for the relocate endpoint.
#[derive(Debug, Deserialize)]
struct RelocateRequest {
    /// New directory the project's files now live in. Absolute, or relative to
    /// the server's working directory. Must already exist on disk.
    new_root_path: String,
    /// Whether to also queue an incremental reconcile after the move.
    ///
    /// Defaults to **false**: relocation is a pure metadata operation
    /// (memories are keyed by `slug + relative path`, so a move to the same
    /// files at the same relative paths leaves the index valid) and the common
    /// case needs no re-scan. Set true — or call `POST /projects/:id/reindex`
    /// afterward — if files may have been added, changed, or left behind, so
    /// the (incremental, content-hash-skipping) reconcile can pick up the diff
    /// and prune anything missing.
    #[serde(default)]
    reindex: bool,
}

/// Response for the relocate endpoint.
#[derive(Debug, Serialize)]
struct RelocateResponse {
    /// The project after the move (root_path reflects the new location).
    project: ProjectResponse,
    /// The incremental reconcile job queued after the move. `None` for a no-op
    /// move (same path) or when no reconcile was requested (the default).
    #[serde(skip_serializing_if = "Option::is_none")]
    job_id: Option<Uuid>,
    message: String,
}

/// Relocate a local project's `root_path` to a new directory.
///
/// POST /projects/:id/relocate
/// ```json
/// { "new_root_path": "/data/workspaces/<new>/fold" }
/// ```
///
/// This is the server-side primitive behind a client moving where its Fold
/// project lives on disk. It is deliberately cheap: memories store paths
/// **relative** to `root_path` and are keyed by `slug + relative path`, so a
/// move to the same files at the same relative paths leaves every memory,
/// vector, and Qdrant point valid — nothing is re-embedded and Qdrant is not
/// touched. The only durable change is the `root_path` column.
///
/// Steps: guard (local-only, idempotent no-op on same path), validate the new
/// path exists, quiesce in-flight index jobs, swap `root_path`, re-point the
/// file watcher. By default that's all — a pure metadata move. Pass
/// `reindex: true` (or call `POST /projects/:id/reindex` separately) to also
/// queue an incremental (non-force) reconcile that hash-skips unchanged files
/// and prunes anything that didn't make the move.
///
/// Local provider only — remote projects own their clone directory and are
/// moved by changing the remote, not this endpoint.
#[axum::debug_handler]
async fn relocate_project(
    State(state): State<AppState>,
    axum::extract::Extension(auth): axum::extract::Extension<crate::middleware::AuthUser>,
    Path(id): Path<String>,
    Json(body): Json<RelocateRequest>,
) -> Result<Json<RelocateResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;
    let outcome = relocate_project_core(
        &state,
        project,
        &body.new_root_path,
        body.reindex,
        auth.is_admin(),
    )
    .await?;

    let job_id = outcome
        .job_id
        .as_deref()
        .map(|j| Uuid::parse_str(j).unwrap_or_else(|_| Uuid::new_v4()));
    let project = build_project_response(&state, outcome.project).await;

    Ok(Json(RelocateResponse {
        project,
        job_id,
        message: outcome.message,
    }))
}

/// Outcome of a relocate operation, shared by the REST handler and the
/// `project_relocate` MCP tool.
pub(crate) struct RelocateOutcome {
    /// The project after the move (unchanged on a same-path no-op).
    pub project: crate::db::Project,
    /// The reconcile job id, when one was queued (`reindex = true` and the path
    /// actually changed).
    pub job_id: Option<String>,
    pub message: String,
}

/// Core relocate logic shared by `POST /projects/:id/relocate` and the
/// `project_relocate` MCP tool. Callers must resolve and authorise `project`
/// first; `is_admin` gates the server-state-path protection.
///
/// Guards local-only + no-op, validates the new path exists, quiesces in-flight
/// index jobs, swaps `root_path`, re-points the file watcher, and (only when
/// `reindex`) queues an incremental (non-force) reconcile. See the REST handler
/// docs for why this is cheap (memories are keyed by `slug + relative path`).
pub(crate) async fn relocate_project_core(
    state: &AppState,
    project: crate::db::Project,
    new_root_path_input: &str,
    reindex: bool,
    is_admin: bool,
) -> Result<RelocateOutcome> {
    // Guard: local projects only.
    if !project.is_local() {
        return Err(Error::Validation(
            "relocate is only supported for local projects".into(),
        ));
    }
    if new_root_path_input.trim().is_empty() {
        return Err(Error::Validation("new_root_path must not be empty".into()));
    }

    // Resolve the new path to an absolute, normalised form (mirrors creation).
    let new_root_path = resolve_absolute_root_path(new_root_path_input)
        .to_string_lossy()
        .to_string();

    // Idempotent: an unchanged path does nothing.
    if new_root_path == project.root_path {
        return Ok(RelocateOutcome {
            job_id: None,
            message: "Project already at that root_path; nothing to do".to_string(),
            project,
        });
    }

    // Non-admins cannot relocate onto the server's own state dirs.
    reject_server_state_root_path(is_admin, &new_root_path)?;

    // Validate the new path exists and is a readable directory. Do NOT mutate
    // on a bad path.
    match tokio::fs::metadata(&new_root_path).await {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(Error::Validation(format!(
                "new_root_path is not a directory: {new_root_path}"
            )));
        }
        Err(e) => {
            return Err(Error::Validation(format!(
                "new_root_path does not exist or is not readable: {new_root_path} ({e})"
            )));
        }
    }

    // Quiesce in-flight work so a mid-scan job (reading the old, now-moved root)
    // can't prune memories against a directory that no longer holds the files.
    let cancelled =
        crate::db::cancel_project_jobs(&state.db, &project.id, "Project relocated").await?;
    if cancelled > 0 {
        info!(
            project_id = %project.id,
            count = cancelled,
            "Cancelled in-flight jobs before relocate"
        );
    }

    // Swap root_path (dedicated query; never exposed on the generic update DTO).
    let updated =
        crate::db::update_project_root_path(&state.db, &project.id, &new_root_path).await?;

    info!(
        project_id = %updated.id,
        project_slug = %updated.slug,
        old_root = %project.root_path,
        new_root = %updated.root_path,
        "Relocated project root_path"
    );

    // Re-point the file watcher: unwatch the old directory, watch the new one.
    state.events.project_relocated(
        &updated.id,
        &updated.name,
        &updated.provider,
        &updated.root_path,
    );

    // Optionally queue an incremental (non-force) reconcile. Off by default: a
    // clean move needs none. When requested, unchanged files hash-skip before
    // any LLM/embedding call, so it's still cheap; files that didn't make the
    // move are pruned. Also reachable any time via POST /projects/:id/reindex.
    let (job_id, message) = if reindex {
        let new_job_id = crate::models::new_id();
        let result = crate::db::create_project_job_deduplicated(
            &state.db,
            crate::db::CreateJob::new(new_job_id, crate::db::JobType::ReindexRepo)
                .with_project(&updated.id)
                .with_payload(serde_json::json!({ "force": false })),
        )
        .await?;
        let job = result.job();
        let message = if result.is_created() {
            format!(
                "Relocated {} to {}; incremental reconcile queued (job {})",
                updated.slug, updated.root_path, job.id
            )
        } else {
            format!(
                "Relocated {} to {}; an index job was already queued (job {})",
                updated.slug, updated.root_path, job.id
            )
        };
        (Some(job.id.clone()), message)
    } else {
        info!(
            project_id = %updated.id,
            "Relocated (metadata only); no reconcile queued"
        );
        (
            None,
            format!(
                "Relocated {} to {} (metadata only; pass reindex=true or call /reindex to reconcile)",
                updated.slug, updated.root_path
            ),
        )
    };

    Ok(RelocateOutcome {
        project: updated,
        job_id,
        message,
    })
}

/// Query parameters for sync-commits.
#[derive(Debug, Deserialize, Default)]
pub struct SyncCommitsQuery {
    /// Optional cap on commits fetched. Default: the full history since the
    /// last synced commit (or all of it on first sync). When the cap stops
    /// the walk early the cursor is not advanced, so nothing is ever skipped.
    pub limit: Option<usize>,
    /// Ignore the stored cursor and rewrite existing commit memories.
    pub force: Option<bool>,
}

/// Sync commit history as memories for a remote project.
///
/// POST /projects/:id/sync-commits
///
/// Queues a background job that walks the remote's commit history
/// (paginated) from the head down to the last synced commit and indexes
/// each commit as a searchable memory. Memory IDs are deterministic from
/// the SHA, so re-syncs are idempotent.
#[axum::debug_handler]
async fn sync_commits(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<SyncCommitsQuery>,
) -> Result<Json<ReindexResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;

    if !project.is_remote() {
        return Err(Error::Validation(
            "sync-commits only works with remote (git-backed) projects".into(),
        ));
    }

    let force = query.force.unwrap_or(false);

    let job_id = crate::models::new_id();
    let mut payload = serde_json::json!({ "force": force });
    if let Some(limit) = query.limit {
        payload["limit"] = serde_json::json!(limit);
    }
    let result = crate::db::create_project_job_deduplicated(
        &state.db,
        crate::db::CreateJob::new(job_id.clone(), crate::db::JobType::SyncCommits)
            .with_project(&project.id)
            .with_payload(payload),
    )
    .await?;

    let job = result.job();
    let message = if result.is_created() {
        info!(
            project_id = %project.id,
            project_slug = %project.slug,
            job_id = %job.id,
            limit = ?query.limit,
            force,
            "Queued commit sync job for project"
        );
        match (query.limit, force) {
            (Some(limit), _) => format!(
                "Commit sync job queued for {} (capped at {} commits)",
                project.slug, limit
            ),
            (None, true) => format!(
                "Full commit re-sync queued for {} (existing commit memories will be rewritten)",
                project.slug
            ),
            (None, false) => format!(
                "Commit sync job queued for {} (all commits since last sync)",
                project.slug
            ),
        }
    } else {
        info!(
            project_id = %project.id,
            project_slug = %project.slug,
            existing_job_id = %job.id,
            "Commit sync already queued for project"
        );
        format!(
            "Commit sync already in progress for {} (job {})",
            project.slug, job.id
        )
    };

    Ok(Json(ReindexResponse {
        job_id: Uuid::parse_str(&job.id).unwrap_or_else(|_| Uuid::new_v4()),
        status: job.status.clone(),
        message,
    }))
}

// ============================================================================
// Webhook Management
// ============================================================================

/// Resolve a valid access token for a project.
///
/// Tries connected_account_id first (with token refresh), then falls back to
/// the project's stored access_token.
async fn resolve_project_access_token(
    state: &AppState,
    project: &crate::db::Project,
) -> Result<String> {
    if let Some(ref account_id) = project.connected_account_id {
        if let Some(account) = crate::db::get_connected_account(&state.db, account_id).await? {
            return crate::services::get_valid_token(&state.db, &account).await;
        }
    }
    project
        .access_token
        .clone()
        .ok_or_else(|| Error::Validation("No access token available for this project".into()))
}

/// Build the webhook callback URL for a project.
fn build_webhook_url(project: &crate::db::Project) -> String {
    let config = crate::config();
    let provider_path = match project.provider.as_str() {
        "github" => "github",
        "gitlab" => "gitlab",
        _ => "unknown",
    };
    format!(
        "{}/webhooks/{}/{}",
        config.server.public_url.trim_end_matches('/'),
        provider_path,
        project.id
    )
}

/// Get webhook status for a project.
///
/// GET /projects/:id/webhook
///
/// Returns whether a webhook is registered and its configuration.
#[axum::debug_handler]
async fn get_webhook_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;

    if !project.is_remote() {
        return Err(Error::Validation(
            "Webhooks are only available for remote (github/gitlab) projects".into(),
        ));
    }

    let webhook_url = build_webhook_url(&project);
    let registered = project.webhook_id.is_some();

    // If we have a webhook_id, try to verify it still exists on the remote
    if registered {
        if let Ok(token) = resolve_project_access_token(&state, &project).await {
            if let (Some(owner), Some(repo)) = (&project.remote_owner, &project.remote_repo) {
                let webhooks = match project.provider.as_str() {
                    "github" => state.github.list_webhooks(owner, repo, &token).await.ok(),
                    _ => None,
                };

                if let Some(webhooks) = webhooks {
                    let wh_id = project.webhook_id.as_deref().unwrap_or("");
                    let found = webhooks.iter().any(|w| w.id.to_string() == wh_id);

                    return Ok(Json(serde_json::json!({
                        "registered": found,
                        "webhook_id": project.webhook_id,
                        "webhook_url": webhook_url,
                        "verified": true,
                        "events": if found {
                            webhooks.iter()
                                .find(|w| w.id.to_string() == wh_id)
                                .map(|w| &w.events)
                                .cloned()
                        } else {
                            None
                        },
                    })));
                }
            }
        }
    }

    Ok(Json(serde_json::json!({
        "registered": registered,
        "webhook_id": project.webhook_id,
        "webhook_url": webhook_url,
        "verified": false,
    })))
}

/// Register a webhook for a project.
///
/// POST /projects/:id/webhook
///
/// Registers a new webhook on the remote provider. If a webhook already exists,
/// it is deleted first and a new one is created.
#[axum::debug_handler]
async fn register_webhook(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;

    if !project.is_remote() {
        return Err(Error::Validation(
            "Webhooks are only available for remote (github/gitlab) projects".into(),
        ));
    }

    let (owner, repo) = match (&project.remote_owner, &project.remote_repo) {
        (Some(o), Some(r)) => (o.clone(), r.clone()),
        _ => {
            return Err(Error::Validation(
                "Project is missing remote_owner or remote_repo".into(),
            ))
        }
    };

    let token = resolve_project_access_token(&state, &project).await?;

    // Delete existing webhook if present
    if let Some(ref webhook_id_str) = project.webhook_id {
        if let Ok(wh_id) = webhook_id_str.parse::<i64>() {
            let _ = match project.provider.as_str() {
                "github" => {
                    state
                        .github
                        .delete_webhook(&owner, &repo, wh_id, &token)
                        .await
                }
                "gitlab" => {
                    state
                        .gitlab
                        .delete_webhook(&owner, &repo, wh_id, &token)
                        .await
                }
                _ => Ok(()),
            };
        }
    }

    let webhook_secret = nanoid::nanoid!(32);
    let webhook_url = build_webhook_url(&project);

    let result = match project.provider.as_str() {
        "github" => state
            .github
            .register_webhook(
                &owner,
                &repo,
                &webhook_url,
                &webhook_secret,
                vec!["push".to_string(), "pull_request".to_string()],
                &token,
            )
            .await
            .map(|wh| wh.id.to_string()),
        "gitlab" => state
            .gitlab
            .register_webhook(&owner, &repo, &webhook_url, &webhook_secret, &token)
            .await
            .map(|wh| wh.id.to_string()),
        _ => return Err(Error::Validation("Unknown provider".into())),
    };

    match result {
        Ok(wh_id) => {
            crate::db::set_webhook_info(
                &state.db,
                &project.id,
                Some(&wh_id),
                Some(&webhook_secret),
            )
            .await?;

            info!(
                project_slug = %project.slug,
                webhook_id = %wh_id,
                "Registered webhook via API"
            );

            Ok(Json(serde_json::json!({
                "registered": true,
                "webhook_id": wh_id,
                "webhook_url": webhook_url,
            })))
        }
        Err(e) => Err(Error::Webhook(format!("Failed to register webhook: {}", e))),
    }
}

/// Delete a webhook for a project.
///
/// DELETE /projects/:id/webhook
///
/// Removes the webhook from the remote provider and clears the stored info.
#[axum::debug_handler]
async fn delete_webhook(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;

    if !project.is_remote() {
        return Err(Error::Validation(
            "Webhooks are only available for remote (github/gitlab) projects".into(),
        ));
    }

    let webhook_id_str = project
        .webhook_id
        .as_deref()
        .ok_or_else(|| Error::Validation("No webhook registered for this project".into()))?;

    let wh_id: i64 = webhook_id_str
        .parse()
        .map_err(|_| Error::Validation("Invalid webhook ID".into()))?;

    let token = resolve_project_access_token(&state, &project).await?;

    if let (Some(owner), Some(repo)) = (&project.remote_owner, &project.remote_repo) {
        let result = match project.provider.as_str() {
            "github" => {
                state
                    .github
                    .delete_webhook(owner, repo, wh_id, &token)
                    .await
            }
            "gitlab" => {
                state
                    .gitlab
                    .delete_webhook(owner, repo, wh_id, &token)
                    .await
            }
            _ => Ok(()),
        };

        if let Err(e) = result {
            warn!(
                project_id = %project.id,
                error = %e,
                "Failed to delete webhook from remote (clearing local record anyway)"
            );
        }
    }

    // Clear the webhook info from our DB regardless
    crate::db::set_webhook_info(&state.db, &project.id, None, None).await?;

    info!(
        project_slug = %project.slug,
        "Deleted webhook via API"
    );

    Ok(Json(serde_json::json!({
        "deleted": true,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_absolute_root_path_keeps_absolute_and_normalises() {
        // An absolute path is returned normalised (./ and ../ collapsed).
        let resolved = resolve_absolute_root_path("/data/workspaces/./a/../b/fold");
        assert_eq!(resolved, std::path::PathBuf::from("/data/workspaces/b/fold"));
    }

    #[test]
    fn resolve_absolute_root_path_makes_relative_absolute() {
        // A relative path is anchored to the server cwd, so the result is always absolute.
        let resolved = resolve_absolute_root_path("some/relative/dir");
        assert!(resolved.is_absolute());
        assert!(resolved.ends_with("some/relative/dir"));
    }

    #[test]
    fn resolve_absolute_root_path_is_idempotent() {
        // Resolving an already-resolved path yields the same value — the property
        // the relocate no-op check relies on to compare against the stored root.
        let once = resolve_absolute_root_path("/data/projects/notes");
        let twice = resolve_absolute_root_path(&once.to_string_lossy());
        assert_eq!(once, twice);
    }
}
