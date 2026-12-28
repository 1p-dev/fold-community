//! Status Routes
//!
//! Health checks, status endpoints, and metrics.
//!
//! Routes:
//! - GET /health - Basic health check
//! - GET /health/ready - Readiness check (all dependencies up)
//! - GET /health/live - Liveness check (server responding)
//! - GET /status - Detailed system status
//! - GET /status/jobs - List background jobs
//! - GET /status/jobs/:id - Get job details
//! - GET /status/jobs/:id/logs - Get job logs
//! - POST /status/jobs/:id/cancel - Cancel a job
//! - GET /metrics - Prometheus metrics endpoint

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::warn;
use uuid::Uuid;

use crate::middleware::{AuthContext, AuthUser};
use crate::services::PermissionService;
use crate::util::parse_datetime;
use crate::{AppState, Error, Result};

/// Whether this caller may see raw provider names, models, and upstream error
/// text. Only global admins acting without a restricted (project-scoped or
/// read-only) API token keep full provider text; project members and
/// restricted tokens see only the HTTP status code and a general reason.
pub(crate) fn caller_sees_raw_provider_detail(is_admin: bool, token: Option<&AuthContext>) -> bool {
    is_admin && !token.is_some_and(AuthContext::is_restricted)
}

/// Check that the caller is allowed to view (or, with `write=true`, modify)
/// a job. Admins see and act on every job. Non-admins must have project
/// access for the job's `project_id`. Jobs with no `project_id` (global
/// jobs like provider tests) are admin-only.
async fn check_job_access(
    state: &AppState,
    user: &AuthUser,
    token: Option<&AuthContext>,
    project_id: Option<&str>,
    write: bool,
) -> Result<()> {
    if token.is_some_and(|token| {
        project_id
            .map(|project_id| !token.allows_project(project_id))
            .unwrap_or_else(|| token.is_project_scoped())
    }) {
        return Err(Error::NotFound("Job not found".into()));
    }
    if user.is_admin() {
        return Ok(());
    }
    let Some(pid) = project_id else {
        return Err(Error::Forbidden);
    };
    let perm = PermissionService::new(state.db.clone());
    let allowed = if write {
        perm.can_write_project(&user.user_id, pid, &user.role)
            .await?
    } else {
        perm.can_read_project(&user.user_id, pid, &user.role)
            .await?
    };
    if !allowed {
        return Err(Error::Forbidden);
    }
    Ok(())
}

/// Project IDs whose jobs may be returned to this caller. `None` means an
/// unrestricted administrator; `Some([])` means no project jobs are visible.
async fn allowed_job_project_ids(
    state: &AppState,
    user: &AuthUser,
    token: Option<&AuthContext>,
) -> Result<Option<Vec<String>>> {
    if user.is_admin() {
        return Ok(token.and_then(|token| token.project_ids.clone()));
    }

    let permission_service = PermissionService::new(state.db.clone());
    let mut project_ids = permission_service
        .get_accessible_projects(&user.user_id, &user.role)
        .await?;
    if let Some(token) = token {
        project_ids.retain(|project_id| token.allows_project(project_id));
    }
    Ok(Some(project_ids))
}

// Global metrics (simple counters)
static REQUEST_COUNT: AtomicU64 = AtomicU64::new(0);
static ERROR_COUNT: AtomicU64 = AtomicU64::new(0);
static STARTUP_TIME: OnceLock<Instant> = OnceLock::new();

/// Initialize startup time. Call this once at server start.
pub fn init_startup_time() {
    let _ = STARTUP_TIME.get_or_init(Instant::now);
}

/// Get uptime in seconds since server start.
fn get_uptime_seconds() -> u64 {
    STARTUP_TIME
        .get()
        .map(|start| start.elapsed().as_secs())
        .unwrap_or(0)
}

/// Increment request counter.
pub fn inc_request_count() {
    REQUEST_COUNT.fetch_add(1, Ordering::Relaxed);
}

/// Increment error counter.
pub fn inc_error_count() {
    ERROR_COUNT.fetch_add(1, Ordering::Relaxed);
}

/// Build public health check routes (no auth required).
/// These are used by load balancers and monitoring systems.
pub fn health_routes() -> Router<AppState> {
    Router::new()
        .route("/health", get(health_check))
        .route("/health/ready", get(readiness_check))
        .route("/health/live", get(liveness_check))
        .route("/metrics", get(prometheus_metrics))
}

/// Build protected status routes (auth required).
/// These expose detailed system information.
pub fn protected_routes() -> Router<AppState> {
    Router::new()
        .route("/status", get(system_status))
        .route("/status/jobs", get(list_jobs))
        .route("/status/jobs/:job_id", get(get_job))
        .route("/status/jobs/:job_id/logs", get(get_job_logs))
        .route("/status/jobs/:job_id/cancel", post(cancel_job))
}

// ============================================================================
// Request/Response Types
// ============================================================================

/// Health check response.
#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: HealthStatus,
    pub version: String,
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthStatus {
    Healthy,
    Degraded,
    Unknown,
    Unhealthy,
}

/// Readiness check response.
#[derive(Debug, Serialize)]
pub struct ReadinessResponse {
    pub ready: bool,
    pub checks: Vec<DependencyCheck>,
}

#[derive(Debug, Serialize)]
pub struct DependencyCheck {
    pub name: String,
    pub status: HealthStatus,
    pub latency_ms: Option<u64>,
    pub message: Option<String>,
    pub last_probe_at: Option<DateTime<Utc>>,
}

/// System status response.
#[derive(Debug, Serialize)]
pub struct SystemStatusResponse {
    pub status: HealthStatus,
    pub version: String,
    pub uptime_seconds: u64,
    pub database: DatabaseStatus,
    pub qdrant: QdrantStatus,
    pub embeddings: EmbeddingStatus,
    pub llm: LlmStatus,
    pub jobs: JobsStatus,
    pub metrics: SystemMetrics,
    /// Completed run-once maintenance tasks (startup sweeps) and when they
    /// ran (issue #42: these used to be invisible from the API).
    pub maintenance: Vec<MaintenanceFlagStatus>,
    /// heal_embeddings jobs by status across every project.
    pub heal_jobs: HealJobsStatus,
    /// The last time the index guard refused a self-initiated indexing
    /// path (issue #54), so an operator can see that fold declined to
    /// start work and why. Carries the guard's own wording only, never
    /// provider response text (issue #47).
    pub last_guard_refusal: Option<crate::services::GuardRefusalStatus>,
}

/// A completed run-once maintenance task.
#[derive(Debug, Serialize)]
pub struct MaintenanceFlagStatus {
    pub name: String,
    pub completed_at: String,
}

/// Counts of heal_embeddings jobs by status.
#[derive(Debug, Serialize, Default)]
pub struct HealJobsStatus {
    pub pending: u32,
    pub running: u32,
    pub paused: u32,
    pub retry: u32,
    pub completed: u32,
    pub failed: u32,
}

#[derive(Debug, Serialize)]
pub struct DatabaseStatus {
    pub connected: bool,
    pub pool_size: u32,
    pub active_connections: u32,
}

#[derive(Debug, Serialize)]
pub struct QdrantStatus {
    pub connected: bool,
    pub collections: u32,
    pub total_points: u64,
}

#[derive(Debug, Serialize)]
pub struct EmbeddingStatus {
    pub model: String,
    pub loaded: bool,
    pub dimension: u32,
    /// False while the failure breaker is open (recent calls all failed).
    pub available: bool,
    /// Last all-provider failure message, if any.
    pub error: Option<String>,
    /// Consecutive all-provider failures (resets on success).
    pub error_count: u32,
}

#[derive(Debug, Serialize)]
pub struct LlmStatus {
    pub available: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub error: Option<String>,
    pub error_count: u32,
}

#[derive(Debug, Serialize)]
pub struct JobsStatus {
    pub pending: u32,
    pub running: u32,
    pub failed_24h: u32,
}

#[derive(Debug, Serialize)]
pub struct SystemMetrics {
    pub total_requests: u64,
    pub total_errors: u64,
    pub memory_usage_mb: u64,
}

/// Background job information.
#[derive(Debug, Serialize)]
pub struct JobInfo {
    pub id: Uuid,
    pub job_type: String,
    pub status: JobStatus,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub progress: Option<u32>,
    pub processed_items: Option<i32>,
    pub total_items: Option<i32>,
    pub failed_items: Option<i32>,
    pub priority: Option<i32>,
    pub retry_count: Option<i32>,
    pub max_retries: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub error: Option<String>,
    pub metadata: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Retry,
    Cancelled,
    /// Job is paused waiting for external resources (LLM/embedding providers)
    Paused,
}

/// Query parameters for listing jobs.
///
/// The `status` field supports:
/// - A single status: "pending", "running", "completed", "failed", "retry", "cancelled", "paused"
/// - The virtual status "active" which maps to pending + running + retry + paused
/// - Omitted: returns all jobs
#[derive(Debug, Deserialize, Default)]
pub struct ListJobsQuery {
    pub status: Option<String>,
    pub job_type: Option<String>,
    /// Filter to a single project (accepts project id or slug).
    pub project: Option<String>,
    #[serde(default)]
    pub offset: u32,
    #[serde(default = "default_limit")]
    pub limit: u32,
}

fn default_limit() -> u32 {
    20
}

/// List jobs response.
#[derive(Debug, Serialize)]
pub struct ListJobsResponse {
    pub jobs: Vec<JobInfo>,
    pub total: u32,
    pub offset: u32,
    pub limit: u32,
    pub counts: crate::db::JobStatusCounts,
}

// ============================================================================
// Path Extractors
// ============================================================================

#[derive(Debug, Deserialize)]
pub struct JobPath {
    pub job_id: Uuid,
}

// ============================================================================
// Handlers
// ============================================================================

/// Basic health check.
///
/// GET /health
///
/// Returns 200 if the server is running. Used by load balancers
/// for basic availability checking.
#[axum::debug_handler]
async fn health_check() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: HealthStatus::Healthy,
        version: env!("CARGO_PKG_VERSION").into(),
        timestamp: Utc::now(),
    })
}

/// Readiness check.
///
/// GET /health/ready
///
/// Checks if all dependencies are available and the service
/// is ready to handle requests. Returns 503 if not ready.
#[axum::debug_handler]
async fn readiness_check(State(state): State<AppState>) -> impl IntoResponse {
    let mut checks = Vec::new();
    let mut all_healthy = true;

    // Check database
    let db_check = check_database(&state).await;
    if db_check.status != HealthStatus::Healthy {
        all_healthy = false;
    }
    checks.push(db_check);

    // Check Qdrant
    let qdrant_check = check_qdrant(&state).await;
    if qdrant_check.status != HealthStatus::Healthy {
        all_healthy = false;
    }
    checks.push(qdrant_check);

    // Check embeddings model via the cached one-input probe shared with the
    // index guard. Readiness returns 503 ONLY when the database or Qdrant is
    // unhealthy: degraded, unknown, or unconfigured embeddings never fail
    // readiness, so a provider outage or fresh keyless install never pulls the
    // pod out of rotation.
    let embedding_check = check_embeddings(&state).await;
    checks.push(embedding_check);

    let response = ReadinessResponse {
        ready: all_healthy,
        checks,
    };

    let status = if all_healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    (status, Json(response))
}

/// Liveness check.
///
/// GET /health/live
///
/// Simple check that the server is responding.
/// Used by Kubernetes for restart decisions.
#[axum::debug_handler]
async fn liveness_check() -> StatusCode {
    StatusCode::OK
}

/// Detailed system status.
///
/// GET /status
///
/// Returns comprehensive status information including
/// database stats, queue status, and metrics.
#[axum::debug_handler]
async fn system_status(
    State(state): State<AppState>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthUser>,
    token_auth: Option<axum::extract::Extension<AuthContext>>,
) -> Result<Json<SystemStatusResponse>> {
    let token = token_auth.as_ref().map(|extension| &extension.0);
    if token.is_some_and(AuthContext::is_project_scoped) {
        return Err(Error::Forbidden);
    }
    let show_raw_provider = caller_sees_raw_provider_detail(auth.is_admin(), token);

    // Calculate actual uptime from startup time
    let uptime_seconds = get_uptime_seconds();

    // Get database status
    let database = get_database_status(&state).await?;

    // Get Qdrant status
    let qdrant = get_qdrant_status(&state).await?;

    // Get embedding status
    let embeddings = get_embedding_status(&state, show_raw_provider).await?;

    // Get LLM status
    let llm = get_llm_status(&state, show_raw_provider).await?;

    // Get jobs status
    let jobs = get_jobs_status(&state.db).await?;

    // Get metrics
    let metrics = SystemMetrics {
        total_requests: REQUEST_COUNT.load(Ordering::Relaxed),
        total_errors: ERROR_COUNT.load(Ordering::Relaxed),
        memory_usage_mb: get_memory_usage_mb(),
    };

    let last_guard_refusal = state.index_guard.last_refusal().await;

    let maintenance = crate::db::list_maintenance_flags(&state.db)
        .await?
        .into_iter()
        .map(|(name, completed_at)| MaintenanceFlagStatus { name, completed_at })
        .collect();

    let mut heal_jobs = HealJobsStatus::default();
    for (job_status, count) in
        crate::db::count_jobs_by_type(&state.db, crate::db::JobType::HealEmbeddings).await?
    {
        let count = count.max(0) as u32;
        match job_status.as_str() {
            "pending" => heal_jobs.pending = count,
            "running" => heal_jobs.running = count,
            "paused" => heal_jobs.paused = count,
            "retry" => heal_jobs.retry = count,
            "completed" => heal_jobs.completed = count,
            "failed" => heal_jobs.failed = count,
            _ => {}
        }
    }

    // Determine overall status. An embedding-provider outage degrades the
    // service (semantic search and indexing pause) but does not make it
    // unhealthy — most endpoints still work and the condition self-heals
    // when the provider recovers. Before issue #40 this stayed "healthy"
    // through a 26-hour 100%-failure window.
    let status = if !database.connected && !qdrant.connected {
        HealthStatus::Unhealthy
    } else if !database.connected || !qdrant.connected || !embeddings.available {
        HealthStatus::Degraded
    } else {
        HealthStatus::Healthy
    };

    Ok(Json(SystemStatusResponse {
        status,
        version: env!("CARGO_PKG_VERSION").into(),
        uptime_seconds,
        database,
        qdrant,
        embeddings,
        llm,
        jobs,
        metrics,
        maintenance,
        heal_jobs,
        last_guard_refusal,
    }))
}

/// Parse the status query parameter into a list of db statuses.
fn parse_status_filter(status: &Option<String>) -> Vec<crate::db::JobStatus> {
    match status.as_deref() {
        None => vec![], // all jobs
        Some("active") => vec![
            crate::db::JobStatus::Pending,
            crate::db::JobStatus::Running,
            crate::db::JobStatus::Retry,
            crate::db::JobStatus::Paused,
        ],
        Some(s) => {
            let parsed = match s {
                "pending" => Some(crate::db::JobStatus::Pending),
                "running" => Some(crate::db::JobStatus::Running),
                "completed" => Some(crate::db::JobStatus::Completed),
                "failed" => Some(crate::db::JobStatus::Failed),
                "retry" => Some(crate::db::JobStatus::Retry),
                "cancelled" => Some(crate::db::JobStatus::Cancelled),
                "paused" => Some(crate::db::JobStatus::Paused),
                _ => None,
            };
            parsed.into_iter().collect()
        }
    }
}

/// List background jobs.
///
/// GET /status/jobs (optionally ?project=<id-or-slug>)
#[axum::debug_handler]
async fn list_jobs(
    State(state): State<AppState>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthUser>,
    token_auth: Option<axum::extract::Extension<AuthContext>>,
    Query(query): Query<ListJobsQuery>,
) -> Result<Json<ListJobsResponse>> {
    // Resolve the optional project filter (id or slug) to a project id
    let project_id = match query.project.as_deref() {
        Some(p) => {
            let project = crate::db::get_project_by_id_or_slug(&state.db, p).await?;
            check_job_access(
                &state,
                &auth,
                token_auth.as_ref().map(|extension| &extension.0),
                Some(&project.id),
                false,
            )
            .await
            .map_err(|_| Error::NotFound(format!("Project not found: {}", p)))?;
            Some(project.id)
        }
        None => None,
    };
    list_jobs_impl(
        state,
        auth,
        token_auth.map(|extension| extension.0),
        query,
        project_id,
    )
    .await
}

/// List background jobs for one project.
///
/// GET /projects/:id/jobs — convenience alias for /status/jobs?project=:id
#[axum::debug_handler]
pub(crate) async fn list_project_jobs(
    State(state): State<AppState>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthUser>,
    token_auth: Option<axum::extract::Extension<AuthContext>>,
    Path(id): Path<String>,
    Query(query): Query<ListJobsQuery>,
) -> Result<Json<ListJobsResponse>> {
    let project = crate::db::get_project_by_id_or_slug(&state.db, &id).await?;
    list_jobs_impl(
        state,
        auth,
        token_auth.map(|extension| extension.0),
        query,
        Some(project.id),
    )
    .await
}

fn job_to_info(
    job: crate::db::Job,
    project_name: Option<String>,
    root_path: Option<&str>,
    show_raw_error: bool,
    id_override: Option<Uuid>,
    status_override: Option<JobStatus>,
) -> JobInfo {
    let id =
        id_override.unwrap_or_else(|| Uuid::parse_str(&job.id).unwrap_or_else(|_| Uuid::new_v4()));
    let status = status_override.unwrap_or_else(|| match job.status.as_str() {
        "pending" => JobStatus::Pending,
        "running" => JobStatus::Running,
        "completed" => JobStatus::Completed,
        "failed" => JobStatus::Failed,
        "retry" => JobStatus::Retry,
        "cancelled" => JobStatus::Cancelled,
        "paused" => JobStatus::Paused,
        _ => JobStatus::Pending,
    });
    let error = if show_raw_error {
        job.error
    } else {
        job.error
            .map(|err| crate::db::sanitise_job_error(&err, root_path))
    };

    JobInfo {
        id,
        job_type: job.job_type,
        status,
        project_id: job.project_id,
        project_name,
        processed_items: Some(job.processed_items),
        total_items: job.total_items,
        failed_items: Some(job.failed_items),
        priority: job.priority,
        retry_count: job.retry_count,
        max_retries: job.max_retries,
        progress: job.total_items.map(|total| {
            if total == 0 {
                100
            } else {
                (((job.processed_items as f64 / total as f64) * 100.0) as u32).min(100)
            }
        }),
        created_at: parse_datetime(&job.created_at),
        started_at: job.started_at.map(|s| parse_datetime(&s)),
        completed_at: job.completed_at.map(|s| parse_datetime(&s)),
        error,
        metadata: job
            .payload
            .and_then(|p| serde_json::from_str(&p).ok())
            .unwrap_or(serde_json::json!({})),
    }
}

async fn list_jobs_impl(
    state: AppState,
    auth: AuthUser,
    token: Option<AuthContext>,
    query: ListJobsQuery,
    project_id: Option<String>,
) -> Result<Json<ListJobsResponse>> {
    let limit = query.limit.min(100) as i64;
    let offset = query.offset as i64;
    let show_raw_error = caller_sees_raw_provider_detail(auth.is_admin(), token.as_ref());

    // Parse status filter (supports "active" virtual status)
    let db_statuses = parse_status_filter(&query.status);

    // Convert query job_type to db job_type
    let db_job_type = query
        .job_type
        .as_ref()
        .and_then(|t| crate::db::JobType::from_str(t));

    let allowed_project_ids = allowed_job_project_ids(&state, &auth, token.as_ref()).await?;
    let allowed_project_ids = allowed_project_ids.as_deref();

    // Fetch jobs and counts in parallel
    let jobs_fut = crate::db::list_jobs(
        &state.db,
        &db_statuses,
        db_job_type,
        project_id.as_deref(),
        allowed_project_ids,
        limit,
        offset,
    );
    let total_fut = crate::db::count_jobs(
        &state.db,
        &db_statuses,
        db_job_type,
        project_id.as_deref(),
        allowed_project_ids,
    );
    let counts_fut = crate::db::get_job_status_counts(&state.db, allowed_project_ids);

    let (jobs, total, counts) = tokio::try_join!(jobs_fut, total_fut, counts_fut)?;

    // Collect unique project_ids and look up project names and root paths
    let project_ids: Vec<&str> = jobs
        .iter()
        .filter_map(|j| j.project_id.as_deref())
        .collect::<std::collections::HashSet<&str>>()
        .into_iter()
        .collect();

    let mut project_info: std::collections::HashMap<String, (String, String)> =
        std::collections::HashMap::new();
    for pid in &project_ids {
        if let Ok(project) = crate::db::get_project(&state.db, pid).await {
            project_info.insert(pid.to_string(), (project.name, project.root_path));
        }
    }

    // Convert to API response format
    let job_infos: Vec<JobInfo> = jobs
        .into_iter()
        .map(|j| {
            let (project_name, root_path) =
                match j.project_id.as_ref().and_then(|pid| project_info.get(pid)) {
                    Some((name, root)) => (Some(name.clone()), Some(root.as_str())),
                    None => (None, None),
                };
            job_to_info(j, project_name, root_path, show_raw_error, None, None)
        })
        .collect();

    Ok(Json(ListJobsResponse {
        jobs: job_infos,
        total: total as u32,
        offset: query.offset,
        limit: limit as u32,
        counts,
    }))
}

/// Get job details.
///
/// GET /status/jobs/:job_id
#[axum::debug_handler]
async fn get_job(
    State(state): State<AppState>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthUser>,
    token_auth: Option<axum::extract::Extension<AuthContext>>,
    Path(path): Path<JobPath>,
) -> Result<Json<JobInfo>> {
    let job_id = path.job_id.to_string();
    let job = crate::db::get_job(&state.db, &job_id).await?;
    let token = token_auth.as_ref().map(|extension| &extension.0);
    check_job_access(&state, &auth, token, job.project_id.as_deref(), false).await?;
    let show_raw_error = caller_sees_raw_provider_detail(auth.is_admin(), token);

    let project = if let Some(ref pid) = job.project_id {
        crate::db::get_project(&state.db, pid).await.ok()
    } else {
        None
    };
    let (project_name, root_path) = match project {
        Some(p) => (Some(p.name), Some(p.root_path)),
        None => (None, None),
    };

    Ok(Json(job_to_info(
        job,
        project_name,
        root_path.as_deref(),
        show_raw_error,
        Some(path.job_id),
        None,
    )))
}

/// Job log entry.
#[derive(Debug, Serialize)]
pub struct JobLogEntry {
    pub id: String,
    pub level: String,
    pub message: String,
    pub metadata: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
}

/// Response for job logs.
#[derive(Debug, Serialize)]
pub struct JobLogsResponse {
    pub job_id: Uuid,
    pub logs: Vec<JobLogEntry>,
    pub total: u32,
}

/// Query parameters for job logs.
#[derive(Debug, Deserialize, Default)]
pub struct JobLogsQuery {
    /// Filter by minimum log level (debug, info, warn, error)
    pub level: Option<String>,
    /// Maximum number of logs to return
    #[serde(default = "default_logs_limit")]
    pub limit: u32,
}

fn default_logs_limit() -> u32 {
    100
}

/// Get job logs.
///
/// GET /status/jobs/:job_id/logs
#[axum::debug_handler]
async fn get_job_logs(
    State(state): State<AppState>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthUser>,
    token_auth: Option<axum::extract::Extension<AuthContext>>,
    Path(path): Path<JobPath>,
    Query(query): Query<JobLogsQuery>,
) -> Result<Json<JobLogsResponse>> {
    let job_id = path.job_id.to_string();

    // Verify job exists AND caller has read access on the job's project.
    let job = crate::db::get_job(&state.db, &job_id).await?;
    let token = token_auth.as_ref().map(|extension| &extension.0);
    check_job_access(&state, &auth, token, job.project_id.as_deref(), false).await?;
    let show_raw_error = caller_sees_raw_provider_detail(auth.is_admin(), token);
    let root_path = if !show_raw_error {
        match job.project_id.as_deref() {
            Some(pid) => crate::db::get_project(&state.db, pid)
                .await
                .ok()
                .map(|p| p.root_path),
            None => None,
        }
    } else {
        None
    };

    // Get logs with optional level filter
    let logs = if let Some(level_str) = query.level {
        let min_level = match level_str.to_lowercase().as_str() {
            "info" => crate::db::LogLevel::Info,
            "warn" | "warning" => crate::db::LogLevel::Warn,
            "error" => crate::db::LogLevel::Error,
            _ => crate::db::LogLevel::Info,
        };
        crate::db::list_job_logs_by_level(&state.db, &job_id, min_level).await?
    } else {
        crate::db::list_job_logs(&state.db, &job_id).await?
    };

    // Limit results
    let limit = query.limit.min(1000) as usize;
    let total = logs.len() as u32;
    let logs: Vec<JobLogEntry> = logs
        .into_iter()
        .take(limit)
        .map(|log| {
            let (message, metadata) = if show_raw_error {
                (
                    log.message,
                    log.metadata.and_then(|m| serde_json::from_str(&m).ok()),
                )
            } else {
                (
                    crate::db::sanitise_job_log_message(
                        &log.level,
                        &log.message,
                        root_path.as_deref(),
                    ),
                    None,
                )
            };
            JobLogEntry {
                id: log.id.to_string(),
                level: log.level,
                message,
                metadata,
                created_at: parse_datetime(&log.created_at),
            }
        })
        .collect();

    Ok(Json(JobLogsResponse {
        job_id: path.job_id,
        logs,
        total,
    }))
}

/// Cancel a job.
///
/// POST /status/jobs/:job_id/cancel
///
/// Cancels a pending, running, retry, or paused job. Running jobs
/// are cancelled cooperatively — the worker checks the cancelled
/// status and stops processing.
#[axum::debug_handler]
async fn cancel_job(
    State(state): State<AppState>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthUser>,
    token_auth: Option<axum::extract::Extension<AuthContext>>,
    Path(path): Path<JobPath>,
) -> Result<Json<JobInfo>> {
    let job_id = path.job_id.to_string();
    // Look up the job first so we can check access BEFORE cancelling.
    // Without this, any authenticated user could cancel any job by id.
    let existing = crate::db::get_job(&state.db, &job_id).await?;
    let token = token_auth.as_ref().map(|extension| &extension.0);
    check_job_access(&state, &auth, token, existing.project_id.as_deref(), true).await?;
    let show_raw_error = caller_sees_raw_provider_detail(auth.is_admin(), token);
    let job = crate::db::cancel_job(&state.db, &job_id).await?;

    let project = if let Some(ref pid) = job.project_id {
        crate::db::get_project(&state.db, pid).await.ok()
    } else {
        None
    };
    let (project_name, root_path) = match project {
        Some(p) => (Some(p.name), Some(p.root_path)),
        None => (None, None),
    };

    Ok(Json(job_to_info(
        job,
        project_name,
        root_path.as_deref(),
        show_raw_error,
        Some(path.job_id),
        Some(JobStatus::Cancelled),
    )))
}

/// Prometheus metrics endpoint.
///
/// GET /metrics
///
/// Returns metrics in Prometheus format.
#[axum::debug_handler]
async fn prometheus_metrics(State(_state): State<AppState>) -> impl IntoResponse {
    let total_requests = REQUEST_COUNT.load(Ordering::Relaxed);
    let total_errors = ERROR_COUNT.load(Ordering::Relaxed);
    let memory_mb = get_memory_usage_mb();

    let metrics = format!(
        r#"# HELP fold_requests_total Total number of HTTP requests
# TYPE fold_requests_total counter
fold_requests_total {}

# HELP fold_errors_total Total number of errors
# TYPE fold_errors_total counter
fold_errors_total {}

# HELP fold_memory_usage_bytes Current memory usage in bytes
# TYPE fold_memory_usage_bytes gauge
fold_memory_usage_bytes {}

# HELP fold_up Whether the service is up
# TYPE fold_up gauge
fold_up 1
"#,
        total_requests,
        total_errors,
        memory_mb * 1024 * 1024
    );

    (
        StatusCode::OK,
        [("Content-Type", "text/plain; version=0.0.4; charset=utf-8")],
        metrics,
    )
}

// ============================================================================
// Helper Functions
// ============================================================================

/// Check database connectivity.
async fn check_database(state: &AppState) -> DependencyCheck {
    let start = Instant::now();

    // Run a simple query to check connectivity
    let result = sqlx::query_as::<_, (i64,)>("SELECT 1")
        .fetch_one(&state.db)
        .await;

    let latency_ms = start.elapsed().as_millis() as u64;
    let (connected, message) = match result {
        Ok(_) => (true, None),
        Err(e) => {
            warn!(error = %e, "Readiness check: database error");
            (false, Some("Database unavailable".to_string()))
        }
    };

    DependencyCheck {
        name: "database".into(),
        status: if connected {
            HealthStatus::Healthy
        } else {
            HealthStatus::Unhealthy
        },
        latency_ms: Some(latency_ms),
        message,
        last_probe_at: None,
    }
}

/// Check Qdrant connectivity.
async fn check_qdrant(state: &AppState) -> DependencyCheck {
    let start = Instant::now();

    // Check Qdrant connection by trying to get collection info
    let result = state.qdrant.collection_info("_health_check").await;
    let latency_ms = start.elapsed().as_millis() as u64;

    // Connection is healthy if we get any response (including "not found")
    let (status, message) = match result {
        Ok(_) => (HealthStatus::Healthy, None),
        Err(e) => {
            let err_str = e.to_string();
            // "Not found" errors mean Qdrant is connected but collection doesn't exist
            if err_str.contains("Not found") || err_str.contains("doesn't exist") {
                (HealthStatus::Healthy, None)
            } else {
                warn!(error = %e, "Readiness check: Qdrant error");
                (
                    HealthStatus::Unhealthy,
                    Some("Qdrant unavailable".to_string()),
                )
            }
        }
    };

    DependencyCheck {
        name: "qdrant".into(),
        status,
        latency_ms: Some(latency_ms),
        message,
        last_probe_at: None,
    }
}

fn embedding_check_from_readiness(
    readiness: crate::services::EmbeddingReadiness,
    latency_ms: u64,
) -> DependencyCheck {
    let (status, message, last_probe_at) = match readiness {
        crate::services::EmbeddingReadiness::Healthy { last_probe_at } => {
            (HealthStatus::Healthy, None, Some(last_probe_at))
        }
        crate::services::EmbeddingReadiness::Degraded {
            last_probe_at,
            error,
        } => (
            HealthStatus::Degraded,
            Some(crate::db::sanitise_embedding_status_error(&error)),
            Some(last_probe_at),
        ),
        crate::services::EmbeddingReadiness::Unknown => (
            HealthStatus::Unknown,
            Some("Embedding provider probe in progress".to_string()),
            None,
        ),
        crate::services::EmbeddingReadiness::Unhealthy => (
            HealthStatus::Unhealthy,
            Some("No embedding provider configured".to_string()),
            None,
        ),
    };

    DependencyCheck {
        name: "embeddings".into(),
        status,
        latency_ms: Some(latency_ms),
        message,
        last_probe_at,
    }
}

/// Check embeddings model via the cached one-input probe shared with the index guard.
async fn check_embeddings(state: &AppState) -> DependencyCheck {
    let start = Instant::now();
    let readiness = state.index_guard.embedding_readiness().await;
    let latency_ms = start.elapsed().as_millis() as u64;
    embedding_check_from_readiness(readiness, latency_ms)
}

/// Get database status.
async fn get_database_status(state: &AppState) -> Result<DatabaseStatus> {
    // Get actual stats from connection pool
    let pool_options = state.db.options();
    let pool_size = pool_options.get_max_connections();

    // Check connectivity with a simple query
    let connected = sqlx::query_as::<_, (i64,)>("SELECT 1")
        .fetch_one(&state.db)
        .await
        .is_ok();

    Ok(DatabaseStatus {
        connected,
        pool_size,
        active_connections: state.db.size(),
    })
}

/// Get Qdrant status.
///
/// Lists collections (a single RPC, which doubles as the connectivity check)
/// and sums their point counts. The previous version hardcoded zeros here,
/// which made a healthy Qdrant look empty in /status and masked real state
/// during incident diagnosis.
async fn get_qdrant_status(state: &AppState) -> Result<QdrantStatus> {
    match state.qdrant.aggregate_stats().await {
        Ok((collections, total_points)) => Ok(QdrantStatus {
            connected: true,
            collections,
            total_points,
        }),
        Err(e) => {
            warn!(error = %e, "Qdrant status check failed");
            Ok(QdrantStatus {
                connected: false,
                collections: 0,
                total_points: 0,
            })
        }
    }
}

fn format_embedding_status(
    configured_model: Option<String>,
    dimension: u32,
    available: bool,
    error_info: Option<(String, u32)>,
    show_raw_provider: bool,
) -> EmbeddingStatus {
    // Keep `model` as a String (empty for non-admins) so clients such as the
    // web dashboard (`status.embeddings.model.split('/').pop() || 'Loaded'`)
    // stay compatible without learning the configured provider or model name.
    let model = if show_raw_provider {
        configured_model.unwrap_or_else(|| "hash-placeholder".to_string())
    } else {
        String::new()
    };

    let (error, error_count) = match error_info {
        Some((msg, count)) => {
            let text = if show_raw_provider {
                msg
            } else {
                crate::db::sanitise_embedding_status_error(&msg)
            };
            (Some(text), count)
        }
        None => (None, 0),
    };

    EmbeddingStatus {
        model,
        loaded: true,
        dimension,
        available,
        error,
        error_count,
    }
}

/// Get embedding model status.
async fn get_embedding_status(
    state: &AppState,
    show_raw_provider: bool,
) -> Result<EmbeddingStatus> {
    let configured_model = if show_raw_provider {
        let config = crate::config();
        config
            .embedding
            .providers
            .first()
            .map(|p| format!("{}/{}", p.name, p.model))
    } else {
        None
    };

    let in_error_state = state.embeddings.is_in_error_state().await;
    let error_info = state.embeddings.get_error_info().await;

    Ok(format_embedding_status(
        configured_model,
        state.embeddings.dimension().await as u32,
        !in_error_state,
        error_info,
        show_raw_provider,
    ))
}

fn format_llm_status(
    available: bool,
    configured_provider: Option<(String, String)>,
    error_info: Option<(String, u32)>,
    show_raw_provider: bool,
) -> LlmStatus {
    let (provider, model) = if available && show_raw_provider {
        match configured_provider {
            Some((provider, model)) => (Some(provider), Some(model)),
            None => (None, None),
        }
    } else {
        (None, None)
    };

    let (error, error_count) = match error_info {
        Some((msg, count)) => {
            let text = if show_raw_provider {
                msg
            } else {
                crate::db::sanitise_llm_status_error(&msg)
            };
            (Some(text), count)
        }
        None => (None, 0),
    };

    LlmStatus {
        available,
        provider,
        model,
        error,
        error_count,
    }
}

/// Get LLM provider status.
async fn get_llm_status(state: &AppState, show_raw_provider: bool) -> Result<LlmStatus> {
    // Check if LLM service is available
    let available = state.llm.is_available().await;

    let configured_provider = if available && show_raw_provider {
        let config = crate::config();
        config
            .llm
            .providers
            .first()
            .map(|p| (p.name.clone(), p.model.clone()))
    } else {
        None
    };

    // Get error info if any
    let error_info = state.llm.get_error_info().await;

    Ok(format_llm_status(
        available,
        configured_provider,
        error_info,
        show_raw_provider,
    ))
}

/// Get jobs status.
async fn get_jobs_status(db: &crate::db::DbPool) -> Result<JobsStatus> {
    let stats = crate::db::get_queue_stats(db).await?;
    Ok(JobsStatus {
        pending: stats.pending as u32 + stats.retry as u32,
        running: stats.running as u32,
        failed_24h: stats.failed_24h as u32,
    })
}

/// Get current memory usage in MB.
fn get_memory_usage_mb() -> u64 {
    // This is a simplified implementation
    // In production, you might use jemalloc stats or /proc/self/status on Linux
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_status_serialises_all_four_states_lowercase() {
        assert_eq!(
            serde_json::to_value(HealthStatus::Healthy).unwrap(),
            serde_json::json!("healthy")
        );
        assert_eq!(
            serde_json::to_value(HealthStatus::Degraded).unwrap(),
            serde_json::json!("degraded")
        );
        assert_eq!(
            serde_json::to_value(HealthStatus::Unknown).unwrap(),
            serde_json::json!("unknown")
        );
        assert_eq!(
            serde_json::to_value(HealthStatus::Unhealthy).unwrap(),
            serde_json::json!("unhealthy")
        );
    }

    #[test]
    fn dependency_check_serialises_last_probe_at_field() {
        let ts = Utc::now();
        let row = DependencyCheck {
            name: "embeddings".into(),
            status: HealthStatus::Healthy,
            latency_ms: Some(12),
            message: None,
            last_probe_at: Some(ts),
        };
        let value = serde_json::to_value(&row).unwrap();
        assert_eq!(value["name"], "embeddings");
        assert_eq!(value["status"], "healthy");
        assert!(value["last_probe_at"].is_string());

        let unknown_row = DependencyCheck {
            name: "embeddings".into(),
            status: HealthStatus::Unknown,
            latency_ms: Some(0),
            message: Some("Embedding provider probe in progress".into()),
            last_probe_at: None,
        };
        let unknown_value = serde_json::to_value(&unknown_row).unwrap();
        assert_eq!(unknown_value["status"], "unknown");
        assert!(unknown_value.get("last_probe_at").is_some());
        assert!(unknown_value["last_probe_at"].is_null());
    }

    #[test]
    fn caller_sees_raw_provider_detail_requires_unrestricted_admin() {
        let unrestricted = AuthContext {
            token_id: "tok-1".into(),
            user_id: "admin-1".into(),
            is_admin: true,
            project_ids: None,
            read_only: false,
            raw_token: String::new(),
        };
        let scoped = AuthContext {
            project_ids: Some(vec!["proj-1".into()]),
            ..unrestricted.clone()
        };
        let read_only = AuthContext {
            read_only: true,
            ..unrestricted.clone()
        };

        assert!(caller_sees_raw_provider_detail(true, None));
        assert!(caller_sees_raw_provider_detail(true, Some(&unrestricted)));
        assert!(!caller_sees_raw_provider_detail(true, Some(&scoped)));
        assert!(!caller_sees_raw_provider_detail(true, Some(&read_only)));
        assert!(!caller_sees_raw_provider_detail(false, None));
        assert!(!caller_sees_raw_provider_detail(false, Some(&unrestricted)));
    }

    #[test]
    fn status_formatters_hide_provider_identity_and_sanitise_errors_for_members() {
        let raw_llm_err =
            "Provider returned 429 Too Many Requests: Gemini dunning decision is deny for projects/123";
        let admin_llm = format_llm_status(
            true,
            Some(("gemini".into(), "gemini-2.5-flash".into())),
            Some((raw_llm_err.into(), 2)),
            true,
        );
        assert_eq!(admin_llm.provider.as_deref(), Some("gemini"));
        assert_eq!(admin_llm.model.as_deref(), Some("gemini-2.5-flash"));
        assert_eq!(admin_llm.error.as_deref(), Some(raw_llm_err));
        assert_eq!(admin_llm.error_count, 2);

        let member_llm = format_llm_status(
            true,
            Some(("gemini".into(), "gemini-2.5-flash".into())),
            Some((raw_llm_err.into(), 2)),
            false,
        );
        assert!(member_llm.available);
        assert_eq!(member_llm.provider, None);
        assert_eq!(member_llm.model, None);
        assert_eq!(
            member_llm.error.as_deref(),
            Some("LLM provider returned 429 (rate limited)")
        );
        assert_eq!(member_llm.error_count, 2);

        let raw_emb_err = "Provider error: Gemini error (403): key revoked for projects/999";
        let admin_emb = format_embedding_status(
            Some("gemini/text-embedding-004".into()),
            768,
            false,
            Some((raw_emb_err.into(), 3)),
            true,
        );
        assert_eq!(admin_emb.model, "gemini/text-embedding-004");
        assert_eq!(admin_emb.error.as_deref(), Some(raw_emb_err));

        let member_emb = format_embedding_status(
            Some("gemini/text-embedding-004".into()),
            768,
            false,
            Some((raw_emb_err.into(), 3)),
            false,
        );
        assert_eq!(member_emb.model, "");
        assert_eq!(
            member_emb.error.as_deref(),
            Some("Embedding provider returned 403 (authentication failed)")
        );
        assert_eq!(member_emb.error_count, 3);
    }

    #[test]
    fn embedding_readiness_check_sanitises_degraded_error_and_preserves_states() {
        let ts = Utc::now();

        let healthy = embedding_check_from_readiness(
            crate::services::EmbeddingReadiness::Healthy { last_probe_at: ts },
            5,
        );
        assert_eq!(healthy.status, HealthStatus::Healthy);
        assert_eq!(healthy.message, None);
        assert_eq!(healthy.last_probe_at, Some(ts));

        let degraded = embedding_check_from_readiness(
            crate::services::EmbeddingReadiness::Degraded {
                last_probe_at: ts,
                error: "Provider error: Gemini error (403): API key abc-secret revoked for billing account acme-org".to_string(),
            },
            12,
        );
        assert_eq!(degraded.status, HealthStatus::Degraded);
        assert_eq!(
            degraded.message.as_deref(),
            Some("Embedding provider returned 403 (authentication failed)")
        );
        assert_eq!(degraded.last_probe_at, Some(ts));

        let timed_out = embedding_check_from_readiness(
            crate::services::EmbeddingReadiness::Degraded {
                last_probe_at: ts,
                error: "Embedding provider probe timed out after 10s".to_string(),
            },
            10_000,
        );
        assert_eq!(timed_out.status, HealthStatus::Degraded);
        assert_eq!(
            timed_out.message.as_deref(),
            Some("Embedding request timed out")
        );

        let unknown =
            embedding_check_from_readiness(crate::services::EmbeddingReadiness::Unknown, 1);
        assert_eq!(unknown.status, HealthStatus::Unknown);
        assert_eq!(
            unknown.message.as_deref(),
            Some("Embedding provider probe in progress")
        );
        assert_eq!(unknown.last_probe_at, None);

        let unhealthy =
            embedding_check_from_readiness(crate::services::EmbeddingReadiness::Unhealthy, 1);
        assert_eq!(unhealthy.status, HealthStatus::Unhealthy);
        assert_eq!(
            unhealthy.message.as_deref(),
            Some("No embedding provider configured")
        );
        assert_eq!(unhealthy.last_probe_at, None);
    }
}
