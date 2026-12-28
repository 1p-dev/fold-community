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
//! - PUT /projects/:id/pause - Pause project work
//! - DELETE /projects/:id/pause - Resume project work
//! - GET /projects/:id/health - Get fast project health, including index health
//! - POST /projects/:id/files/skipped - Record client-reported skipped files
//! - GET /projects/:id/llm-provider - Get the LLM provider the project uses (admin)
//! - PUT /projects/:id/llm-provider - Choose the LLM provider the project uses (admin)
//! - GET /projects/:id/token-usage - Get daily project token usage
//! - GET /projects/:id/jobs/:job_id/token-usage - Get durable usage for one job

use axum::{
    extract::{Extension, Path, Query, State},
    middleware,
    routing::{get, post, put},
    Json, Router,
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use uuid::Uuid;

use crate::middleware::{
    require_admin, require_auth, require_project_read, require_project_write, ProjectAccessContext,
};
use crate::util::parse_datetime;
use crate::{AppState, Error, Result};

use super::normalize_path;

/// Validate glob patterns for include/exclude lists.
fn validate_patterns(patterns: &[String]) -> Result<()> {
    if patterns.len() > 200 {
        return Err(Error::Validation("Maximum 200 patterns allowed".into()));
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

/// Accept only normal relative paths for externally supplied file changes.
fn validate_changed_file_path(path: &str) -> Result<()> {
    use std::path::Component;

    let candidate = std::path::Path::new(path);
    if path.trim().is_empty()
        || candidate.is_absolute()
        || candidate
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(Error::Validation(format!(
            "File path must be a normal path relative to the project root: {}",
            path
        )));
    }
    Ok(())
}

/// The server's own state: the database directory and the cloned-repos
/// directory, as absolute, normalised paths.
fn server_state_dirs() -> Vec<std::path::PathBuf> {
    let config = crate::config();
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut dirs = Vec::new();
    let db_path = std::path::PathBuf::from(&config.database.path);
    if let Some(parent) = db_path.parent() {
        let p = if parent.as_os_str().is_empty() {
            std::path::PathBuf::from(".")
        } else {
            parent.to_path_buf()
        };
        dirs.push(normalize_path(cwd.join(&p)));
    }
    dirs.push(normalize_path(
        cwd.join(std::path::PathBuf::from(&config.storage.repos_path)),
    ));
    dirs
}

/// Resolve an absolute path through every symlink on it, component by
/// component, the way the kernel would, without requiring the path or a
/// link's target to exist: `/proc/self/root/data/repos/x` resolves to
/// `/data/repos/x`, and a link to a directory not yet created resolves to
/// where it points. Gives up following after 40 links, as the kernel does.
fn resolve_through_links(path: &std::path::Path) -> std::path::PathBuf {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::path::{Component, PathBuf};

    fn split(path: &std::path::Path, resolved: &mut PathBuf) -> Vec<OsString> {
        let mut parts = Vec::new();
        for component in path.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => {
                    resolved.push(component.as_os_str());
                }
                other => parts.push(other.as_os_str().to_os_string()),
            }
        }
        parts
    }

    let mut resolved = PathBuf::new();
    let mut pending: VecDeque<OsString> = split(path, &mut resolved).into();
    let mut hops = 0;
    while let Some(part) = pending.pop_front() {
        if part == "." {
            continue;
        }
        if part == ".." {
            resolved.pop();
            continue;
        }
        let candidate = resolved.join(&part);
        match std::fs::read_link(&candidate) {
            Ok(target) if hops < 40 => {
                hops += 1;
                let parts = if target.is_absolute() {
                    resolved = PathBuf::new();
                    split(&target, &mut resolved)
                } else {
                    target
                        .components()
                        .map(|c| c.as_os_str().to_os_string())
                        .collect()
                };
                for part in parts.into_iter().rev() {
                    pending.push_front(part);
                }
            }
            _ => resolved = candidate,
        }
    }
    resolved
}

/// True when one path is, is inside, or contains the other, compared
/// without regard to case: on a case-insensitive filesystem `REPO` is the
/// directory `Repo`, and on a case-sensitive one this refuses only a little
/// more than it must.
fn paths_overlap(a: &std::path::Path, b: &std::path::Path) -> bool {
    let fold =
        |path: &std::path::Path| std::path::PathBuf::from(path.to_string_lossy().to_lowercase());
    let (a, b) = (fold(a), fold(b));
    a == b || a.starts_with(&b) || b.starts_with(&a)
}

/// Check a project root before a project is created at it or moved to it.
///
/// The one gate for every way a root is set (REST creation, the MCP
/// `github_project_create` tool's `local_path`, REST and MCP relocation),
/// so the rules cannot drift between them. `root_path` is absolute and
/// normalised (`resolve_absolute_root_path`). Each rule judges both that
/// path and the path it resolves to through symlinks, so
/// `/proc/self/root/<dir>` is judged as `<dir>`.
///
/// - For everyone: no root in, at or above `/proc`, `/sys` or `/dev`,
///   which hold the server's own processes and devices.
/// - For non-admins, when `local` (a local project, as opposed to a GitHub
///   or GitLab one): the root must be at or under a folder listed in
///   `FOLD_LOCAL_ROOTS`, and with that setting empty or unset they cannot
///   create or relocate local projects at all (see `local_roots_admit`).
/// - For non-admins: no root in, at or above the server's own state (the
///   database directory, the cloned repos), and none at, inside or
///   containing another project's root, which would read that project's
///   files past its access rules. Admins are trusted to point projects
///   wherever they want, as before. `moving` is the project being
///   relocated, whose own root does not count.
pub(crate) async fn validate_project_root(
    db: &crate::db::DbPool,
    is_admin: bool,
    root_path: &str,
    moving: Option<&str>,
    local: bool,
) -> Result<()> {
    let lexical = normalize_path(std::path::PathBuf::from(root_path));
    let resolved = resolve_through_links(&lexical);
    let forms = [lexical.as_path(), resolved.as_path()];

    if forms
        .iter()
        .any(|form| crate::services::IndexerService::overlaps_system_dir(form))
    {
        return Err(Error::Validation(
            "root_path may not be in, at or above /proc, /sys or /dev".into(),
        ));
    }
    if is_admin {
        return Ok(());
    }
    if local {
        local_roots_admit(&lexical, &resolved)?;
    }

    let overlaps_any = |other: &std::path::Path| {
        let other_resolved = resolve_through_links(other);
        forms
            .iter()
            .any(|form| paths_overlap(form, other) || paths_overlap(form, &other_resolved))
    };
    if server_state_dirs().iter().any(|dir| overlaps_any(dir)) {
        return Err(Error::Forbidden);
    }
    for other in crate::db::list_projects(db).await? {
        if Some(other.id.as_str()) == moving {
            continue;
        }
        let other_root = std::path::PathBuf::from(&other.root_path);
        if !other_root.is_absolute() {
            continue;
        }
        if overlaps_any(&normalize_path(other_root)) {
            return Err(Error::Forbidden);
        }
    }
    Ok(())
}

/// The setting that lists where non-admins may root local projects.
pub(crate) const LOCAL_ROOTS_SETTING: &str = "FOLD_LOCAL_ROOTS";

/// The base folders `FOLD_LOCAL_ROOTS` lists, split the way `PATH` is
/// (`:`, or `;` on Windows), each made absolute and normalised. Read at
/// each check, so a change takes effect without a restart.
fn local_root_bases() -> Vec<std::path::PathBuf> {
    std::env::var_os(LOCAL_ROOTS_SETTING)
        .map(|value| {
            std::env::split_paths(&value)
                .filter(|base| !base.as_os_str().is_empty())
                .map(|base| resolve_absolute_root_path(&base.to_string_lossy()))
                .collect()
        })
        .unwrap_or_default()
}

/// Refuse a non-admin's local root that is not at or under a folder listed
/// in `FOLD_LOCAL_ROOTS`, or every one when the setting is empty or unset.
///
/// Both the root as given and the root resolved through symlinks must be
/// inside a listed folder (as given or resolved), so a link inside an
/// allowed folder that points out of it is refused. Folders are compared
/// as the overlap check compares them, without regard to case, but only
/// where the filesystem agrees: a case variant counts as the listed folder
/// when it is the same directory on disk (a case-insensitive filesystem),
/// never when it is a different one, so on Linux `ALLOWED` is not `allowed`.
fn local_roots_admit(lexical: &std::path::Path, resolved: &std::path::Path) -> Result<()> {
    let bases = local_root_bases();
    if bases.is_empty() {
        return Err(Error::PermissionDenied(format!(
            "only admins can create or relocate local projects while {LOCAL_ROOTS_SETTING} \
             is unset; an operator can set it to the folders non-admins may use"
        )));
    }
    let base_forms: Vec<std::path::PathBuf> = bases
        .iter()
        .flat_map(|base| [base.clone(), resolve_through_links(base)])
        .collect();
    let inside_a_base =
        |form: &std::path::Path| base_forms.iter().any(|base| path_within(form, base));
    if inside_a_base(lexical) && inside_a_base(resolved) {
        Ok(())
    } else {
        Err(Error::PermissionDenied(format!(
            "root_path must be at or under a folder listed in {LOCAL_ROOTS_SETTING}"
        )))
    }
}

/// True when `path` is `base` or inside it. Case is ignored only where the
/// filesystem says the folder at `base`'s depth in `path` is `base` itself.
fn path_within(path: &std::path::Path, base: &std::path::Path) -> bool {
    if path.starts_with(base) {
        return true;
    }
    let depth = base.components().count();
    let prefix: std::path::PathBuf = path.components().take(depth).collect();
    let fold = |p: &std::path::Path| p.to_string_lossy().to_lowercase();
    prefix.components().count() == depth && fold(&prefix) == fold(base) && same_dir(&prefix, base)
}

/// True when both paths exist and are the same directory on disk.
fn same_dir(a: &std::path::Path, b: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::metadata(a), std::fs::metadata(b)) {
            (Ok(a), Ok(b)) => a.is_dir() && a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }
}

/// Resolve a user-supplied path to an absolute, normalised string, mirroring
/// the resolution used at project creation (relative paths are joined onto the
/// server's cwd; `.`/`..` are collapsed). Does not require the path to exist.
pub(crate) fn resolve_absolute_root_path(input: &str) -> std::path::PathBuf {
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

    // Collection read routes (no project-level auth, just require_auth)
    let collection_read = Router::new()
        .route("/", get(list_projects))
        .route("/groups", get(list_project_groups))
        .layer(auth_layer.clone());

    // Project creation is admin-only (unscoped admin token or admin session).
    // Applying require_admin here ensures non-admins get 403 before JSON body extraction.
    let collection_create = Router::new()
        .route("/", post(create_project))
        .layer(middleware::from_fn(require_admin))
        .layer(auth_layer.clone());

    // Which LLM provider a project uses decides whose account pays, and names
    // the server's providers: admin-only, not for project members.
    let admin_routes = Router::new()
        .route(
            "/:id/llm-provider",
            get(get_project_llm_provider).put(set_project_llm_provider),
        )
        .layer(middleware::from_fn(require_admin))
        .layer(auth_layer.clone());

    // Project-scoped read routes
    let read_routes = Router::new()
        .route("/:id", get(get_project))
        .route("/:id/stats", get(get_project_stats))
        .route("/:id/status", get(get_project_status))
        .route("/:id/health", get(get_project_health))
        .route("/:id/token-usage", get(get_project_token_usage))
        .route(
            "/:id/jobs/:job_id/token-usage",
            get(get_project_job_token_usage),
        )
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
        .route("/:id/pause", put(pause_project).delete(resume_project))
        .route("/:id/reindex", post(reindex_project))
        .route("/:id/heal", post(heal_project))
        .route("/:id/sync", post(sync_project))
        .route("/:id/sync-commits", post(sync_commits))
        .route("/:id/sync-pull-requests", post(sync_pull_requests))
        .route("/:id/files/skipped", post(report_skipped_files))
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

    collection_read
        .merge(collection_create)
        .merge(admin_routes)
        .merge(read_routes)
        .merge(write_routes)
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

fn default_true() -> bool {
    true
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
    /// Create the project paused so no initial sync or reindex jobs are queued
    /// until resumed (defaults to false).
    #[serde(default)]
    pub paused: bool,
    /// Register a push/PR webhook on the remote repository (defaults to true).
    /// Ignored for local projects.
    #[serde(default = "default_true")]
    pub webhook: bool,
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
    /// Largest file to index, in bytes. Files above it are recorded as
    /// skipped with reason `file_too_large` rather than being read. Send 0
    /// to clear the override and return to the server default.
    ///
    /// Raising this is a spending decision: a 25 MB export is thousands of
    /// chunks and thousands of summariser calls. The next index job logs
    /// the chunk and token estimate for every file the new cap admits.
    pub max_file_bytes: Option<i64>,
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
    /// Largest file this project will index, in bytes (the server default
    /// when the project sets no override of its own).
    pub max_file_bytes: u64,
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

/// Options governing post-creation setup side effects.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PostCreationOptions {
    /// Whether to register a push/PR webhook on remote repositories.
    pub register_webhook: bool,
}

impl Default for PostCreationOptions {
    fn default() -> Self {
        Self {
            register_webhook: true,
        }
    }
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
    setup_project_post_creation_with_options(
        state,
        project,
        user_id,
        PostCreationOptions::default(),
    )
    .await
}

/// Shared post-creation setup with caller-supplied options.
pub(crate) async fn setup_project_post_creation_with_options(
    state: &AppState,
    project: &crate::db::Project,
    user_id: &str,
    options: PostCreationOptions,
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
        match crate::db::admit_project_work(
            &state.db,
            crate::db::CreateJob::new(job_id.clone(), crate::db::JobType::SyncCommits)
                .with_project(&project.id),
            crate::db::DeferredWorkIntent::sync_commits(false),
        )
        .await
        {
            Ok(crate::db::ProjectWorkAdmission::Created(job)) => {
                info!(project_slug = %project.slug, job_id = %job.id, "Queued auto commit sync for new project")
            }
            Ok(crate::db::ProjectWorkAdmission::AlreadyQueued(job)) => {
                info!(project_slug = %project.slug, existing_job_id = %job.id, "Commit sync already queued for project")
            }
            Ok(crate::db::ProjectWorkAdmission::Deferred(deferred)) => {
                info!(project_slug = %project.slug, generation = deferred.generation, "Recorded initial commit sync while project is paused")
            }
            Err(e) => {
                warn!(error = %e, project_slug = %project.slug, "Failed to queue commit sync job")
            }
        }

        // Clone and index all files for remote projects. Creating a
        // project is an operator request (issue #54): the initial index is
        // queued whatever the providers are doing, with a note when one is
        // failing, because the alternative — a new project that silently
        // indexes nothing — is worse than a job that pauses visibly.
        guard_advisory(
            &state,
            crate::services::IndexPath::PatternChange,
            crate::services::ProviderNeeds::EmbeddingAndLlm,
            &project,
            "project creation",
        )
        .await;
        let reindex_job_id = crate::models::new_id();
        match crate::db::admit_project_work(
            &state.db,
            crate::db::CreateJob::new(reindex_job_id.clone(), crate::db::JobType::ReindexRepo)
                .with_project(&project.id),
            crate::db::DeferredWorkIntent::reindex(false),
        )
        .await
        {
            Ok(crate::db::ProjectWorkAdmission::Created(job)) => {
                info!(project_slug = %project.slug, job_id = %job.id, "Queued initial reindex for new project");
                reindex_job = Some(job);
            }
            Ok(crate::db::ProjectWorkAdmission::AlreadyQueued(job)) => {
                info!(project_slug = %project.slug, existing_job_id = %job.id, "Reindex already queued for project");
                reindex_job = Some(job);
            }
            Ok(crate::db::ProjectWorkAdmission::Deferred(deferred)) => {
                info!(project_slug = %project.slug, generation = deferred.generation, "Recorded initial reindex while project is paused");
            }
            Err(e) => {
                warn!(error = %e, project_slug = %project.slug, "Failed to queue reindex job")
            }
        }
    }

    // Register webhook for remote projects unless the caller opted out
    // (non-blocking -- warn on failure, don't fail creation).
    let mut webhook_registered_flag = false;
    if project.is_remote() && options.register_webhook {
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
    /// Files the indexer saw but skipped (no indexable content).
    pub files_skipped: u64,
    /// Skipped-file counts keyed by reason: every entry of
    /// `SKIP_MARKER_REASONS` ("tiny_file", "binary_file", "no_chunks",
    /// "file_too_large", "unreadable", "index_failed") that the project has at
    /// least one of. `index_failed` files are retried on the next pass;
    /// `unreadable` files retry when their mode, owner, size or mtime changes;
    /// the rest are settled until their bytes change.
    pub skipped_by_reason: std::collections::HashMap<String, u64>,
    /// Files whose rows carry an index_version older than the current
    /// format. Left as is on purpose (rebuilds are opt-in, issue #42);
    /// a force reindex, or stamping index_version 0, brings them up to
    /// date.
    pub stale_format_files: u64,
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
// Project Health, Pause and Token Usage Types
// ============================================================================

/// Request to stop project work at the next safe processing boundary.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PauseProjectRequest {
    /// Optional automatic resume time. RFC 3339 timestamps are normalised to UTC.
    pub until: Option<DateTime<Utc>>,
}

/// A convenient retained token-usage range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum TokenUsageRangePreset {
    #[serde(rename = "24h")]
    Last24Hours,
    #[serde(rename = "7d")]
    Last7Days,
}

impl TokenUsageRangePreset {
    fn duration(self) -> Duration {
        match self {
            Self::Last24Hours => Duration::hours(24),
            Self::Last7Days => Duration::days(7),
        }
    }
}

/// Query parameters for the dedicated per-project token-usage endpoint.
#[derive(Debug, Deserialize, Default)]
pub struct ProjectTokenUsageQuery {
    /// Explicit half-open UTC range start.
    pub from: Option<DateTime<Utc>>,
    /// Explicit half-open UTC range end.
    pub until: Option<DateTime<Utc>>,
    /// Shorthand for a rolling range ending now. Defaults to `24h`.
    pub range: Option<TokenUsageRangePreset>,
}

/// Query parameters for the fast project health endpoint.
#[derive(Debug, Deserialize, Default)]
pub struct ProjectHealthQuery {
    /// Include daily token usage. Usage is omitted by default to keep this endpoint cheap.
    #[serde(default)]
    pub include_usage: bool,
    /// Explicit token-usage range start. Supplying bounds implies `include_usage=true`.
    pub from: Option<DateTime<Utc>>,
    /// Explicit token-usage range end. Supplying bounds implies `include_usage=true`.
    pub until: Option<DateTime<Utc>>,
    /// Token-usage range shorthand. Supplying it implies `include_usage=true`.
    pub range: Option<TokenUsageRangePreset>,
    /// Pagination offset into the unindexed-file list of the index block.
    #[serde(default)]
    pub files_offset: u32,
    /// Page size for the unindexed-file list (default 50, max 200).
    pub files_limit: Option<u32>,
}

/// Stable, consumer-facing project activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectActivity {
    Indexing,
    Waiting,
    Pausing,
    Paused,
    Idle,
    Error,
}

/// Stable status key for rendering project health without parsing descriptions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectHealthStatus {
    Ready,
    Indexing,
    Waiting,
    IndexingPausing,
    IndexingPaused,
    LlmNotAvailable,
    SemanticNotAvailable,
    IndexingError,
}

/// The state of a project-level pause request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectPausePhase {
    Active,
    Pausing,
    Paused,
}

/// Work coalesced while a project is paused.
#[derive(Debug, Serialize)]
pub struct ProjectDeferredWork {
    pub files: bool,
    pub commits: bool,
    pub full_reindex: bool,
    pub full_commit_sync: bool,
}

/// Public pause details. The identity that requested the pause is deliberately private.
#[derive(Debug, Serialize)]
pub struct ProjectPauseDetails {
    pub paused: bool,
    pub phase: ProjectPausePhase,
    pub paused_at: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub automatic_resume: bool,
    pub deferred_work: ProjectDeferredWork,
}

/// Project identity safe for frequent health polling.
#[derive(Debug, Serialize)]
pub struct ProjectHealthIdentity {
    pub id: String,
    pub slug: String,
    pub name: String,
}

/// Active queue totals only. Historical completed jobs are not scanned.
#[derive(Debug, Serialize)]
pub struct ProjectHealthQueue {
    pub pending: u64,
    pub running: u64,
    pub retrying: u64,
    pub paused: u64,
    pub waiting: u64,
    pub failed_last_24_hours: u64,
}

/// Current indexing progress, when the queue has work to report.
#[derive(Debug, Serialize)]
pub struct ProjectIndexingHealth {
    pub in_progress: bool,
    pub job_id: Option<String>,
    pub processed_items: Option<u64>,
    pub total_items: Option<u64>,
    pub progress_percent: Option<u32>,
    pub last_indexed_at: Option<DateTime<Utc>>,
    /// Durable usage for the current queue job. This is cheap to poll.
    pub token_usage: Option<crate::db::JobTokenUsage>,
}

/// A sanitised issue that is safe to show to API consumers.
#[derive(Debug, Serialize)]
pub struct ProjectHealthIssue {
    pub status: ProjectHealthStatus,
    pub description: String,
}

/// Summarised project errors. Raw job and provider errors are never exposed here.
#[derive(Debug, Serialize)]
pub struct ProjectHealthErrors {
    pub count_last_24_hours: u64,
    pub last_error_at: Option<DateTime<Utc>>,
    pub issues: Vec<ProjectHealthIssue>,
}

/// Fast project health response backed by bounded database queries and in-memory state.
#[derive(Debug, Serialize)]
pub struct ProjectHealthResponse {
    pub project: ProjectHealthIdentity,
    pub status: ProjectHealthStatus,
    pub activity: ProjectActivity,
    pub description: String,
    pub pause: ProjectPauseDetails,
    pub queue: ProjectHealthQueue,
    pub indexing: ProjectIndexingHealth,
    pub errors: ProjectHealthErrors,
    /// Per-project index health: what the index holds, what it does not,
    /// and why (issue #44).
    pub index: ProjectIndexHealth,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<crate::db::ProjectTokenUsageRange>,
    pub checked_at: DateTime<Utc>,
}

// ============================================================================
// Index Health Types (issue #44)
// ============================================================================

/// Verdict over the index-health record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexHealthVerdict {
    Healthy,
    Degraded,
}

/// A file the index does not contain, with the recorded reason.
#[derive(Debug, Serialize)]
pub struct UnindexedFileEntry {
    /// Path relative to the project root, forward slashes.
    pub path: String,
    /// Size in bytes when the skip record carries one: $.file_size on
    /// oversize and unreadable markers, the reported size on client rows.
    /// Older markers read as null.
    pub size: Option<u64>,
    /// Reason string as recorded. Indexer markers use "tiny_file",
    /// "binary_file", "no_chunks", "file_too_large", "unreadable" and
    /// "index_failed"; client reports may also use "summary_failed",
    /// "embedding_failed" and "excluded_by_pattern".
    pub reason: String,
    /// Failure stage for failed files: an index_failed marker's
    /// failure_stage ("summary", "embedding", "vector_store", "storage",
    /// "other"), or the stage a client-reported reason names. Null for
    /// deliberate skips and stage-less records.
    pub failure_stage: Option<String>,
    /// Stored error text for `index_failed` and `unreadable` markers (capped
    /// at 500 characters; relative paths only for unreadable files). Null for
    /// deliberate skips and client-reported skips.
    pub error: Option<String>,
    /// True when the next indexing pass retries the file on its own:
    /// index_failed markers store no content hash, so the next pass picks
    /// the file up again. Settled skips (`unreadable` included) and client
    /// reports read false.
    pub transient: bool,
    /// When the file was last seen and left out: the marker's update time,
    /// or when the client reported the skip.
    pub last_attempt: DateTime<Utc>,
    /// Job that recorded the skip, when the record carries one.
    pub job_id: Option<String>,
    /// "indexer" for skip markers, "client" for reported skips.
    pub origin: String,
}

/// A file over the size cap that kept its indexed memories.
#[derive(Debug, Serialize)]
pub struct OverCapKeptFileEntry {
    pub path: String,
    /// Size in bytes when the indexer last checked it.
    pub size: Option<u64>,
    /// The cap it was checked against.
    pub max_file_bytes: Option<u64>,
}

/// One page of the unindexed-file list, ordered by path.
#[derive(Debug, Serialize)]
pub struct UnindexedFilesPage {
    pub files: Vec<UnindexedFileEntry>,
    pub total: u64,
    pub offset: u32,
    pub limit: u32,
}

/// Compact view of one job for the index-health report.
///
/// Deliberately carries no error or last_error text: raw job errors can
/// embed provider detail, credentials included, and this endpoint is
/// readable by every project member. Failure is signalled by the status
/// string and the failed count only; full error text stays admin-only on
/// the job endpoints (sanitised for non-admin members).
#[derive(Debug, Serialize)]
pub struct IndexJobSummary {
    pub id: String,
    pub status: String,
    pub processed: i32,
    pub failed: i32,
    pub total: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// Per-project index health, derived from skip markers, client-reported
/// skips and job history (issue #44). No filesystem walks: files_seen is
/// the union of what the index holds and what the records say was left
/// out, so a file nothing ever recorded is not counted.
#[derive(Debug, Serialize)]
pub struct ProjectIndexHealth {
    /// "degraded" while any file failed indexing, any file was skipped as
    /// oversize, or the most recent finished index or reindex attempt
    /// reported failures (an attempt still running is not judged until it
    /// ends); "healthy" otherwise.
    pub verdict: IndexHealthVerdict,
    /// files_indexed + files_skipped + files_failed.
    pub files_seen: u64,
    /// Distinct files with real indexed rows.
    pub files_indexed: u64,
    /// Files deliberately left out (tiny, binary, no chunks, oversize,
    /// unreadable, excluded by pattern, and any reason this build does not
    /// know yet).
    pub files_skipped: u64,
    /// Files that should be in the index and are not: index_failed
    /// markers, plus client-reported summary_failed, embedding_failed and
    /// index_failed.
    pub files_failed: u64,
    /// Unindexed-file counts keyed by recorded reason, skips and failures
    /// together.
    pub unindexed_by_reason: std::collections::HashMap<String, u64>,
    /// Failed-file counts keyed by failure stage ("summary", "embedding",
    /// "vector_store", "storage", "other"; "unknown" for records carrying
    /// no stage). Sums to files_failed.
    pub failed_by_stage: std::collections::HashMap<String, u64>,
    /// Paged list of the files behind those counts.
    pub unindexed_files: UnindexedFilesPage,
    /// Files over the project's current size cap that kept their indexed
    /// memories because they have not changed since they were indexed
    /// under a bigger cap. Informational: they are indexed and searchable,
    /// counted in files_indexed, never in the unindexed counts, and they
    /// do not degrade the verdict.
    pub files_over_cap_kept: u64,
    /// The first of those files (at most the page limit), by path.
    pub over_cap_kept_files: Vec<OverCapKeptFileEntry>,
    /// Latest index_repo job, any status.
    pub last_index_job: Option<IndexJobSummary>,
    /// Latest reindex_repo job, any status.
    pub last_reindex_job: Option<IndexJobSummary>,
    /// Recent heal_embeddings jobs, newest first (issue #42).
    pub heal_history: Vec<IndexJobSummary>,
}

/// Response from requesting a project pause.
#[derive(Debug, Serialize)]
pub struct PauseProjectResponse {
    pub project_id: String,
    pub pause: ProjectPauseDetails,
    pub description: String,
}

/// Response from resuming a project.
#[derive(Debug, Serialize)]
pub struct ResumeProjectResponse {
    pub project_id: String,
    pub resumed_jobs: u64,
    pub queued_jobs: u64,
    pub description: String,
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
    /// Latest missing-vector heal for this project, if one ever ran
    /// (issue #42): what it found, what it rebuilt, what it cost.
    pub heal: Option<ProjectHealStatus>,
}

/// The latest heal_embeddings job for a project.
///
/// Deliberately carries no error text (issue #47, same rule as
/// [`IndexJobSummary`]): raw job errors can embed provider detail,
/// credentials included, and this endpoint is readable by every project
/// member. Failure is signalled by the status string and the failed
/// count; full error text stays admin-only on the job endpoints
/// (sanitised for non-admin members). `result` is safe: it is the structured
/// `HealProjectReport` counts, never provider output.
#[derive(Debug, Serialize)]
pub struct ProjectHealStatus {
    pub job_id: String,
    pub status: String,
    pub blocked_reason: Option<String>,
    /// Rows without a vector at scan time (the job's total).
    pub rows_missing: Option<i32>,
    /// Rows handled so far: rebuilt in place plus deferred.
    pub rows_processed: i32,
    pub rows_failed: i32,
    /// Full outcome (reembedded, deferred, files_deferred, failed) once
    /// the job completes.
    pub result: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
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
///
/// Deliberately carries no error text (issue #47, same rule as
/// [`IndexJobSummary`]): raw job errors can embed provider detail,
/// credentials included, and the status endpoint is readable by every
/// project member. Failure is signalled by the status string; full
/// error text stays admin-only on the job endpoints (sanitised for
/// non-admin members).
#[derive(Debug, Serialize)]
pub struct RecentJob {
    pub id: String,
    pub job_type: String,
    pub status: String,
    pub progress: Option<u32>,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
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

#[derive(Debug, sqlx::FromRow)]
struct ProjectHealthJobCounts {
    pending: i64,
    running: i64,
    retrying: i64,
    paused: i64,
    failed_last_24_hours: i64,
    last_error_at: Option<String>,
}

impl ProjectHealthJobCounts {
    fn waiting(&self) -> i64 {
        self.pending + self.retrying + self.paused
    }
}

#[derive(Debug, sqlx::FromRow)]
struct ProjectHealthCurrentJob {
    id: String,
    project_id: String,
    total_items: Option<i32>,
    processed_items: i32,
    operation_kind: String,
    input_tokens: i64,
    output_tokens: i64,
    total_tokens: i64,
    llm_tokens: i64,
    semantic_tokens: i64,
    requests: i64,
    estimated_requests: i64,
    usage_updated_at: String,
}

fn resolve_token_usage_range(
    from: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    preset: Option<TokenUsageRangePreset>,
    now: DateTime<Utc>,
) -> Result<(DateTime<Utc>, DateTime<Utc>)> {
    if preset.is_some() && (from.is_some() || until.is_some()) {
        return Err(Error::Validation(
            "Use either range or explicit from and until values, not both".into(),
        ));
    }

    let (from, until) = match (from, until) {
        (Some(from), Some(until)) => (from, until),
        (None, None) => {
            let duration = preset
                .unwrap_or(TokenUsageRangePreset::Last24Hours)
                .duration();
            (now - duration, now)
        }
        _ => {
            return Err(Error::Validation(
                "Explicit token usage ranges require both from and until".into(),
            ));
        }
    };

    if from >= until {
        return Err(Error::Validation(
            "Token usage from must be earlier than until".into(),
        ));
    }
    if until > now {
        return Err(Error::Validation(
            "Token usage until cannot be in the future".into(),
        ));
    }
    if until - from > Duration::days(7) {
        return Err(Error::Validation(
            "Token usage ranges cannot exceed seven days".into(),
        ));
    }
    if from < now - Duration::days(7) {
        return Err(Error::Validation(
            "Token usage is retained for the last seven days".into(),
        ));
    }

    Ok((from, until))
}

async fn get_project_health_jobs(
    pool: &crate::db::DbPool,
    project_id: &str,
) -> Result<(ProjectHealthJobCounts, Option<ProjectHealthCurrentJob>)> {
    let counts = sqlx::query_as::<_, ProjectHealthJobCounts>(
        r#"
        SELECT
            COALESCE(SUM(CASE WHEN status = 'pending' THEN 1 ELSE 0 END), 0) AS pending,
            COALESCE(SUM(CASE WHEN status = 'running' THEN 1 ELSE 0 END), 0) AS running,
            COALESCE(SUM(CASE WHEN status = 'retry' THEN 1 ELSE 0 END), 0) AS retrying,
            COALESCE(SUM(CASE WHEN status = 'paused' THEN 1 ELSE 0 END), 0) AS paused,
            COALESCE(SUM(CASE
                WHEN status = 'failed'
                 AND completed_at >= datetime('now', '-24 hours')
                THEN 1 ELSE 0 END), 0) AS failed_last_24_hours,
            MAX(CASE
                WHEN status = 'failed'
                 AND completed_at >= datetime('now', '-24 hours')
                THEN completed_at END) AS last_error_at
        FROM jobs
        WHERE project_id = ?
          AND (
            status IN ('pending', 'running', 'retry', 'paused')
            OR (
                status = 'failed'
                AND completed_at >= datetime('now', '-24 hours')
            )
          )
        "#,
    )
    .bind(project_id)
    .fetch_one(pool);

    let current = sqlx::query_as::<_, ProjectHealthCurrentJob>(
        r#"
        SELECT
            jobs.id,
            jobs.project_id,
            jobs.total_items,
            jobs.processed_items,
            COALESCE(
                usage.operation_kind,
                CASE
                    WHEN jobs.type IN (
                        'index_repo', 'reindex_repo', 'index_history', 'sync_commits',
                        'analyze_pull_request', 'sync_pull_requests'
                    ) THEN 'indexing'
                    ELSE 'other'
                END
            ) AS operation_kind,
            COALESCE(usage.input_tokens, 0) AS input_tokens,
            COALESCE(usage.output_tokens, 0) AS output_tokens,
            COALESCE(usage.total_tokens, 0) AS total_tokens,
            COALESCE(usage.llm_tokens, 0) AS llm_tokens,
            COALESCE(usage.semantic_tokens, 0) AS semantic_tokens,
            COALESCE(usage.requests, 0) AS requests,
            COALESCE(usage.estimated_requests, 0) AS estimated_requests,
            COALESCE(usage.updated_at, jobs.created_at) AS usage_updated_at
        FROM jobs
        LEFT JOIN job_token_usage_totals AS usage ON usage.job_id = jobs.id
        WHERE jobs.project_id = ?
          AND jobs.status IN ('running', 'paused', 'retry', 'pending')
        ORDER BY
            CASE jobs.status
                WHEN 'running' THEN 0
                WHEN 'paused' THEN 1
                WHEN 'retry' THEN 2
                ELSE 3
            END,
            jobs.priority DESC,
            datetime(jobs.created_at) ASC
        LIMIT 1
        "#,
    )
    .bind(project_id)
    .fetch_optional(pool);

    let (counts, current) = tokio::try_join!(counts, current)?;
    Ok((counts, current))
}

async fn get_optional_project_token_usage(
    pool: &crate::db::DbPool,
    project_id: &str,
    range: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> Result<Option<crate::db::ProjectTokenUsageRange>> {
    match range {
        Some((from, until)) => Ok(Some(
            crate::db::get_project_token_usage_daily(pool, project_id, from, until).await?,
        )),
        None => Ok(None),
    }
}

fn non_negative_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or_default()
}

fn project_pause_details(
    state: &crate::db::ProjectPauseState,
    running_jobs: i64,
) -> ProjectPauseDetails {
    let phase = if !state.paused {
        ProjectPausePhase::Active
    } else if running_jobs > 0 {
        ProjectPausePhase::Pausing
    } else {
        ProjectPausePhase::Paused
    };

    ProjectPauseDetails {
        paused: state.paused,
        phase,
        paused_at: if state.paused {
            state.paused_at.as_deref().map(parse_datetime)
        } else {
            None
        },
        until: if state.paused {
            state.paused_until.as_deref().map(parse_datetime)
        } else {
            None
        },
        automatic_resume: state.paused && state.paused_until.is_some(),
        deferred_work: ProjectDeferredWork {
            files: state.deferred_files,
            commits: state.deferred_commits,
            full_reindex: state.force_reindex_pending,
            full_commit_sync: state.force_commit_sync_pending,
        },
    }
}

fn classify_project_health(
    pause_phase: ProjectPausePhase,
    jobs: &ProjectHealthJobCounts,
    llm_available: bool,
    semantic_available: bool,
) -> (ProjectHealthStatus, ProjectActivity) {
    if pause_phase == ProjectPausePhase::Pausing {
        return (
            ProjectHealthStatus::IndexingPausing,
            ProjectActivity::Pausing,
        );
    }
    if pause_phase == ProjectPausePhase::Paused {
        return (ProjectHealthStatus::IndexingPaused, ProjectActivity::Paused);
    }

    let activity = if jobs.running > 0 {
        ProjectActivity::Indexing
    } else if !llm_available || !semantic_available || jobs.waiting() > 0 {
        ProjectActivity::Waiting
    } else if jobs.failed_last_24_hours > 0 {
        ProjectActivity::Error
    } else {
        ProjectActivity::Idle
    };

    let status = if !llm_available {
        ProjectHealthStatus::LlmNotAvailable
    } else if !semantic_available {
        ProjectHealthStatus::SemanticNotAvailable
    } else if jobs.running > 0 {
        ProjectHealthStatus::Indexing
    } else if jobs.waiting() > 0 {
        ProjectHealthStatus::Waiting
    } else if jobs.failed_last_24_hours > 0 {
        ProjectHealthStatus::IndexingError
    } else {
        ProjectHealthStatus::Ready
    };

    (status, activity)
}

fn project_health_description(status: ProjectHealthStatus) -> &'static str {
    match status {
        ProjectHealthStatus::Ready => "The project is ready.",
        ProjectHealthStatus::Indexing => "The project is indexing.",
        ProjectHealthStatus::Waiting => "Indexing is waiting for queued work to start.",
        ProjectHealthStatus::IndexingPausing => {
            "Indexing is stopping at the next safe processing boundary."
        }
        ProjectHealthStatus::IndexingPaused => {
            "Indexing is paused. Queued work will keep its position."
        }
        ProjectHealthStatus::LlmNotAvailable => {
            "The language service is unavailable, so indexing cannot continue."
        }
        ProjectHealthStatus::SemanticNotAvailable => {
            "Semantic indexing is unavailable, so indexing cannot continue."
        }
        ProjectHealthStatus::IndexingError => {
            "Indexing stopped after an error. Check the project job logs for details."
        }
    }
}

/// Format the LLM-unavailable health message. When every credentialed LLM
/// provider is deferred by an upstream 429 Retry-After, unrestricted admins
/// see the deferral expiry time and provider name; non-admins and restricted
/// tokens see the expiry time, status code, and general reason without naming
/// any provider.
fn llm_unavailable_description(
    deferral: Option<&crate::services::LlmDeferralInfo>,
    include_provider_name: bool,
) -> String {
    match deferral {
        Some(info) if include_provider_name => format!(
            "deferred until {}, reason 429 from {}",
            info.until
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            info.provider
        ),
        Some(info) => format!(
            "deferred until {}, reason 429 (rate limited)",
            info.until
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        ),
        None => project_health_description(ProjectHealthStatus::LlmNotAvailable).to_string(),
    }
}

/// Default and maximum page sizes for the unindexed-file list.
const UNINDEXED_FILES_DEFAULT_LIMIT: u32 = 50;
const UNINDEXED_FILES_MAX_LIMIT: u32 = 200;

/// Maximum files accepted in one client skip report.
const MAX_REPORTED_SKIPS_PER_REQUEST: usize = 1000;

fn index_job_summary(job: crate::db::Job) -> IndexJobSummary {
    IndexJobSummary {
        id: job.id,
        status: job.status,
        processed: job.processed_items,
        failed: job.failed_items,
        total: job.total_items,
        created_at: parse_datetime(&job.created_at),
        started_at: job.started_at.as_deref().map(parse_datetime),
        completed_at: job.completed_at.as_deref().map(parse_datetime),
    }
}

/// Build the per-project index-health block (issue #44).
///
/// Derived entirely from existing rows: skip markers, client-reported
/// skips, and the jobs table. Reasons are read from whatever the rows
/// carry, so reasons added later (issue #43) appear here unchanged. The
/// verdict degrades on recorded failures, on oversize skips, and on
/// failures reported by the most recent finished index or reindex attempt
/// (issue #51), which covers files that failed without leaving a marker.
pub async fn project_index_health(
    db: &crate::db::DbPool,
    project_id: &str,
    files_offset: u32,
    files_limit: u32,
) -> Result<ProjectIndexHealth> {
    let files_indexed =
        u64::try_from(crate::db::count_indexed_files(db, project_id).await?).unwrap_or_default();

    let mut unindexed_by_reason = std::collections::HashMap::new();
    let mut failed_by_stage = std::collections::HashMap::new();
    let mut files_skipped = 0u64;
    let mut files_failed = 0u64;
    let mut oversize = 0u64;
    for group in crate::db::count_unindexed_files_by_reason(db, project_id).await? {
        let count = u64::try_from(group.count).unwrap_or_default();
        if crate::db::is_failure_reason(&group.reason) {
            files_failed += count;
            let stage = group.failure_stage.unwrap_or_else(|| "unknown".to_string());
            *failed_by_stage.entry(stage).or_insert(0) += count;
        } else {
            files_skipped += count;
        }
        if group.reason == "file_too_large" {
            oversize += count;
        }
        *unindexed_by_reason.entry(group.reason).or_insert(0) += count;
    }
    let total_unindexed = files_skipped + files_failed;

    let max_file_bytes = crate::config::effective_max_file_bytes(
        crate::db::get_project(db, project_id).await?.max_file_bytes,
    );
    let files_over_cap_kept =
        u64::try_from(crate::db::count_over_cap_kept_files(db, project_id, max_file_bytes).await?)
            .unwrap_or_default();
    let over_cap_kept_files = if files_over_cap_kept == 0 {
        Vec::new()
    } else {
        crate::db::list_over_cap_kept_files(db, project_id, max_file_bytes, i64::from(files_limit))
            .await?
            .into_iter()
            .map(|row| OverCapKeptFileEntry {
                path: row.path,
                size: row.size_bytes.and_then(|v| u64::try_from(v).ok()),
                max_file_bytes: row.max_file_bytes.and_then(|v| u64::try_from(v).ok()),
            })
            .collect()
    };

    let files = crate::db::list_unindexed_files(
        db,
        project_id,
        i64::from(files_limit),
        i64::from(files_offset),
    )
    .await?
    .into_iter()
    .map(|row| UnindexedFileEntry {
        path: row.path,
        size: row.size_bytes.and_then(|value| u64::try_from(value).ok()),
        transient: row.origin == "indexer" && crate::db::is_transient_reason(&row.reason),
        reason: row.reason,
        failure_stage: row.failure_stage,
        error: row.error,
        last_attempt: parse_datetime(&row.last_attempt),
        job_id: row.job_id,
        origin: row.origin,
    })
    .collect();

    let last_index_job =
        crate::db::get_latest_project_job_of_type(db, project_id, crate::db::JobType::IndexRepo)
            .await?
            .map(index_job_summary);
    let last_reindex_job =
        crate::db::get_latest_project_job_of_type(db, project_id, crate::db::JobType::ReindexRepo)
            .await?
            .map(index_job_summary);
    let heal_history: Vec<IndexJobSummary> = crate::db::list_project_jobs_of_type(
        db,
        project_id,
        crate::db::JobType::HealEmbeddings,
        10,
    )
    .await?
    .into_iter()
    .map(index_job_summary)
    .collect();

    // Issue #51: judge only the most recent FINISHED attempt. Before this
    // the leg degraded when either of the two latest jobs had failures,
    // so a clean full reindex could never clear a verdict pinned by an
    // older incremental job that failed, and polled verdicts went stale.
    // An attempt still pending or running has not reported yet: it is not
    // judged until it finishes, so the verdict neither flips early nor
    // loses the last finished outcome while a reindex is in flight. On
    // equal timestamps the reindex is taken (it is later in the chain and
    // max_by_key keeps the last maximum).
    let last_attempt_failed = last_index_job
        .iter()
        .chain(last_reindex_job.iter())
        .filter(|job| matches!(job.status.as_str(), "completed" | "failed"))
        .max_by_key(|job| job.completed_at.unwrap_or(job.created_at))
        .map(|job| job.failed > 0 || job.status == "failed")
        .unwrap_or(false);
    let verdict = if files_failed > 0 || oversize > 0 || last_attempt_failed {
        IndexHealthVerdict::Degraded
    } else {
        IndexHealthVerdict::Healthy
    };

    Ok(ProjectIndexHealth {
        verdict,
        files_seen: files_indexed + total_unindexed,
        files_indexed,
        files_skipped,
        files_failed,
        unindexed_by_reason,
        failed_by_stage,
        unindexed_files: UnindexedFilesPage {
            files,
            total: total_unindexed,
            offset: files_offset,
            limit: files_limit,
        },
        files_over_cap_kept,
        over_cap_kept_files,
        last_index_job,
        last_reindex_job,
        heal_history,
    })
}

// ============================================================================
// Handlers
// ============================================================================

/// Pause project work at the next safe processing boundary.
#[axum::debug_handler]
async fn pause_project(
    State(state): State<AppState>,
    Extension(access): Extension<ProjectAccessContext>,
    request: Option<Json<PauseProjectRequest>>,
) -> Result<Json<PauseProjectResponse>> {
    let until = request.and_then(|Json(request)| request.until);
    if until.is_some_and(|until| until <= Utc::now()) {
        return Err(Error::Validation(
            "Pause until must be strictly in the future".into(),
        ));
    }
    let pause =
        crate::db::set_project_pause(&state.db, &access.project_id, Some(&access.user_id), until)
            .await?;
    let (running_jobs,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE project_id = ? AND status = 'running'")
            .bind(&access.project_id)
            .fetch_one(&state.db)
            .await?;
    let pause = project_pause_details(&pause, running_jobs);
    let description = match pause.phase {
        ProjectPausePhase::Pausing => {
            "Pause requested. In-flight work will stop at the next safe processing boundary."
        }
        ProjectPausePhase::Paused => "The project is paused.",
        ProjectPausePhase::Active => "The project is active.",
    };

    Ok(Json(PauseProjectResponse {
        project_id: access.project_id,
        pause,
        description: description.into(),
    }))
}

/// Resume project work without changing its queue position.
#[axum::debug_handler]
async fn resume_project(
    State(state): State<AppState>,
    Extension(access): Extension<ProjectAccessContext>,
) -> Result<Json<ResumeProjectResponse>> {
    let resumed = crate::db::resume_project(&state.db, &access.project_id).await?;

    Ok(Json(ResumeProjectResponse {
        project_id: access.project_id,
        resumed_jobs: resumed.resumed_jobs,
        queued_jobs: resumed.queued_jobs.len() as u64,
        description: "The project is active. Queued work can continue from its previous position."
            .into(),
    }))
}

/// Return daily token usage for one authorised project.
#[axum::debug_handler]
async fn get_project_token_usage(
    State(state): State<AppState>,
    Extension(access): Extension<ProjectAccessContext>,
    Query(query): Query<ProjectTokenUsageQuery>,
) -> Result<Json<crate::db::ProjectTokenUsageRange>> {
    let (from, until) =
        resolve_token_usage_range(query.from, query.until, query.range, Utc::now())?;
    let usage =
        crate::db::get_project_token_usage_daily(&state.db, &access.project_id, from, until)
            .await?;
    Ok(Json(usage))
}

/// Return durable token usage for one job belonging to the authorised project.
#[axum::debug_handler]
async fn get_project_job_token_usage(
    State(state): State<AppState>,
    Extension(access): Extension<ProjectAccessContext>,
    Path((_project_id, job_id)): Path<(String, String)>,
) -> Result<Json<crate::db::JobTokenUsage>> {
    let usage = crate::db::get_job_token_usage(&state.db, &access.project_id, &job_id).await?;
    Ok(Json(usage))
}

/// Return fast, sanitised health for one authorised project.
#[axum::debug_handler]
async fn get_project_health(
    State(state): State<AppState>,
    Extension(access): Extension<ProjectAccessContext>,
    token_auth: Option<Extension<crate::middleware::AuthContext>>,
    Query(query): Query<ProjectHealthQuery>,
) -> Result<Json<ProjectHealthResponse>> {
    let include_provider_name = super::status::caller_sees_raw_provider_detail(
        access.user_role == "admin",
        token_auth.as_ref().map(|extension| &extension.0),
    );
    let checked_at = Utc::now();
    let include_usage = query.include_usage
        || query.from.is_some()
        || query.until.is_some()
        || query.range.is_some();
    let usage_range = if include_usage {
        Some(resolve_token_usage_range(
            query.from,
            query.until,
            query.range,
            checked_at,
        )?)
    } else {
        None
    };

    let database_checks = async {
        tokio::try_join!(
            crate::db::get_project(&state.db, &access.project_id),
            crate::db::get_project_pause(&state.db, &access.project_id),
            get_project_health_jobs(&state.db, &access.project_id),
            get_optional_project_token_usage(&state.db, &access.project_id, usage_range),
        )
    };
    // The project's own route: another provider's outage says nothing here.
    let llm_route = state.llm.route_for_project(&access.project_id).await;
    let provider_checks = async {
        tokio::join!(
            state.llm.is_available_on(&llm_route),
            state.embeddings.has_providers()
        )
    };
    let files_limit = query
        .files_limit
        .unwrap_or(UNINDEXED_FILES_DEFAULT_LIMIT)
        .clamp(1, UNINDEXED_FILES_MAX_LIMIT);
    let index_health_check = project_index_health(
        &state.db,
        &access.project_id,
        query.files_offset,
        files_limit,
    );

    let (database_result, (llm_available, semantic_available), index) =
        tokio::join!(database_checks, provider_checks, index_health_check);
    let (project, pause_state, (job_counts, current_job), token_usage) = database_result?;
    let index = index?;

    let pause = project_pause_details(&pause_state, job_counts.running);
    let (status, activity) =
        classify_project_health(pause.phase, &job_counts, llm_available, semantic_available);

    let mut issues = Vec::new();
    if pause.phase == ProjectPausePhase::Pausing {
        issues.push(ProjectHealthIssue {
            status: ProjectHealthStatus::IndexingPausing,
            description: project_health_description(ProjectHealthStatus::IndexingPausing).into(),
        });
    } else if pause.phase == ProjectPausePhase::Paused {
        issues.push(ProjectHealthIssue {
            status: ProjectHealthStatus::IndexingPaused,
            description: project_health_description(ProjectHealthStatus::IndexingPaused).into(),
        });
    }
    let llm_deferral = if !llm_available {
        state.llm.active_deferral_on(&llm_route).await
    } else {
        None
    };

    if !llm_available {
        issues.push(ProjectHealthIssue {
            status: ProjectHealthStatus::LlmNotAvailable,
            description: llm_unavailable_description(llm_deferral.as_ref(), include_provider_name),
        });
    }
    if !semantic_available {
        issues.push(ProjectHealthIssue {
            status: ProjectHealthStatus::SemanticNotAvailable,
            description: project_health_description(ProjectHealthStatus::SemanticNotAvailable)
                .into(),
        });
    }
    if job_counts.failed_last_24_hours > 0 {
        let count = non_negative_u64(job_counts.failed_last_24_hours);
        let noun = if count == 1 { "job has" } else { "jobs have" };
        issues.push(ProjectHealthIssue {
            status: ProjectHealthStatus::IndexingError,
            description: format!(
                "{count} indexing {noun} failed in the last 24 hours. Check the project job logs for details."
            ),
        });
    }

    let pending = non_negative_u64(job_counts.pending);
    let running = non_negative_u64(job_counts.running);
    let retrying = non_negative_u64(job_counts.retrying);
    let paused_jobs = non_negative_u64(job_counts.paused);
    let indexing = match current_job {
        Some(job) => {
            let processed_items = u64::try_from(job.processed_items).ok();
            let total_items = job.total_items.and_then(|value| u64::try_from(value).ok());
            let progress_percent = total_items.and_then(|total| {
                if total == 0 {
                    None
                } else {
                    Some(((processed_items.unwrap_or_default().min(total) * 100) / total) as u32)
                }
            });
            let operation =
                crate::db::ProjectTokenUsageOperation::from_database(&job.operation_kind)?;
            let totals = crate::db::ProjectTokenUsageTotals {
                input_tokens: job.input_tokens,
                output_tokens: job.output_tokens,
                total_tokens: job.total_tokens,
                llm_tokens: job.llm_tokens,
                semantic_tokens: job.semantic_tokens,
                indexing_tokens: if operation == crate::db::ProjectTokenUsageOperation::Indexing {
                    job.total_tokens
                } else {
                    0
                },
                search_tokens: if operation == crate::db::ProjectTokenUsageOperation::Search {
                    job.total_tokens
                } else {
                    0
                },
                other_tokens: if operation == crate::db::ProjectTokenUsageOperation::Other {
                    job.total_tokens
                } else {
                    0
                },
                requests: job.requests,
                estimated_requests: job.estimated_requests,
            };
            let token_usage = crate::db::JobTokenUsage {
                job_id: job.id.clone(),
                project_id: job.project_id,
                operation,
                accuracy: totals.accuracy(),
                totals,
                updated_at: parse_datetime(&job.usage_updated_at),
            };
            ProjectIndexingHealth {
                in_progress: job_counts.running > 0,
                job_id: Some(job.id),
                processed_items,
                total_items,
                progress_percent,
                last_indexed_at: project.last_indexed_at.as_deref().map(parse_datetime),
                token_usage: Some(token_usage),
            }
        }
        None => ProjectIndexingHealth {
            in_progress: false,
            job_id: None,
            processed_items: None,
            total_items: None,
            progress_percent: None,
            last_indexed_at: project.last_indexed_at.as_deref().map(parse_datetime),
            token_usage: None,
        },
    };

    let description = if status == ProjectHealthStatus::LlmNotAvailable {
        llm_unavailable_description(llm_deferral.as_ref(), include_provider_name)
    } else {
        project_health_description(status).into()
    };

    Ok(Json(ProjectHealthResponse {
        project: ProjectHealthIdentity {
            id: project.id,
            slug: project.slug,
            name: project.name,
        },
        status,
        activity,
        description,
        pause,
        queue: ProjectHealthQueue {
            pending,
            running,
            retrying,
            paused: paused_jobs,
            waiting: pending + retrying + paused_jobs,
            failed_last_24_hours: non_negative_u64(job_counts.failed_last_24_hours),
        },
        indexing,
        errors: ProjectHealthErrors {
            count_last_24_hours: non_negative_u64(job_counts.failed_last_24_hours),
            last_error_at: job_counts.last_error_at.as_deref().map(parse_datetime),
            issues,
        },
        index,
        token_usage,
        checked_at,
    }))
}

/// Request body for reporting client-side skipped files.
#[derive(Debug, Deserialize)]
pub struct ReportSkippedFilesRequest {
    /// Files the client saw but did not send.
    pub files: Vec<ReportedSkipEntry>,
}

/// One client-reported skip.
#[derive(Debug, Deserialize)]
pub struct ReportedSkipEntry {
    /// Path relative to the project root.
    pub path: String,
    /// Size in bytes as the client saw it.
    pub size: Option<u64>,
    /// Why the file was not sent. Must be one of the known skip reasons.
    pub reason: String,
}

/// Response for the skip report endpoint.
#[derive(Debug, Serialize)]
pub struct ReportSkippedFilesResponse {
    /// Entries recorded (created or updated in place).
    pub recorded: u64,
}

/// Record files a client chose not to upload (issue #44).
///
/// POST /projects/:id/files/skipped
///
/// Where a client uploads content instead of pointing Fold at a
/// directory, only the client knows which files it left out. Reported
/// skips join the indexer's skip markers in the index-health block of
/// GET /projects/:id/health. Reports are idempotent per path: resending
/// the full skip list updates rows in place. A reported path that the
/// server has since indexed, or holds its own skip marker for, is
/// shadowed automatically in the report.
#[axum::debug_handler]
async fn report_skipped_files(
    State(state): State<AppState>,
    Extension(access): Extension<ProjectAccessContext>,
    Json(body): Json<ReportSkippedFilesRequest>,
) -> Result<Json<ReportSkippedFilesResponse>> {
    if body.files.is_empty() {
        return Err(Error::Validation(
            "At least one file entry is required".into(),
        ));
    }
    if body.files.len() > MAX_REPORTED_SKIPS_PER_REQUEST {
        return Err(Error::Validation(format!(
            "Maximum {} files per report",
            MAX_REPORTED_SKIPS_PER_REQUEST
        )));
    }

    let mut skips = Vec::with_capacity(body.files.len());
    for entry in body.files {
        // Normalise to the forward-slash relative form skip markers use,
        // then validate, so a backslash path cannot smuggle traversal
        // segments past the check.
        let path = entry.path.replace('\\', "/");
        validate_changed_file_path(&path)?;
        if !crate::db::REPORTABLE_SKIP_REASONS.contains(&entry.reason.as_str()) {
            return Err(Error::Validation(format!(
                "Unknown skip reason '{}'. Known reasons: {}",
                entry.reason,
                crate::db::REPORTABLE_SKIP_REASONS.join(", ")
            )));
        }
        skips.push(crate::db::ReportedSkip {
            path,
            size_bytes: entry.size.and_then(|value| i64::try_from(value).ok()),
            reason: entry.reason,
        });
    }

    let recorded = crate::db::upsert_reported_skips(&state.db, &access.project_id, &skips).await?;
    Ok(Json(ReportSkippedFilesResponse { recorded }))
}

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
    token_auth: Option<axum::extract::Extension<crate::middleware::AuthContext>>,
) -> Result<Json<ListProjectsResponse>> {
    let limit = query.limit.min(100);
    let name = query.name.as_deref();
    let group = query.group.as_deref();
    let project_scope = token_auth
        .as_ref()
        .and_then(|axum::extract::Extension(token)| token.project_ids.as_deref());

    // Fetch projects and count -- admin sees all, non-admin uses permission-aware query
    let (projects, total) = if auth.is_admin() {
        let projects = crate::db::list_projects_filtered(
            &state.db,
            name,
            group,
            project_scope,
            limit as i64,
            query.offset as i64,
        )
        .await?;
        let total = crate::db::count_projects_filtered(&state.db, name, group, project_scope)
            .await
            .unwrap_or(0) as u32;
        (projects, total)
    } else {
        let projects = crate::db::list_accessible_projects(
            &state.db,
            &auth.user_id,
            name,
            group,
            project_scope,
            limit as i64,
            query.offset as i64,
        )
        .await?;
        let total = crate::db::count_accessible_projects(
            &state.db,
            &auth.user_id,
            name,
            group,
            project_scope,
        )
        .await
        .unwrap_or(0) as u32;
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
            let max_file_bytes = p.effective_max_file_bytes();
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
                max_file_bytes,
                created_at: parse_datetime(&p.created_at),
                updated_at: parse_datetime(&p.updated_at),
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
    token_auth: Option<axum::extract::Extension<crate::middleware::AuthContext>>,
) -> Result<Json<serde_json::Value>> {
    let project_scope = token_auth
        .as_ref()
        .and_then(|axum::extract::Extension(token)| token.project_ids.as_deref());
    let mut sql = String::from(
        "SELECT DISTINCT p.project_group FROM projects p \
         WHERE p.project_group IS NOT NULL AND p.project_group != ''",
    );
    if !auth.is_admin() {
        sql.push_str(
            " AND (p.id IN (SELECT project_id FROM project_members WHERE user_id = ?) \
             OR p.id IN (SELECT pgm.project_id FROM project_group_members pgm \
             INNER JOIN group_members gm ON pgm.group_id = gm.group_id WHERE gm.user_id = ?))",
        );
    }
    if let Some(ids) = project_scope {
        if ids.is_empty() {
            sql.push_str(" AND 1=0");
        } else {
            let placeholders = vec!["?"; ids.len()].join(", ");
            sql.push_str(&format!(" AND p.id IN ({})", placeholders));
        }
    }
    sql.push_str(" ORDER BY p.project_group ASC");

    let mut query = sqlx::query_as::<_, (String,)>(&sql);
    if !auth.is_admin() {
        query = query.bind(&auth.user_id).bind(&auth.user_id);
    }
    if let Some(ids) = project_scope {
        for id in ids {
            query = query.bind(id);
        }
    }
    let rows = query.fetch_all(&state.db).await.map_err(Error::Database)?;
    let groups: Vec<String> = rows.into_iter().map(|(group,)| group).collect();
    Ok(Json(serde_json::json!({ "groups": groups })))
}

/// Create a new project (admin only).
///
/// POST /projects
///
/// Creates a new project with the given details. Restricted to global admins
/// with an unscoped credential. The creating user is automatically added as a
/// member with write access.
#[axum::debug_handler]
async fn create_project(
    State(state): State<AppState>,
    axum::extract::Extension(auth): axum::extract::Extension<crate::middleware::AuthUser>,
    token_auth: Option<axum::extract::Extension<crate::middleware::AuthContext>>,
    Json(request): Json<CreateProjectRequest>,
) -> Result<Json<ProjectResponse>> {
    if !auth.is_admin()
        || token_auth
            .as_ref()
            .is_some_and(|axum::extract::Extension(token)| token.is_project_scoped())
    {
        return Err(Error::Forbidden);
    }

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

    // The one root check (system directories, the server's own state,
    // other projects' roots); see validate_project_root.
    validate_project_root(
        &state.db,
        auth.is_admin(),
        &root_path,
        None,
        request.provider == "local",
    )
    .await?;

    // Resolve access token: manual PAT > connected account (with refresh) > auto-resolve from user's connections > none
    let (resolved_token, resolved_account_id) = if request.access_token.is_some() {
        (request.access_token, None)
    } else if let Some(ref account_id) = request.connected_account_id {
        let account =
            crate::db::get_connected_account_for_user(&state.db, account_id, &auth.user_id)
                .await
                .unwrap_or(None);
        if let Some(account) = account {
            crate::services::check_account_provider(&account, &request.provider)?;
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
            crate::services::check_account_provider(&account, &request.provider)?;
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
    let index_patterns = request.include.map(|p| serde_json::to_string(&p).unwrap());
    let ignore_patterns = request.exclude.map(|p| serde_json::to_string(&p).unwrap());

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

    let project = crate::db::create_project_with_pause(
        &state.db,
        input,
        request.paused.then_some(auth.user_id.as_str()),
    )
    .await?;

    let setup = setup_project_post_creation_with_options(
        &state,
        &project,
        &auth.user_id,
        PostCreationOptions {
            register_webhook: request.webhook,
        },
    )
    .await;

    let ignored_authors = project
        .ignored_commit_authors
        .as_ref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();

    let include = project.index_patterns_vec();
    let exclude = project.ignore_patterns_vec();
    let max_file_bytes = project.effective_max_file_bytes();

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
        max_file_bytes,
        created_at: parse_datetime(&project.created_at),
        updated_at: parse_datetime(&project.updated_at),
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
    let index_patterns_json = request.include.map(|p| serde_json::to_string(&p).unwrap());
    let ignore_patterns_json = request.exclude.map(|p| serde_json::to_string(&p).unwrap());

    let input = crate::db::UpdateProject {
        slug: None, // Don't allow slug changes via this endpoint
        name: request.name,
        description: request.description,
        ignored_commit_authors: ignored_authors_json,
        remote_branch: request.remote_branch,
        project_group: request.project_group,
        index_patterns: index_patterns_json,
        ignore_patterns: ignore_patterns_json,
        max_file_bytes: request.max_file_bytes,
    };

    let project = crate::db::update_project(&state.db, &existing.id, input).await?;

    // Queue a reindex job when the branch or patterns change
    if branch_changed || patterns_changed {
        let reason = if branch_changed {
            "branch change"
        } else {
            "pattern change"
        };
        // Issue #54: a pattern or branch change is an operator request, so
        // the guard advises and never refuses. The reindex it queues is
        // change-detected, so a failing provider costs a paused job, not a
        // rebuild — but the operator should still see that it is failing.
        guard_advisory(
            &state,
            crate::services::IndexPath::PatternChange,
            crate::services::ProviderNeeds::EmbeddingAndLlm,
            &project,
            reason,
        )
        .await;
        let job_id = crate::models::new_id();
        match crate::db::admit_project_work(
            &state.db,
            crate::db::CreateJob::new(job_id, crate::db::JobType::ReindexRepo)
                .with_project(project.id.clone()),
            crate::db::DeferredWorkIntent::reindex(false),
        )
        .await
        {
            Ok(crate::db::ProjectWorkAdmission::AlreadyQueued(job)) => {
                tracing::info!(
                    existing_job_id = %job.id,
                    reason = reason,
                    "Merged reindex request after {} into active project work", reason
                );
            }
            Ok(crate::db::ProjectWorkAdmission::Deferred(deferred)) => {
                tracing::info!(
                    project_id = %deferred.project_id,
                    generation = deferred.generation,
                    reason = reason,
                    "Recorded reindex request after {} while project is paused", reason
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
    let max_file_bytes = project.effective_max_file_bytes();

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
        max_file_bytes,
        created_at: parse_datetime(&project.created_at),
        updated_at: parse_datetime(&project.updated_at),
    }))
}

/// Request to choose a project's LLM provider.
#[derive(Debug, Deserialize)]
pub struct SetProjectLlmProviderRequest {
    /// Provider ID, or null to return to the server's default providers.
    /// Required: a body without it is refused, so a mistyped field can't move
    /// the project to another account.
    #[serde(deserialize_with = "Option::deserialize")]
    pub provider_id: Option<String>,
}

/// The LLM provider a project uses.
#[derive(Debug, Serialize)]
pub struct ProjectLlmProviderResponse {
    pub project_id: String,
    /// Null when the project uses the server's default providers.
    pub provider: Option<ProjectLlmProvider>,
}

/// A provider as shown on a project: never its key or config.
#[derive(Debug, Serialize)]
pub struct ProjectLlmProvider {
    pub id: String,
    pub name: String,
    /// False means the project's LLM work waits: it never falls back.
    pub enabled: bool,
}

/// Get the LLM provider a project uses.
///
/// GET /projects/:id/llm-provider
#[axum::debug_handler]
async fn get_project_llm_provider(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProjectLlmProviderResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;
    let provider = match crate::db::get_project_llm_provider_id(&state.db, &project.id).await? {
        Some(provider_id) => crate::db::get_llm_provider(&state.db, &provider_id).await?,
        None => None,
    };
    Ok(Json(ProjectLlmProviderResponse {
        project_id: project.id,
        provider: provider.map(|provider| ProjectLlmProvider {
            enabled: provider.is_enabled(),
            id: provider.id,
            name: provider.name,
        }),
    }))
}

/// Choose the LLM provider a project uses, or return it to the server default.
///
/// PUT /projects/:id/llm-provider
///
/// Applies to the project's next LLM call. A call already under way finishes
/// on the provider it started with.
#[axum::debug_handler]
async fn set_project_llm_provider(
    State(state): State<AppState>,
    Extension(user): Extension<crate::middleware::AuthUser>,
    Path(id): Path<String>,
    Json(request): Json<SetProjectLlmProviderRequest>,
) -> Result<Json<ProjectLlmProviderResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;
    let provider = match request.provider_id.as_deref() {
        Some(provider_id) => {
            let provider = crate::db::get_llm_provider(&state.db, provider_id)
                .await?
                .ok_or_else(|| {
                    Error::Validation(format!("LLM provider not found: {provider_id}"))
                })?;
            if !provider.is_enabled() {
                return Err(Error::Validation(format!(
                    "LLM provider '{}' is disabled. Enable it before giving it to a project.",
                    provider.name
                )));
            }
            Some(provider)
        }
        None => None,
    };
    let provider_id = provider.as_ref().map(|provider| provider.id.as_str());
    crate::db::set_project_llm_provider_id(&state.db, &project.id, provider_id).await?;
    info!(
        project_id = %project.id,
        provider_id = provider_id.unwrap_or("server default"),
        user_id = %user.user_id,
        "Changed the project's LLM provider"
    );
    Ok(Json(ProjectLlmProviderResponse {
        project_id: project.id,
        provider: provider.map(|provider| ProjectLlmProvider {
            enabled: true,
            id: provider.id,
            name: provider.name,
        }),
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
    if project.provider != "github" {
        return Err(Error::Validation(
            "Branch listing is not supported for GitLab projects yet".into(),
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
    let token = crate::services::get_token_for_provider(&state.db, &account, "github").await?;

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
    let mut webhook_warning = None;
    if existing.is_remote() {
        if let Some(ref webhook_id_str) = existing.webhook_id {
            if let Ok(wh_id) = webhook_id_str.parse::<i64>() {
                let token = match resolve_project_access_token(&state, &existing).await {
                    Ok(token) => Some(token),
                    Err(e) => {
                        warn!(project_id = %existing.id, error = %e, "Webhook left on the remote");
                        if let Error::Validation(why) = e {
                            webhook_warning = Some(format!("The webhook was not removed. {why}"));
                        }
                        None
                    }
                };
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
        "jobs_deleted": deleted_jobs,
        "webhook_warning": webhook_warning,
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

    // Files seen by the indexer but skipped (no indexable content)
    let skipped_by_reason: std::collections::HashMap<String, u64> =
        crate::db::count_skipped_files_by_reason(&state.db, &project.id)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(reason, count)| (reason, count.max(0) as u64))
            .collect();
    let files_skipped: u64 = skipped_by_reason.values().sum();
    let stale_format_files = crate::db::count_stale_format_files(
        &state.db,
        &project.id,
        crate::services::INDEX_FORMAT_VERSION,
    )
    .await?
    .max(0) as u64;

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
        files_skipped,
        skipped_by_reason,
        stale_format_files,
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
                    (((j.processed_items as f64 / total as f64) * 100.0) as u32).min(100)
                }
            });
            RecentJob {
                id: j.id,
                job_type: j.job_type,
                status: j.status,
                progress,
                created_at: parse_datetime(&j.created_at),
                completed_at: j.completed_at.map(|s| parse_datetime(&s)),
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
                    (((job.processed_items as f64 / total as f64) * 100.0) as u32).min(100)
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

    let heal = crate::db::get_latest_project_job_of_type(
        &state.db,
        &project.id,
        crate::db::JobType::HealEmbeddings,
    )
    .await?
    .map(|j| ProjectHealStatus {
        job_id: j.id,
        status: j.status,
        blocked_reason: j.blocked_reason,
        rows_missing: j.total_items,
        rows_processed: j.processed_items,
        rows_failed: j.failed_items,
        result: j
            .result
            .as_deref()
            .and_then(|r| serde_json::from_str(r).ok()),
        created_at: parse_datetime(&j.created_at),
        started_at: j.started_at.map(|s| parse_datetime(&s)),
        completed_at: j.completed_at.map(|s| parse_datetime(&s)),
    });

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
        heal,
    }))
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
        crate::services::IndexerService::matches_patterns_pub(path, patterns)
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
            } else if path.is_file()
                && matches_glob(&rel_path, include)
                // Default dotfile layer (#52), same as the indexer's walker
                && !crate::services::IndexerService::is_default_dotfile_excluded(
                    &rel_path, include,
                )
            {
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
        .layer(middleware::from_fn_with_state(state, require_project_write));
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
            created_at: parse_datetime(&m.created_at),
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
        created_at: parse_datetime(&member.created_at),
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
        created_at: parse_datetime(&member.created_at),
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
        created_at: parse_datetime(&member.created_at),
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
        .layer(middleware::from_fn_with_state(state, require_project_write));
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
            created_at: parse_datetime(&m.created_at),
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
        created_at: parse_datetime(&member.created_at),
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
        created_at: parse_datetime(&member.created_at),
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
        created_at: parse_datetime(&member.created_at),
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
        .layer(middleware::from_fn_with_state(state, require_project_write));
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
    pub job_id: Option<Uuid>,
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

/// Response for the heal endpoint.
#[derive(Debug, Serialize)]
pub struct HealResponse {
    pub job_id: String,
    /// True when an active heal job already existed and was returned.
    pub already_queued: bool,
    pub message: String,
}

/// Provider-health note for indexing a person asked for (issue #54).
///
/// Operator requests are never refused by the index guard: somebody asked,
/// the size bound does not apply, and `force` still means "bypass change
/// detection", never "override provider health". What they get instead is
/// this note — in the server log, and in the response where the endpoint
/// has somewhere to put it — so a reindex started during an outage is not
/// a silent surprise.
async fn guard_advisory(
    state: &AppState,
    path: crate::services::IndexPath,
    needs: crate::services::ProviderNeeds,
    project: &crate::db::Project,
    trigger: &str,
) -> Option<String> {
    let route = state.llm.route_for_project(&project.id).await;
    let note = state.index_guard.advise(needs, &route).await?;
    warn!(
        path = path.as_str(),
        project = %project.slug,
        trigger,
        code = note.code.as_str(),
        "Operator-requested indexing proceeds while a provider is failing: {}",
        note.detail
    );
    Some(note.detail)
}

/// Queue an in-place vector heal for a project (issue #42).
///
/// POST /projects/:id/heal
///
/// Rebuilds vectors for memories that have none, from stored content and
/// the re-read source span, without the summariser. The explicit way to
/// repair a project when the startup scan is disabled
/// (FOLD_HEAL_ON_STARTUP=false) or after a provider outage.
#[axum::debug_handler]
async fn heal_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<HealResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;
    let job =
        crate::db::CreateJob::new(crate::models::new_id(), crate::db::JobType::HealEmbeddings)
            .with_project(&project.id)
            .with_payload(serde_json::json!({ "mode": "in_place", "requested_via": "api" }));
    let admission = crate::db::create_project_job_deduplicated(&state.db, job).await?;
    let already_queued = matches!(admission, crate::db::EnqueueResult::AlreadyQueued(_));
    let job = admission.into_job();
    let advisory = guard_advisory(
        &state,
        crate::services::IndexPath::HealJob,
        crate::services::ProviderNeeds::Embedding,
        &project,
        "heal requested",
    )
    .await;
    let mut message = if already_queued {
        "A heal job is already active for this project".to_string()
    } else {
        "Heal job queued: vectors are rebuilt in place, no LLM calls".to_string()
    };
    if let Some(note) = advisory {
        message.push_str(&format!(". Note: {}", note));
    }
    Ok(Json(HealResponse {
        job_id: job.id,
        already_queued,
        message,
    }))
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

    // Admit background work without creating a runnable job while paused.
    let job_id = crate::models::new_id();
    let admission = crate::db::admit_project_work(
        &state.db,
        crate::db::CreateJob::new(job_id.clone(), crate::db::JobType::ReindexRepo)
            .with_project(&project.id)
            .with_payload(serde_json::json!({ "force": force })),
        crate::db::DeferredWorkIntent::reindex(force),
    )
    .await?;

    // A force reindex also records a full commit history sync. The admission
    // transaction applies the cursor reset when that work becomes runnable.
    if force && project.is_remote() {
        let sync_job_id = crate::models::new_id();
        match crate::db::admit_project_work(
            &state.db,
            crate::db::CreateJob::new(sync_job_id, crate::db::JobType::SyncCommits)
                .with_project(&project.id)
                .with_payload(serde_json::json!({ "force": true })),
            crate::db::DeferredWorkIntent::sync_commits(true),
        )
        .await
        {
            Ok(crate::db::ProjectWorkAdmission::Created(job)) => {
                info!(
                    project_slug = %project.slug,
                    job_id = %job.id,
                    "Queued full commit re-sync alongside force reindex"
                )
            }
            Ok(crate::db::ProjectWorkAdmission::AlreadyQueued(job)) => {
                info!(
                    project_slug = %project.slug,
                    existing_job_id = %job.id,
                    "Merged full commit re-sync into active project work"
                )
            }
            Ok(crate::db::ProjectWorkAdmission::Deferred(deferred)) => info!(
                project_slug = %project.slug,
                generation = deferred.generation,
                "Recorded full commit re-sync while project is paused"
            ),
            Err(e) => {
                warn!(error = %e, project_slug = %project.slug, "Failed to queue commit re-sync for force reindex")
            }
        }
    }

    let (job_id, status, message) = match admission {
        crate::db::ProjectWorkAdmission::Created(job) => {
            info!(
                project_id = %project.id,
                project_slug = %project.slug,
                job_id = %job.id,
                force,
                "Queued reindex job for project"
            );
            let message = if force {
                format!(
                    "Force reindex job queued for project {} (every file will be re-summarised)",
                    project.slug
                )
            } else {
                format!("Reindex job queued for project {}", project.slug)
            };
            (Uuid::parse_str(&job.id).ok(), job.status, message)
        }
        crate::db::ProjectWorkAdmission::AlreadyQueued(job) => {
            info!(
                project_id = %project.id,
                project_slug = %project.slug,
                existing_job_id = %job.id,
                "Reindex already queued for project"
            );
            let message = format!(
                "Reindex already in progress for project {} (job {})",
                project.slug, job.id
            );
            (Uuid::parse_str(&job.id).ok(), job.status, message)
        }
        crate::db::ProjectWorkAdmission::Deferred(deferred) => {
            info!(
                project_id = %project.id,
                project_slug = %project.slug,
                generation = deferred.generation,
                force,
                "Recorded reindex while project is paused"
            );
            (
                None,
                "paused".to_string(),
                format!(
                    "Reindex recorded for project {}; it will run when the project resumes",
                    project.slug
                ),
            )
        }
    };

    // Issue #54: a reindex somebody asked for is never refused, whatever
    // the providers are doing. `force` means bypass change detection; it
    // has never meant, and must not become, an override of provider
    // health. All the guard does here is say what it knows.
    let mut message = message;
    if let Some(note) = guard_advisory(
        &state,
        crate::services::IndexPath::PatternChange,
        crate::services::ProviderNeeds::EmbeddingAndLlm,
        &project,
        if force { "force reindex" } else { "reindex" },
    )
    .await
    {
        message.push_str(&format!(". Note: {}", note));
    }

    Ok(Json(ReindexResponse {
        job_id,
        status,
        message,
    }))
}

/// Sync project with remote (for github/gitlab providers).
///
/// POST /projects/:id/sync
///
/// For remote providers: queues a walk of the files and a commit sync.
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
            let admission = crate::db::admit_project_work(
                &state.db,
                crate::db::CreateJob::new(job_id.clone(), crate::db::JobType::ReindexRepo)
                    .with_project(&project.id),
                crate::db::DeferredWorkIntent::file_changes(),
            )
            .await?;

            let (job_id, message) = match admission {
                crate::db::ProjectWorkAdmission::Created(job) => {
                    info!(
                        project_id = %project.id,
                        project_slug = %project.slug,
                        job_id = %job.id,
                        "Queued index job for local project"
                    );
                    (
                        Uuid::parse_str(&job.id).ok(),
                        format!("Scan job queued for local project {}", project.slug),
                    )
                }
                crate::db::ProjectWorkAdmission::AlreadyQueued(job) => {
                    info!(
                        project_id = %project.id,
                        project_slug = %project.slug,
                        existing_job_id = %job.id,
                        "Index already queued for local project"
                    );
                    (
                        Uuid::parse_str(&job.id).ok(),
                        format!(
                            "Index already in progress for project {} (job {})",
                            project.slug, job.id
                        ),
                    )
                }
                crate::db::ProjectWorkAdmission::Deferred(deferred) => {
                    info!(
                        project_id = %project.id,
                        project_slug = %project.slug,
                        generation = deferred.generation,
                        "Recorded local scan while project is paused"
                    );
                    (
                        None,
                        format!(
                            "Scan recorded for {}; it will run when the project resumes",
                            project.slug
                        ),
                    )
                }
            };

            Ok(Json(SyncResponse {
                project_id: project_uuid,
                new_commits: 0,
                job_id,
                message,
            }))
        }
        "github" | "gitlab" => {
            // Queue a walk without force: the worker pulls the repo, indexes
            // the files whose content changed and removes the deleted ones.
            // An IndexRepo job only reads the files named in its payload, and
            // a sync has none to name. Commit memories are handled by the
            // SyncCommits job, which tracks its own cursor
            // (projects.sync_cursor).
            let job_id = crate::models::new_id();
            let admission = crate::db::admit_project_work(
                &state.db,
                crate::db::CreateJob::new(job_id.clone(), crate::db::JobType::ReindexRepo)
                    .with_project(&project.id),
                crate::db::DeferredWorkIntent::file_changes(),
            )
            .await?;

            // Queue a commit sync (deduplicated): picks up everything newer
            // than the cursor, paginating as far back as needed.
            let sync_job_id = crate::models::new_id();
            match crate::db::admit_project_work(
                &state.db,
                crate::db::CreateJob::new(sync_job_id, crate::db::JobType::SyncCommits)
                    .with_project(&project.id),
                crate::db::DeferredWorkIntent::sync_commits(false),
            )
            .await
            {
                Ok(crate::db::ProjectWorkAdmission::Created(job)) => {
                    info!(project_slug = %project.slug, job_id = %job.id, "Queued commit sync for remote project")
                }
                Ok(crate::db::ProjectWorkAdmission::AlreadyQueued(job)) => {
                    info!(project_slug = %project.slug, existing_job_id = %job.id, "Commit sync already queued for remote project")
                }
                Ok(crate::db::ProjectWorkAdmission::Deferred(deferred)) => info!(
                    project_slug = %project.slug,
                    generation = deferred.generation,
                    "Recorded commit sync while project is paused"
                ),
                Err(e) => {
                    warn!(error = %e, project_slug = %project.slug, "Failed to queue commit sync job")
                }
            }

            let (job_id, message) = match admission {
                crate::db::ProjectWorkAdmission::Created(job) => {
                    info!(
                        project_id = %project.id,
                        project_slug = %project.slug,
                        job_id = %job.id,
                        "Queued index job for remote project"
                    );
                    (
                        Uuid::parse_str(&job.id).ok(),
                        format!(
                            "Sync queued for {}: file index and commit sync jobs running in background",
                            project.slug
                        ),
                    )
                }
                crate::db::ProjectWorkAdmission::AlreadyQueued(job) => {
                    info!(
                        project_id = %project.id,
                        project_slug = %project.slug,
                        existing_job_id = %job.id,
                        "Index already queued for remote project"
                    );
                    (
                        Uuid::parse_str(&job.id).ok(),
                        format!(
                            "Sync already in progress for {} (job {})",
                            project.slug, job.id
                        ),
                    )
                }
                crate::db::ProjectWorkAdmission::Deferred(deferred) => {
                    info!(
                        project_id = %project.id,
                        project_slug = %project.slug,
                        generation = deferred.generation,
                        "Recorded remote sync while project is paused"
                    );
                    (
                        None,
                        format!(
                            "Sync recorded for {}; it will run when the project resumes",
                            project.slug
                        ),
                    )
                }
            };

            Ok(Json(SyncResponse {
                project_id: project_uuid,
                new_commits: 0,
                job_id,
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

    for file_path in body.changed.iter().chain(&body.removed) {
        validate_changed_file_path(file_path)?;
    }

    let job_id = crate::models::new_id();

    // With no files named, queue a walk: an IndexRepo job only reads the files
    // in its payload.
    let (job_type, payload) = if body.changed.is_empty() && body.removed.is_empty() {
        (crate::db::JobType::ReindexRepo, None)
    } else {
        (
            crate::db::JobType::IndexRepo,
            Some(serde_json::json!({
                "files": body.changed,
                "removed": body.removed,
            })),
        )
    };

    let total_items = body.changed.len() + body.removed.len();

    let mut create_job =
        crate::db::CreateJob::new(job_id.clone(), job_type).with_project(&project.id);

    if let Some(payload) = payload {
        create_job = create_job.with_payload(payload);
        create_job = create_job.with_total_items(total_items as i32);
    }

    let admission = crate::db::admit_project_work(
        &state.db,
        create_job,
        crate::db::DeferredWorkIntent::file_changes(),
    )
    .await?;

    let (job_id, message) = match admission {
        crate::db::ProjectWorkAdmission::Created(job) => {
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
            (
                Uuid::parse_str(&job.id).ok(),
                format!("Index job queued for {} ({desc})", project.slug),
            )
        }
        crate::db::ProjectWorkAdmission::AlreadyQueued(job) => {
            info!(
                project_id = %project.id,
                project_slug = %project.slug,
                existing_job_id = %job.id,
                "Merged notify-changes into active project work"
            );
            (
                Uuid::parse_str(&job.id).ok(),
                format!(
                    "Changes merged into the active index job for {} (job {})",
                    project.slug, job.id
                ),
            )
        }
        crate::db::ProjectWorkAdmission::Deferred(deferred) => {
            info!(
                project_id = %project.id,
                project_slug = %project.slug,
                generation = deferred.generation,
                "Recorded notify-changes while project is paused"
            );
            (
                None,
                format!(
                    "Changes recorded for {}; indexing will continue when the project resumes",
                    project.slug
                ),
            )
        }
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

    Ok(Json(NotifyChangesResponse { job_id, message }))
}

/// Build the public `ProjectResponse` (with a live memory count) for a project.
async fn build_project_response(state: &AppState, project: crate::db::Project) -> ProjectResponse {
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
    let max_file_bytes = project.effective_max_file_bytes();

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
        max_file_bytes,
        created_at: parse_datetime(&project.created_at),
        updated_at: parse_datetime(&project.updated_at),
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
    token_auth: Option<axum::extract::Extension<crate::middleware::AuthContext>>,
    Path(id): Path<String>,
    Json(body): Json<RelocateRequest>,
) -> Result<Json<RelocateResponse>> {
    if token_auth
        .as_ref()
        .is_some_and(|extension| extension.0.is_project_scoped())
    {
        return Err(Error::Forbidden);
    }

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

    // The same root check as creation; the project's own current root
    // does not count as another project's.
    validate_project_root(&state.db, is_admin, &new_root_path, Some(&project.id), true).await?;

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
        let admission = crate::db::admit_project_work(
            &state.db,
            crate::db::CreateJob::new(new_job_id, crate::db::JobType::ReindexRepo)
                .with_project(&updated.id)
                .with_payload(serde_json::json!({ "force": false })),
            crate::db::DeferredWorkIntent::reindex(false),
        )
        .await?;
        match admission {
            crate::db::ProjectWorkAdmission::Created(job) => (
                Some(job.id.clone()),
                format!(
                    "Relocated {} to {}; incremental reconcile queued (job {})",
                    updated.slug, updated.root_path, job.id
                ),
            ),
            crate::db::ProjectWorkAdmission::AlreadyQueued(job) => (
                Some(job.id.clone()),
                format!(
                    "Relocated {} to {}; an index job was already queued (job {})",
                    updated.slug, updated.root_path, job.id
                ),
            ),
            crate::db::ProjectWorkAdmission::Deferred(deferred) => {
                info!(
                    project_id = %updated.id,
                    generation = deferred.generation,
                    "Recorded relocate reconcile while project is paused"
                );
                (
                    None,
                    format!(
                        "Relocated {} to {}; reconcile recorded for when the project resumes",
                        updated.slug, updated.root_path
                    ),
                )
            }
        }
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
    if project.provider != "github" {
        return Err(Error::Validation(
            "Commit sync is not supported for GitLab projects yet".into(),
        ));
    }

    let force = query.force.unwrap_or(false);

    let job_id = crate::models::new_id();
    let mut payload = serde_json::json!({ "force": force });
    if let Some(limit) = query.limit {
        payload["limit"] = serde_json::json!(limit);
    }
    let admission = crate::db::admit_project_work(
        &state.db,
        crate::db::CreateJob::new(job_id.clone(), crate::db::JobType::SyncCommits)
            .with_project(&project.id)
            .with_payload(payload),
        crate::db::DeferredWorkIntent::sync_commits(force),
    )
    .await?;

    let (job_id, status, message) = match admission {
        crate::db::ProjectWorkAdmission::Created(job) => {
            info!(
                project_id = %project.id,
                project_slug = %project.slug,
                job_id = %job.id,
                limit = ?query.limit,
                force,
                "Queued commit sync job for project"
            );
            let message = match (query.limit, force) {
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
            };
            (Uuid::parse_str(&job.id).ok(), job.status, message)
        }
        crate::db::ProjectWorkAdmission::AlreadyQueued(job) => {
            info!(
                project_id = %project.id,
                project_slug = %project.slug,
                existing_job_id = %job.id,
                "Commit sync already queued for project"
            );
            let message = format!(
                "Commit sync already in progress for {} (job {})",
                project.slug, job.id
            );
            (Uuid::parse_str(&job.id).ok(), job.status, message)
        }
        crate::db::ProjectWorkAdmission::Deferred(deferred) => {
            info!(
                project_id = %project.id,
                project_slug = %project.slug,
                generation = deferred.generation,
                force,
                "Recorded commit sync while project is paused"
            );
            (
                None,
                "paused".to_string(),
                format!(
                    "Commit sync recorded for {}; it will run when the project resumes",
                    project.slug
                ),
            )
        }
    };

    Ok(Json(ReindexResponse {
        job_id,
        status,
        message,
    }))
}

/// Default number of pull requests analyzed per `sync-pull-requests` backfill run.
pub const DEFAULT_PR_BACKFILL_LIMIT: usize = 200;

/// Hard server-side maximum pull requests analyzed per `sync-pull-requests` backfill run.
pub const MAX_PR_BACKFILL_LIMIT: usize = 1000;

/// Query parameters for sync-pull-requests (PR backfill).
#[derive(Debug, Deserialize, Default)]
pub struct SyncPullRequestsQuery {
    /// Optional cap on how many PRs to analyze in this run (default 200, max 1000).
    pub limit: Option<usize>,
    /// Re-analyze PRs even when they already have a linked memory.
    pub force: Option<bool>,
    /// GitHub PR state filter: "all" (default), "open", or "closed".
    pub state: Option<String>,
    /// When true, backfill only PRs already recorded in `git_pull_requests`
    /// without paginating GitHub's pulls list.
    pub db_only: Option<bool>,
    /// Optional comma-separated list of specific PR numbers to backfill (e.g. `12,34`).
    pub pr_numbers: Option<String>,
}

/// Backfill pull request diff analyses and searchable memories for a GitHub project.
///
/// POST /projects/:id/sync-pull-requests
///
/// Queues a background `sync_pull_requests` job that fetches pull requests
/// (open, closed, and merged), skips those that already have a linked memory
/// unless `force=true`, skips unmerged PRs from non-member authors, analyzes
/// each qualifying PR's top impactful files, and links the resulting
/// `MemoryType::Pr` memory to `git_pull_requests.memory_id`.
#[axum::debug_handler]
async fn sync_pull_requests(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<SyncPullRequestsQuery>,
) -> Result<Json<ReindexResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;

    if project.provider != "github" {
        return Err(Error::Validation(
            "sync-pull-requests only works with GitHub projects".into(),
        ));
    }

    if query.limit == Some(0) {
        return Err(Error::Validation("limit must be at least 1".into()));
    }
    let effective_limit = query
        .limit
        .unwrap_or(DEFAULT_PR_BACKFILL_LIMIT)
        .min(MAX_PR_BACKFILL_LIMIT);

    let pr_state = query
        .state
        .as_deref()
        .unwrap_or("all")
        .trim()
        .to_lowercase();
    if !matches!(pr_state.as_str(), "all" | "open" | "closed") {
        return Err(Error::Validation(format!(
            "Invalid state '{}': expected 'all', 'open', or 'closed'",
            pr_state
        )));
    }

    let pr_numbers = match query.pr_numbers.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            let mut parsed = Vec::new();
            for part in raw.split(',') {
                let trimmed = part.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let num: u32 = trimmed.parse().map_err(|_| {
                    Error::Validation(format!("Invalid pull request number: '{}'", trimmed))
                })?;
                if num == 0 {
                    return Err(Error::Validation(
                        "Pull request numbers must be positive integers".into(),
                    ));
                }
                if !parsed.contains(&num) {
                    parsed.push(num);
                }
            }
            if parsed.len() > 500 {
                return Err(Error::Validation(
                    "Maximum 500 pull request numbers per backfill request".into(),
                ));
            }
            if parsed.is_empty() {
                None
            } else {
                Some(parsed)
            }
        }
        _ => None,
    };

    let force = query.force.unwrap_or(false);
    let db_only = query.db_only.unwrap_or(false);

    let mut payload = serde_json::json!({
        "force": force,
        "state": pr_state,
        "db_only": db_only,
        "limit": effective_limit,
    });
    if let Some(ref nums) = pr_numbers {
        payload["pr_numbers"] = serde_json::json!(nums);
    }

    let job_id = crate::models::new_id();
    let admission = crate::db::create_project_job_deduplicated(
        &state.db,
        crate::db::CreateJob::new(job_id, crate::db::JobType::SyncPullRequests)
            .with_project(&project.id)
            .with_payload(payload),
    )
    .await?;

    let is_paused = crate::db::get_project_pause(&state.db, &project.id)
        .await
        .map(|s| s.paused)
        .unwrap_or(false);

    let (job_uuid, status, mut message) = match admission {
        crate::db::EnqueueResult::Created(job) => {
            info!(
                project_id = %project.id,
                project_slug = %project.slug,
                job_id = %job.id,
                limit = effective_limit,
                force,
                state = %pr_state,
                db_only,
                "Queued pull request backfill job for project"
            );
            let msg = if force {
                format!(
                    "Pull request re-analysis queued for {} (limit {} PRs)",
                    project.slug, effective_limit
                )
            } else {
                format!(
                    "Pull request backfill job queued for {} (missed PRs, limit {} PRs)",
                    project.slug, effective_limit
                )
            };
            (Uuid::parse_str(&job.id).ok(), job.status, msg)
        }
        crate::db::EnqueueResult::AlreadyQueued(job) => {
            info!(
                project_id = %project.id,
                project_slug = %project.slug,
                existing_job_id = %job.id,
                "Pull request backfill already queued for project"
            );
            (
                Uuid::parse_str(&job.id).ok(),
                job.status,
                format!(
                    "Pull request backfill already in progress for {} (job {})",
                    project.slug, job.id
                ),
            )
        }
    };

    if is_paused {
        message.push_str(" (project is paused; job will run when resumed)");
    }

    Ok(Json(ReindexResponse {
        job_id: job_uuid,
        status,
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
            return crate::services::get_token_for_provider(&state.db, &account, &project.provider)
                .await;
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
    let mut reason = None;
    if registered {
        let token = resolve_project_access_token(&state, &project).await;
        if let Err(Error::Validation(why)) = &token {
            reason = Some(why.clone());
        }
        if let Ok(token) = token {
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
        "reason": reason,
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
    use chrono::TimeZone;

    fn health_job_counts(
        pending: i64,
        running: i64,
        retrying: i64,
        paused: i64,
        failed: i64,
    ) -> ProjectHealthJobCounts {
        ProjectHealthJobCounts {
            pending,
            running,
            retrying,
            paused,
            failed_last_24_hours: failed,
            last_error_at: None,
        }
    }

    async fn seed_health_project(pool: &crate::db::DbPool, id: &str) {
        crate::db::create_project(
            pool,
            crate::db::CreateProject {
                id: id.to_string(),
                slug: id.to_string(),
                name: id.to_string(),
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
    }

    /// Issue #48: an all-known-failures pass now completes with failed
    /// counts instead of erroring into retry. The health verdict must
    /// read degraded either way, because the per-file records and the
    /// job's failed count carry it: nothing is hidden by completing.
    #[tokio::test]
    async fn index_health_verdict_degrades_for_known_failure_completions() {
        let pool = crate::db::init_pool(":memory:").await.unwrap();
        crate::db::migrate(&pool).await.unwrap();
        seed_health_project(&pool, "proj-complete").await;
        seed_health_project(&pool, "proj-fail").await;

        // Baseline: nothing recorded, both healthy.
        for id in ["proj-complete", "proj-fail"] {
            let health = project_index_health(&pool, id, 0, 10).await.unwrap();
            assert_eq!(health.verdict, IndexHealthVerdict::Healthy);
        }

        // The #48 path: the reindex job COMPLETED, carrying its failed
        // count, and the failing file carries its index_failed marker.
        crate::db::create_job(
            &pool,
            crate::db::CreateJob::new("job-complete".to_string(), crate::db::JobType::ReindexRepo)
                .with_project("proj-complete"),
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE jobs SET status = 'completed', completed_at = datetime('now'), \
             processed_items = 0, failed_items = 2 WHERE id = 'job-complete'",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO memories (id, project_id, type, source, content, file_path, metadata) \
             VALUES ('m-known', 'proj-complete', 'codebase', 'file', ?, 'docs/broken.md', \
             '{\"index_failed\":true,\"failure_stage\":\"summary\"}')",
        )
        .bind(crate::models::SKIP_MARKER_CONTENT)
        .execute(&pool)
        .await
        .unwrap();

        let health = project_index_health(&pool, "proj-complete", 0, 10)
            .await
            .unwrap();
        assert_eq!(health.verdict, IndexHealthVerdict::Degraded);
        assert_eq!(health.files_failed, 1);
        assert_eq!(health.last_reindex_job.as_ref().unwrap().failed, 2);
        assert_eq!(
            health.last_reindex_job.as_ref().unwrap().status,
            "completed"
        );

        // The unchanged path: a job that errored into failed status still
        // degrades, marker or not.
        crate::db::create_job(
            &pool,
            crate::db::CreateJob::new("job-fail".to_string(), crate::db::JobType::ReindexRepo)
                .with_project("proj-fail"),
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE jobs SET status = 'failed', completed_at = datetime('now') \
             WHERE id = 'job-fail'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let health = project_index_health(&pool, "proj-fail", 0, 10)
            .await
            .unwrap();
        assert_eq!(health.verdict, IndexHealthVerdict::Degraded);
    }

    /// A project whose only unindexed files are settled `unreadable` skips
    /// reports `files_failed: 0`, counts them under `files_skipped` and
    /// `unindexed_by_reason["unreadable"]`, keeps `verdict: Healthy`, and
    /// exposes each row's stored error text with `transient: false`.
    /// Callers (such as boot reindex triggers reading `files_failed`) see
    /// nothing failed to re-walk.
    #[tokio::test]
    async fn index_health_treats_unreadable_as_settled_skip_with_zero_failures() {
        let pool = crate::db::init_pool(":memory:").await.unwrap();
        crate::db::migrate(&pool).await.unwrap();
        seed_health_project(&pool, "proj-unreadable").await;
        seed_health_project(&pool, "proj-failed-err").await;

        sqlx::query(
            "INSERT INTO memories (id, project_id, type, source, content, file_path, metadata) \
             VALUES ('m-u1', 'proj-unreadable', 'codebase', 'file', ?, 'notes/a.md', \
             '{\"content_hash\":\"h1\",\"unreadable\":true,\"file_size\":420,\"error\":\"Failed to open notes/a.md: Permission denied (os error 13)\",\"job_id\":\"job-u1\"}')",
        )
        .bind(crate::models::SKIP_MARKER_CONTENT)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO memories (id, project_id, type, source, content, file_path, metadata) \
             VALUES ('m-u2', 'proj-unreadable', 'codebase', 'file', ?, 'notes/b.md', \
             '{\"content_hash\":\"h2\",\"unreadable\":true,\"file_size\":88,\"error\":\"Failed to open notes/b.md: Permission denied (os error 13)\",\"job_id\":\"job-u1\"}')",
        )
        .bind(crate::models::SKIP_MARKER_CONTENT)
        .execute(&pool)
        .await
        .unwrap();

        let health = project_index_health(&pool, "proj-unreadable", 0, 10)
            .await
            .unwrap();
        assert_eq!(health.verdict, IndexHealthVerdict::Healthy);
        assert_eq!(health.files_failed, 0);
        assert_eq!(health.files_skipped, 2);
        assert_eq!(health.files_seen, 2);
        assert_eq!(health.unindexed_by_reason.get("unreadable"), Some(&2));
        assert!(!health.unindexed_by_reason.contains_key("index_failed"));
        assert!(health.failed_by_stage.is_empty());
        assert_eq!(health.unindexed_files.files.len(), 2);
        let row = &health.unindexed_files.files[0];
        assert_eq!(row.path, "notes/a.md");
        assert_eq!(row.size, Some(420));
        assert_eq!(row.reason, "unreadable");
        assert_eq!(row.failure_stage, None);
        assert!(!row.transient);
        assert_eq!(
            row.error.as_deref(),
            Some("Failed to open notes/a.md: Permission denied (os error 13)")
        );
        assert_eq!(row.job_id.as_deref(), Some("job-u1"));
        assert_eq!(row.origin, "indexer");

        // Contrast with an index_failed row: counts as failed, degrades
        // verdict, transient: true, and also surfaces its stored error text.
        sqlx::query(
            "INSERT INTO memories (id, project_id, type, source, content, file_path, metadata) \
             VALUES ('m-f1', 'proj-failed-err', 'codebase', 'file', ?, 'docs/pushed.md', \
             '{\"index_failed\":true,\"failure_stage\":\"embedding\",\"error\":\"Embedding error: invalid input\",\"job_id\":\"job-f1\"}')",
        )
        .bind(crate::models::SKIP_MARKER_CONTENT)
        .execute(&pool)
        .await
        .unwrap();
        let failed_health = project_index_health(&pool, "proj-failed-err", 0, 10)
            .await
            .unwrap();
        assert_eq!(failed_health.verdict, IndexHealthVerdict::Degraded);
        assert_eq!(failed_health.files_failed, 1);
        assert_eq!(failed_health.files_skipped, 0);
        assert_eq!(
            failed_health.unindexed_by_reason.get("index_failed"),
            Some(&1)
        );
        let frow = &failed_health.unindexed_files.files[0];
        assert_eq!(frow.path, "docs/pushed.md");
        assert_eq!(frow.reason, "index_failed");
        assert_eq!(frow.failure_stage.as_deref(), Some("embedding"));
        assert!(frow.transient);
        assert_eq!(
            frow.error.as_deref(),
            Some("Embedding input rejected by provider")
        );
    }

    /// Issue #51: the last-attempt leg judges the most recent finished
    /// attempt only. A clean full reindex supersedes an older incremental
    /// job that failed; a newer failed attempt of either type degrades
    /// again; an attempt still running is not judged until it finishes.
    /// One project per scenario, so "latest job of type" never depends on
    /// same-second creation order.
    #[tokio::test]
    async fn index_health_verdict_follows_the_most_recent_finished_attempt() {
        let pool = crate::db::init_pool(":memory:").await.unwrap();
        crate::db::migrate(&pool).await.unwrap();

        async fn job(
            pool: &crate::db::DbPool,
            project: &str,
            id: &str,
            kind: crate::db::JobType,
            status: &str,
            failed: i32,
            completed_at: Option<&str>,
        ) {
            crate::db::create_job(
                pool,
                crate::db::CreateJob::new(id.to_string(), kind).with_project(project),
            )
            .await
            .unwrap();
            sqlx::query(
                "UPDATE jobs SET status = ?, failed_items = ?, completed_at = ? WHERE id = ?",
            )
            .bind(status)
            .bind(failed)
            .bind(completed_at)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        }
        use crate::db::JobType::{IndexRepo, ReindexRepo};

        // Typical production shape: an incremental job from July
        // failed one file and left no marker, then a clean full reindex
        // ran months later. Healthy, and the stale job is still reported.
        seed_health_project(&pool, "p-stale").await;
        job(
            &pool,
            "p-stale",
            "stale-index",
            IndexRepo,
            "completed",
            1,
            Some("2026-07-23 14:28:59"),
        )
        .await;
        job(
            &pool,
            "p-stale",
            "clean-reindex",
            ReindexRepo,
            "completed",
            0,
            Some("2026-09-12 19:36:38"),
        )
        .await;
        let health = project_index_health(&pool, "p-stale", 0, 10).await.unwrap();
        assert_eq!(health.verdict, IndexHealthVerdict::Healthy);
        assert_eq!(health.last_index_job.as_ref().unwrap().failed, 1);

        // Inverse: a newer incremental job that fails degrades again.
        seed_health_project(&pool, "p-newer-index").await;
        job(
            &pool,
            "p-newer-index",
            "old-reindex",
            ReindexRepo,
            "completed",
            0,
            Some("2026-09-12 19:36:38"),
        )
        .await;
        job(
            &pool,
            "p-newer-index",
            "newer-index",
            IndexRepo,
            "completed",
            1,
            Some("2026-09-12 19:39:51"),
        )
        .await;
        let health = project_index_health(&pool, "p-newer-index", 0, 10)
            .await
            .unwrap();
        assert_eq!(health.verdict, IndexHealthVerdict::Degraded);

        // Inverse: a newer reindex that errored into failed status degrades.
        seed_health_project(&pool, "p-newer-reindex").await;
        job(
            &pool,
            "p-newer-reindex",
            "old-index",
            IndexRepo,
            "completed",
            0,
            Some("2026-09-12 19:36:38"),
        )
        .await;
        job(
            &pool,
            "p-newer-reindex",
            "failed-reindex",
            ReindexRepo,
            "failed",
            0,
            Some("2026-09-12 20:00:00"),
        )
        .await;
        let health = project_index_health(&pool, "p-newer-reindex", 0, 10)
            .await
            .unwrap();
        assert_eq!(health.verdict, IndexHealthVerdict::Degraded);

        // In flight: a reindex still running is not judged. The verdict
        // keeps the last finished outcome (the stale failure) until the
        // reindex completes clean, then flips.
        seed_health_project(&pool, "p-running").await;
        job(
            &pool,
            "p-running",
            "stale-index-2",
            IndexRepo,
            "completed",
            1,
            Some("2026-07-23 14:28:59"),
        )
        .await;
        job(
            &pool,
            "p-running",
            "running-reindex",
            ReindexRepo,
            "running",
            0,
            None,
        )
        .await;
        let health = project_index_health(&pool, "p-running", 0, 10)
            .await
            .unwrap();
        assert_eq!(health.verdict, IndexHealthVerdict::Degraded);
        sqlx::query(
            "UPDATE jobs SET status = 'completed', completed_at = '2026-09-12 20:10:00' \
             WHERE id = 'running-reindex'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let health = project_index_health(&pool, "p-running", 0, 10)
            .await
            .unwrap();
        assert_eq!(health.verdict, IndexHealthVerdict::Healthy);
    }

    #[test]
    fn token_usage_ranges_are_unambiguous_and_retention_bounded() {
        let now = Utc.with_ymd_and_hms(2026, 7, 30, 12, 0, 0).unwrap();
        let default = resolve_token_usage_range(None, None, None, now).unwrap();
        assert_eq!(default, (now - Duration::hours(24), now));

        let week =
            resolve_token_usage_range(None, None, Some(TokenUsageRangePreset::Last7Days), now)
                .unwrap();
        assert_eq!(week, (now - Duration::days(7), now));

        assert!(resolve_token_usage_range(
            Some(now - Duration::hours(1)),
            Some(now),
            Some(TokenUsageRangePreset::Last24Hours),
            now,
        )
        .is_err());
        assert!(
            resolve_token_usage_range(Some(now - Duration::hours(1)), None, None, now).is_err()
        );
        assert!(resolve_token_usage_range(
            Some(now - Duration::days(8)),
            Some(now - Duration::days(1)),
            None,
            now,
        )
        .is_err());
    }

    #[test]
    fn pause_and_capability_failures_have_stable_precedence() {
        let running = health_job_counts(0, 1, 0, 0, 1);
        assert_eq!(
            classify_project_health(ProjectPausePhase::Paused, &running, false, false),
            (ProjectHealthStatus::IndexingPaused, ProjectActivity::Paused)
        );
        assert_eq!(
            classify_project_health(ProjectPausePhase::Pausing, &running, false, false),
            (
                ProjectHealthStatus::IndexingPausing,
                ProjectActivity::Pausing
            )
        );
        assert_eq!(
            classify_project_health(ProjectPausePhase::Active, &running, false, false),
            (
                ProjectHealthStatus::LlmNotAvailable,
                ProjectActivity::Indexing
            )
        );
        assert_eq!(
            classify_project_health(ProjectPausePhase::Active, &running, true, false),
            (
                ProjectHealthStatus::SemanticNotAvailable,
                ProjectActivity::Indexing
            )
        );
        assert_eq!(
            classify_project_health(ProjectPausePhase::Active, &running, true, true),
            (ProjectHealthStatus::Indexing, ProjectActivity::Indexing)
        );

        let waiting = health_job_counts(1, 0, 1, 0, 0);
        assert_eq!(
            classify_project_health(ProjectPausePhase::Active, &waiting, true, true),
            (ProjectHealthStatus::Waiting, ProjectActivity::Waiting)
        );
        let failed = health_job_counts(0, 0, 0, 0, 1);
        assert_eq!(
            classify_project_health(ProjectPausePhase::Active, &failed, true, true),
            (ProjectHealthStatus::IndexingError, ProjectActivity::Error)
        );
    }

    #[test]
    fn health_keys_and_descriptions_are_consumer_safe() {
        assert_eq!(
            serde_json::to_value(ProjectHealthStatus::LlmNotAvailable).unwrap(),
            serde_json::json!("llm_not_available")
        );
        assert_eq!(
            serde_json::to_value(ProjectHealthStatus::SemanticNotAvailable).unwrap(),
            serde_json::json!("semantic_not_available")
        );
        assert_eq!(
            serde_json::to_value(ProjectHealthStatus::IndexingPaused).unwrap(),
            serde_json::json!("indexing_paused")
        );

        for status in [
            ProjectHealthStatus::Ready,
            ProjectHealthStatus::Indexing,
            ProjectHealthStatus::Waiting,
            ProjectHealthStatus::IndexingPausing,
            ProjectHealthStatus::IndexingPaused,
            ProjectHealthStatus::LlmNotAvailable,
            ProjectHealthStatus::SemanticNotAvailable,
            ProjectHealthStatus::IndexingError,
        ] {
            let description = project_health_description(status).to_ascii_lowercase();
            for provider_name in ["openai", "anthropic", "claude", "gemini", "ollama"] {
                assert!(
                    !description.contains(provider_name),
                    "description exposed provider name {provider_name}: {description}"
                );
            }
        }
    }

    #[test]
    fn deferred_llm_health_description_shows_expiry_and_provider_for_admins_only() {
        let until = Utc.with_ymd_and_hms(2026, 12, 20, 16, 30, 0).unwrap();
        let deferral = crate::services::LlmDeferralInfo {
            provider: "gateway".to_string(),
            until,
        };
        assert_eq!(
            llm_unavailable_description(Some(&deferral), true),
            "deferred until 2026-12-20T16:30:00Z, reason 429 from gateway"
        );
        assert_eq!(
            llm_unavailable_description(Some(&deferral), false),
            "deferred until 2026-12-20T16:30:00Z, reason 429 (rate limited)"
        );
        assert_eq!(
            llm_unavailable_description(None, true),
            "The language service is unavailable, so indexing cannot continue."
        );
        assert_eq!(
            llm_unavailable_description(None, false),
            "The language service is unavailable, so indexing cannot continue."
        );
    }

    #[test]
    fn changed_file_paths_must_stay_relative_to_the_project() {
        assert!(validate_changed_file_path("src/main.rs").is_ok());
        assert!(validate_changed_file_path("Cargo.toml").is_ok());
        assert!(validate_changed_file_path("").is_err());
        assert!(validate_changed_file_path("../other-project/secret.rs").is_err());
        assert!(validate_changed_file_path("src/../secret.rs").is_err());
        assert!(validate_changed_file_path("./src/main.rs").is_err());
        assert!(validate_changed_file_path("/etc/passwd").is_err());

        #[cfg(windows)]
        {
            assert!(validate_changed_file_path(r"..\other-project\secret.rs").is_err());
            assert!(validate_changed_file_path(r"C:\Windows\win.ini").is_err());
        }
    }

    #[test]
    fn resolve_absolute_root_path_keeps_absolute_and_normalises() {
        // An absolute path is returned normalised (./ and ../ collapsed).
        let cwd = std::env::current_dir().expect("current directory should be available");
        let input = cwd.join("data/workspaces/./a/../b/fold");
        let resolved = resolve_absolute_root_path(&input.to_string_lossy());
        assert_eq!(resolved, cwd.join("data/workspaces/b/fold"));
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
