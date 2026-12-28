//! Background job and job log database queries.
//!
//! Persistent SQLite-backed job queue with:
//! - Atomic job claiming (prevents duplicate processing)
//! - Priority-based scheduling
//! - Automatic retry with exponential backoff
//! - Stale job recovery
//! - Execution history tracking

use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;

use super::DbPool;

/// Default lock timeout in seconds (5 minutes)
const LOCK_TIMEOUT_SECS: i64 = 300;

/// Base retry delay in seconds
const BASE_RETRY_DELAY_SECS: i64 = 60;

/// Maximum retry delay in seconds (1 hour)
const MAX_RETRY_DELAY_SECS: i64 = 3600;

pub const JOB_BLOCKED_PROVIDER_UNAVAILABLE: &str = "provider_unavailable";
pub const JOB_BLOCKED_PROJECT_PAUSED: &str = "project_paused";

// ============================================================================
// Job Types
// ============================================================================

/// Job type enumeration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobType {
    IndexRepo,
    ReindexRepo,
    IndexHistory,
    SyncMetadata,
    ProcessWebhook,
    GenerateSummary,
    SyncCommits,
    /// Rebuild missing vectors for one project in place from stored
    /// content, without the summariser (issue #42).
    HealEmbeddings,
    /// Analyze a single pull request's diff and index it as a linked memory.
    AnalyzePullRequest,
    /// Backfill pull request analyses and memories for a project.
    SyncPullRequests,
    Custom,
}

impl JobType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::IndexRepo => "index_repo",
            Self::ReindexRepo => "reindex_repo",
            Self::IndexHistory => "index_history",
            Self::SyncMetadata => "sync_metadata",
            Self::ProcessWebhook => "process_webhook",
            Self::GenerateSummary => "generate_summary",
            Self::SyncCommits => "sync_commits",
            Self::HealEmbeddings => "heal_embeddings",
            Self::AnalyzePullRequest => "analyze_pull_request",
            Self::SyncPullRequests => "sync_pull_requests",
            Self::Custom => "custom",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "index_repo" => Some(Self::IndexRepo),
            "reindex_repo" => Some(Self::ReindexRepo),
            "index_history" => Some(Self::IndexHistory),
            "sync_metadata" => Some(Self::SyncMetadata),
            "process_webhook" => Some(Self::ProcessWebhook),
            "generate_summary" => Some(Self::GenerateSummary),
            "sync_commits" => Some(Self::SyncCommits),
            "heal_embeddings" => Some(Self::HealEmbeddings),
            "analyze_pull_request" => Some(Self::AnalyzePullRequest),
            "sync_pull_requests" => Some(Self::SyncPullRequests),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

/// Job status enumeration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Retry,
    Cancelled,
    /// Job is paused waiting for external resources (e.g., LLM/embedding providers)
    Paused,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Retry => "retry",
            Self::Cancelled => "cancelled",
            Self::Paused => "paused",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(Self::Pending),
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "retry" => Some(Self::Retry),
            "cancelled" => Some(Self::Cancelled),
            "paused" => Some(Self::Paused),
            _ => None,
        }
    }
}

/// Job priority levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum JobPriority {
    Low = 0,
    #[default]
    Normal = 5,
    High = 10,
    Critical = 20,
}

impl JobPriority {
    pub fn as_i32(&self) -> i32 {
        *self as i32
    }
}

/// Job record from the database.
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    #[sqlx(rename = "type")]
    pub job_type: String,
    pub status: String,
    pub project_id: Option<String>,
    pub total_items: Option<i32>,
    pub processed_items: i32,
    pub failed_items: i32,
    pub created_at: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub result: Option<String>, // JSON
    pub error: Option<String>,
    // New fields for enhanced queue
    pub payload: Option<String>,   // JSON payload for job-specific data
    pub priority: Option<i32>,     // Higher = more urgent
    pub max_retries: Option<i32>,  // Maximum retry attempts
    pub retry_count: Option<i32>,  // Current retry count
    pub locked_at: Option<String>, // When job was claimed
    pub locked_by: Option<String>, // Worker ID that claimed it
    pub scheduled_at: Option<String>, // For delayed jobs
    pub last_error: Option<String>, // Last error message for retries
    pub blocked_reason: Option<String>, // Why a paused job is blocked
}

impl Job {
    /// Get job type as enum.
    pub fn job_type_enum(&self) -> Option<JobType> {
        JobType::from_str(&self.job_type)
    }

    /// Get status as enum.
    pub fn status_enum(&self) -> Option<JobStatus> {
        JobStatus::from_str(&self.status)
    }

    /// Check if job is finished (completed or failed).
    pub fn is_finished(&self) -> bool {
        self.status == "completed" || self.status == "failed"
    }

    /// Check if job is running.
    pub fn is_running(&self) -> bool {
        self.status == "running"
    }

    /// Get progress as percentage (0-100).
    pub fn progress_percent(&self) -> Option<f64> {
        self.total_items.map(|total| {
            if total == 0 {
                100.0
            } else {
                (self.processed_items as f64 / total as f64) * 100.0
            }
        })
    }

    /// Parse result JSON.
    pub fn result_json<T: serde::de::DeserializeOwned>(&self) -> Option<T> {
        self.result
            .as_ref()
            .and_then(|r| serde_json::from_str(r).ok())
    }
}

/// Input for creating a new job.
#[derive(Debug, Clone)]
pub struct CreateJob {
    pub id: String,
    pub job_type: JobType,
    pub project_id: Option<String>,
    pub total_items: Option<i32>,
    pub payload: Option<serde_json::Value>,
    pub priority: Option<JobPriority>,
    pub max_retries: Option<i32>,
    pub scheduled_at: Option<String>,
}

impl CreateJob {
    /// Create a simple job with just type and ID.
    pub fn new(id: String, job_type: JobType) -> Self {
        Self {
            id,
            job_type,
            project_id: None,
            total_items: None,
            payload: None,
            priority: None,
            max_retries: None,
            scheduled_at: None,
        }
    }

    /// Set the project ID.
    pub fn with_project(mut self, project_id: impl Into<String>) -> Self {
        self.project_id = Some(project_id.into());
        self
    }

    /// Set the payload.
    pub fn with_payload(mut self, payload: serde_json::Value) -> Self {
        self.payload = Some(payload);
        self
    }

    /// Set the priority.
    pub fn with_priority(mut self, priority: JobPriority) -> Self {
        self.priority = Some(priority);
        self
    }

    /// Set max retries.
    pub fn with_max_retries(mut self, max_retries: i32) -> Self {
        self.max_retries = Some(max_retries);
        self
    }

    /// Schedule for later execution.
    pub fn scheduled_at(mut self, at: impl Into<String>) -> Self {
        self.scheduled_at = Some(at.into());
        self
    }

    /// Set total items for progress tracking.
    pub fn with_total_items(mut self, total: i32) -> Self {
        self.total_items = Some(total);
        self
    }
}

/// Job result summary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobResult {
    pub processed: i32,
    pub failed: i32,
    pub duration_ms: i64,
    pub details: Option<serde_json::Value>,
}

// ============================================================================
// Job Log Types
// ============================================================================

/// Log level enumeration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "warn" => Self::Warn,
            "error" => Self::Error,
            _ => Self::Info,
        }
    }
}

/// Job log record from the database.
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct JobLog {
    pub id: i64,
    pub job_id: String,
    pub level: String,
    pub message: String,
    pub metadata: Option<String>, // JSON
    pub created_at: String,
}

impl JobLog {
    /// Get level as enum.
    pub fn level_enum(&self) -> LogLevel {
        LogLevel::from_str(&self.level)
    }

    /// Parse metadata JSON.
    pub fn metadata_json<T: serde::de::DeserializeOwned>(&self) -> Option<T> {
        self.metadata
            .as_ref()
            .and_then(|m| serde_json::from_str(m).ok())
    }
}

/// Input for creating a job log entry.
#[derive(Debug, Clone)]
pub struct CreateJobLog {
    pub job_id: String,
    pub level: LogLevel,
    pub message: String,
    pub metadata: Option<serde_json::Value>,
}

// ============================================================================
// Webhook Delivery Types
// ============================================================================

/// Webhook delivery record from the database.
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct WebhookDelivery {
    pub id: String,
    #[sqlx(rename = "type")]
    pub delivery_type: String,
    pub target_url: String,
    pub payload: String,
    pub status: String,
    pub attempts: i32,
    pub last_attempt_at: Option<String>,
    pub next_attempt_at: Option<String>,
    pub error: Option<String>,
    pub created_at: String,
}

/// Input for creating a webhook delivery.
#[derive(Debug, Clone)]
pub struct CreateWebhookDelivery {
    pub id: String,
    pub delivery_type: String,
    pub target_url: String,
    pub payload: serde_json::Value,
}

/// Job execution record for tracking attempts.
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct JobExecution {
    pub id: i64,
    pub job_id: String,
    pub attempt: i32,
    pub worker_id: String,
    pub started_at: String,
    pub completed_at: Option<String>,
    pub status: String,
    pub error: Option<String>,
    pub duration_ms: Option<i64>,
}

// ============================================================================
// Job Queries
// ============================================================================

/// Create a new job.
pub async fn create_job(pool: &DbPool, input: CreateJob) -> Result<Job> {
    let payload_json = input
        .payload
        .map(|p| serde_json::to_string(&p).unwrap_or_default());
    let priority = input
        .priority
        .map(|p| p.as_i32())
        .unwrap_or(JobPriority::Normal.as_i32());

    sqlx::query_as::<_, Job>(
        r#"
        INSERT INTO jobs (id, type, project_id, total_items, payload, priority, max_retries, scheduled_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?)
        RETURNING *
        "#,
    )
    .bind(&input.id)
    .bind(input.job_type.as_str())
    .bind(&input.project_id)
    .bind(input.total_items)
    .bind(&payload_json)
    .bind(priority)
    .bind(input.max_retries.unwrap_or(3))
    .bind(&input.scheduled_at)
    .fetch_one(pool)
    .await
    .map_err(Error::Database)
}

/// Enqueue a job with builder pattern.
pub async fn enqueue_job(
    pool: &DbPool,
    job_type: JobType,
    payload: Option<serde_json::Value>,
) -> Result<Job> {
    let id = nanoid::nanoid!();
    create_job(
        pool,
        CreateJob::new(id, job_type).with_payload(payload.unwrap_or(serde_json::json!({}))),
    )
    .await
}

/// Get a job by ID.
pub async fn get_job(pool: &DbPool, id: &str) -> Result<Job> {
    sqlx::query_as::<_, Job>("SELECT * FROM jobs WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Job not found: {}", id)))
}

/// Get a job by ID (optional).
pub async fn get_job_optional(pool: &DbPool, id: &str) -> Result<Option<Job>> {
    sqlx::query_as::<_, Job>("SELECT * FROM jobs WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(Error::Database)
}

/// Start a job (set to running) - simple version without locking.
pub async fn start_job(pool: &DbPool, id: &str) -> Result<Job> {
    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'running',
            started_at = datetime('now')
        WHERE id = ?
        RETURNING *
        "#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("Job not found: {}", id)))
}

/// Atomically claim a job for processing.
///
/// Uses SQLite's atomic UPDATE to claim a pending/retry job.
/// Returns None if no jobs available or if claim failed due to race.
pub async fn claim_job(pool: &DbPool, worker_id: &str) -> Result<Option<Job>> {
    // Atomically claim the next available job
    // Jobs are selected by: status (pending/retry), scheduled time, priority, created_at
    let job = sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'running',
            started_at = datetime('now'),
            locked_at = datetime('now'),
            locked_by = ?
        WHERE id = (
            SELECT candidate.id FROM jobs AS candidate
            WHERE candidate.status IN ('pending', 'retry')
            AND (candidate.scheduled_at IS NULL OR datetime(candidate.scheduled_at) <= datetime('now'))
            AND NOT EXISTS (
                SELECT 1 FROM project_runtime_state AS runtime
                WHERE runtime.project_id = candidate.project_id
                  AND runtime.paused_at IS NOT NULL
                  AND (runtime.paused_until IS NULL
                       OR julianday(runtime.paused_until) > julianday('now'))
            )
            AND NOT (
                candidate.type = 'analyze_pull_request'
                AND EXISTS (
                    SELECT 1 FROM jobs AS active_pr
                    WHERE active_pr.project_id = candidate.project_id
                      AND active_pr.type = 'analyze_pull_request'
                      AND active_pr.status = 'running'
                      AND json_extract(active_pr.payload, '$.pr_number')
                          = json_extract(candidate.payload, '$.pr_number')
                )
            )
            AND NOT (
                candidate.project_id IS NOT NULL
                AND candidate.type IN ('index_repo', 'reindex_repo', 'sync_commits')
                AND EXISTS (
                    SELECT 1 FROM jobs AS active_clone
                    WHERE active_clone.project_id = candidate.project_id
                      AND active_clone.type IN ('index_repo', 'reindex_repo', 'sync_commits')
                      AND active_clone.status = 'running'
                )
            )
            ORDER BY candidate.priority DESC, candidate.created_at ASC
            LIMIT 1
        )
        AND status IN ('pending', 'retry')
        AND NOT EXISTS (
            SELECT 1 FROM project_runtime_state AS runtime
            WHERE runtime.project_id = jobs.project_id
              AND runtime.paused_at IS NOT NULL
              AND (runtime.paused_until IS NULL
                   OR julianday(runtime.paused_until) > julianday('now'))
        )
        AND NOT (
            jobs.type = 'analyze_pull_request'
            AND EXISTS (
                SELECT 1 FROM jobs AS active_pr
                WHERE active_pr.project_id = jobs.project_id
                  AND active_pr.type = 'analyze_pull_request'
                  AND active_pr.status = 'running'
                  AND json_extract(active_pr.payload, '$.pr_number')
                      = json_extract(jobs.payload, '$.pr_number')
            )
        )
        AND NOT (
            jobs.project_id IS NOT NULL
            AND jobs.type IN ('index_repo', 'reindex_repo', 'sync_commits')
            AND EXISTS (
                SELECT 1 FROM jobs AS active_clone
                WHERE active_clone.project_id = jobs.project_id
                  AND active_clone.type IN ('index_repo', 'reindex_repo', 'sync_commits')
                  AND active_clone.status = 'running'
            )
        )
        RETURNING *
        "#,
    )
    .bind(worker_id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Database)?;

    Ok(job)
}

/// Atomically claim the next available non-indexing job.
///
/// Same as `claim_job` but excludes memory-heavy indexing job types
/// (index_repo, reindex_repo). Used when the indexing slot is full
/// to keep processing lightweight jobs without blocking.
pub async fn claim_non_indexing_job(pool: &DbPool, worker_id: &str) -> Result<Option<Job>> {
    let job = sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'running',
            started_at = datetime('now'),
            locked_at = datetime('now'),
            locked_by = ?
        WHERE id = (
            SELECT candidate.id FROM jobs AS candidate
            WHERE candidate.status IN ('pending', 'retry')
            AND candidate.type NOT IN ('index_repo', 'reindex_repo')
            AND (candidate.scheduled_at IS NULL OR datetime(candidate.scheduled_at) <= datetime('now'))
            AND NOT EXISTS (
                SELECT 1 FROM project_runtime_state AS runtime
                WHERE runtime.project_id = candidate.project_id
                  AND runtime.paused_at IS NOT NULL
                  AND (runtime.paused_until IS NULL
                       OR julianday(runtime.paused_until) > julianday('now'))
            )
            AND NOT (
                candidate.type = 'analyze_pull_request'
                AND EXISTS (
                    SELECT 1 FROM jobs AS active_pr
                    WHERE active_pr.project_id = candidate.project_id
                      AND active_pr.type = 'analyze_pull_request'
                      AND active_pr.status = 'running'
                      AND json_extract(active_pr.payload, '$.pr_number')
                          = json_extract(candidate.payload, '$.pr_number')
                )
            )
            AND NOT (
                candidate.project_id IS NOT NULL
                AND candidate.type IN ('index_repo', 'reindex_repo', 'sync_commits')
                AND EXISTS (
                    SELECT 1 FROM jobs AS active_clone
                    WHERE active_clone.project_id = candidate.project_id
                      AND active_clone.type IN ('index_repo', 'reindex_repo', 'sync_commits')
                      AND active_clone.status = 'running'
                )
            )
            ORDER BY candidate.priority DESC, candidate.created_at ASC
            LIMIT 1
        )
        AND status IN ('pending', 'retry')
        AND NOT EXISTS (
            SELECT 1 FROM project_runtime_state AS runtime
            WHERE runtime.project_id = jobs.project_id
              AND runtime.paused_at IS NOT NULL
              AND (runtime.paused_until IS NULL
                   OR julianday(runtime.paused_until) > julianday('now'))
        )
        AND NOT (
            jobs.type = 'analyze_pull_request'
            AND EXISTS (
                SELECT 1 FROM jobs AS active_pr
                WHERE active_pr.project_id = jobs.project_id
                  AND active_pr.type = 'analyze_pull_request'
                  AND active_pr.status = 'running'
                  AND json_extract(active_pr.payload, '$.pr_number')
                      = json_extract(jobs.payload, '$.pr_number')
            )
        )
        AND NOT (
            jobs.project_id IS NOT NULL
            AND jobs.type IN ('index_repo', 'reindex_repo', 'sync_commits')
            AND EXISTS (
                SELECT 1 FROM jobs AS active_clone
                WHERE active_clone.project_id = jobs.project_id
                  AND active_clone.type IN ('index_repo', 'reindex_repo', 'sync_commits')
                  AND active_clone.status = 'running'
            )
        )
        RETURNING *
        "#,
    )
    .bind(worker_id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Database)?;

    Ok(job)
}

/// Atomically claim a specific job by ID.
pub async fn claim_job_by_id(pool: &DbPool, job_id: &str, worker_id: &str) -> Result<Option<Job>> {
    let job = sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'running',
            started_at = datetime('now'),
            locked_at = datetime('now'),
            locked_by = ?
        WHERE id = ?
        AND status IN ('pending', 'retry')
        AND NOT EXISTS (
            SELECT 1 FROM project_runtime_state AS runtime
            WHERE runtime.project_id = jobs.project_id
              AND runtime.paused_at IS NOT NULL
              AND (runtime.paused_until IS NULL
                   OR julianday(runtime.paused_until) > julianday('now'))
        )
        RETURNING *
        "#,
    )
    .bind(worker_id)
    .bind(job_id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Database)?;

    Ok(job)
}

/// Release a job lock without completing it (e.g., on worker shutdown).
pub async fn release_job(pool: &DbPool, job_id: &str) -> Result<Job> {
    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'pending',
            locked_at = NULL,
            locked_by = NULL
        WHERE id = ?
        AND status = 'running'
        RETURNING *
        "#,
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("Job not found or not running: {}", job_id)))
}

/// Return an owned attempt to the queue without changing its job identity.
pub async fn yield_job_owned(pool: &DbPool, job_id: &str, worker_id: &str) -> Result<Option<Job>> {
    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'pending', locked_at = NULL, locked_by = NULL,
            scheduled_at = NULL
        WHERE id = ? AND status = 'running' AND locked_by = ?
        RETURNING *
        "#,
    )
    .bind(job_id)
    .bind(worker_id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Database)
}

/// Return every attempt this worker owns to the queue, for a graceful
/// shutdown (issue #49). The jobs become pending again with their
/// identity, progress and retry count intact, so the next worker resumes
/// them instead of treating the stop as a failed attempt. Returns the ids
/// yielded.
pub async fn yield_all_jobs_owned_by(pool: &DbPool, worker_id: &str) -> Result<Vec<String>> {
    let ids: Vec<String> = sqlx::query_scalar(
        r#"
        UPDATE jobs SET
            status = 'pending', locked_at = NULL, locked_by = NULL,
            scheduled_at = NULL
        WHERE status = 'running' AND locked_by = ?
        RETURNING id
        "#,
    )
    .bind(worker_id)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)?;
    Ok(ids)
}

/// Schedule a job for retry with exponential backoff.
pub async fn retry_job(pool: &DbPool, job_id: &str, error: &str) -> Result<Option<Job>> {
    // First, get the job to check retry count
    let job = get_job(pool, job_id).await?;

    let retry_count = job.retry_count.unwrap_or(0);
    let max_retries = job.max_retries.unwrap_or(3);

    if retry_count >= max_retries {
        // Max retries exceeded, mark as failed
        fail_job(pool, job_id, error).await?;
        return Ok(None);
    }

    // Calculate exponential backoff delay
    let delay_secs =
        (BASE_RETRY_DELAY_SECS * 2_i64.pow(retry_count as u32)).min(MAX_RETRY_DELAY_SECS);

    let job = sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'retry',
            retry_count = COALESCE(retry_count, 0) + 1,
            last_error = ?,
            scheduled_at = datetime('now', '+' || ? || ' seconds'),
            locked_at = NULL,
            locked_by = NULL
        WHERE id = ?
        RETURNING *
        "#,
    )
    .bind(error)
    .bind(delay_secs)
    .bind(job_id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Database)?;

    Ok(job)
}

/// Retry a job only while it is still owned by the calling worker.
///
/// This compare-and-set prevents a late worker result from reviving a job that
/// was cancelled or paused at a safe boundary.
pub async fn retry_job_owned(
    pool: &DbPool,
    job_id: &str,
    worker_id: &str,
    error: &str,
) -> Result<Option<Job>> {
    let Some(job) = get_job_optional(pool, job_id).await? else {
        return Ok(None);
    };
    if job.status != "running" || job.locked_by.as_deref() != Some(worker_id) {
        return Ok(None);
    }

    let retry_count = job.retry_count.unwrap_or(0);
    let max_retries = job.max_retries.unwrap_or(3);
    if retry_count >= max_retries {
        return sqlx::query_as::<_, Job>(
            r#"
            UPDATE jobs SET
                status = 'failed', completed_at = datetime('now'),
                locked_at = NULL, locked_by = NULL, scheduled_at = NULL,
                error = ?, last_error = ?, blocked_reason = NULL
            WHERE id = ? AND status = 'running' AND locked_by = ?
            RETURNING *
            "#,
        )
        .bind(error)
        .bind(error)
        .bind(job_id)
        .bind(worker_id)
        .fetch_optional(pool)
        .await
        .map_err(Error::Database);
    }

    let delay_secs =
        (BASE_RETRY_DELAY_SECS * 2_i64.pow(retry_count as u32)).min(MAX_RETRY_DELAY_SECS);
    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'retry', retry_count = COALESCE(retry_count, 0) + 1,
            last_error = ?, blocked_reason = NULL,
            scheduled_at = datetime('now', '+' || ? || ' seconds'),
            locked_at = NULL, locked_by = NULL
        WHERE id = ? AND status = 'running' AND locked_by = ?
        RETURNING *
        "#,
    )
    .bind(error)
    .bind(delay_secs)
    .bind(job_id)
    .bind(worker_id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Database)
}

/// Result of recovering orphaned running jobs during server startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResetRunningJobsResult {
    pub retried: u64,
    pub failed: u64,
}

impl ResetRunningJobsResult {
    pub fn total(self) -> u64 {
        self.retried + self.failed
    }
}

/// Recover all running jobs on server startup.
///
/// When the server restarts, any jobs left in 'running' status are orphaned
/// because the worker that claimed them no longer exists. This must be called
/// before the job worker starts polling to prevent jobs getting stuck as
/// 'running' indefinitely.
///
/// Jobs with retry attempts remaining use exponential backoff. Exhausted jobs
/// are failed immediately so an OOM-causing job cannot restart forever.
pub async fn reset_running_jobs(pool: &DbPool) -> Result<ResetRunningJobsResult> {
    let mut transaction = pool.begin().await?;

    let failed = sqlx::query(
        r#"
        UPDATE jobs SET
            status = 'failed',
            completed_at = datetime('now'),
            locked_at = NULL,
            locked_by = NULL,
            scheduled_at = NULL,
            error = 'Server restarted after job exhausted its retry limit',
            last_error = 'Server restarted after job exhausted its retry limit'
        WHERE status = 'running'
        AND COALESCE(retry_count, 0) >= COALESCE(max_retries, 3)
        "#,
    )
    .execute(&mut *transaction)
    .await?
    .rows_affected();

    let retried = sqlx::query(
        r#"
        UPDATE jobs SET
            status = 'retry',
            retry_count = COALESCE(retry_count, 0) + 1,
            locked_at = NULL,
            locked_by = NULL,
            last_error = 'Server restarted - job reset with backoff',
            scheduled_at = datetime('now', '+' || MIN(? * (1 << COALESCE(retry_count, 0)), ?) || ' seconds')
        WHERE status = 'running'
        "#,
    )
    .bind(BASE_RETRY_DELAY_SECS)
    .bind(MAX_RETRY_DELAY_SECS)
    .execute(&mut *transaction)
    .await?
    .rows_affected();

    transaction.commit().await?;

    Ok(ResetRunningJobsResult { retried, failed })
}

/// Recover stale jobs that have been locked too long.
/// Returns number of jobs recovered.
pub async fn recover_stale_jobs(pool: &DbPool, timeout_secs: Option<i64>) -> Result<u64> {
    let timeout = timeout_secs.unwrap_or(LOCK_TIMEOUT_SECS);

    let result = sqlx::query(
        r#"
        UPDATE jobs SET
            status = 'retry',
            locked_at = NULL,
            locked_by = NULL,
            last_error = 'Worker timeout - job recovered'
        WHERE status = 'running'
        AND locked_at IS NOT NULL
        AND datetime(locked_at, '+' || ? || ' seconds') < datetime('now')
        "#,
    )
    .bind(timeout)
    .execute(pool)
    .await?;

    Ok(result.rows_affected())
}

/// Refresh the lock on a job (heartbeat).
pub async fn heartbeat_job(pool: &DbPool, job_id: &str, worker_id: &str) -> Result<bool> {
    let result = sqlx::query(
        r#"
        UPDATE jobs SET locked_at = datetime('now')
        WHERE id = ? AND locked_by = ? AND status = 'running'
        "#,
    )
    .bind(job_id)
    .bind(worker_id)
    .execute(pool)
    .await?;

    Ok(result.rows_affected() > 0)
}

/// Update job progress.
///
/// `processed_items` is a monotonic high-water mark (async reporters can
/// land out of order), capped at `total_items` when a total is known — a
/// count kept from an earlier attempt of the job must not push progress
/// past 100% (#32).
pub async fn update_job_progress(
    pool: &DbPool,
    id: &str,
    processed: i32,
    failed: i32,
) -> Result<Job> {
    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            processed_items = CASE
                WHEN total_items IS NOT NULL THEN MIN(MAX(processed_items, ?1), total_items)
                ELSE MAX(processed_items, ?1)
            END,
            failed_items = MAX(failed_items, ?2)
        WHERE id = ?3
        RETURNING *
        "#,
    )
    .bind(processed)
    .bind(failed)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("Job not found: {}", id)))
}

/// Update job progress including the total item count.
///
/// Used by full-reindex jobs, which previously reported nothing until
/// completion and read as stalled in the UI. `processed_items` stays a
/// monotonic high-water mark but is capped at the (also monotonic) total,
/// so a higher count kept from an earlier attempt of the job self-corrects
/// once the walk total is known instead of sticking above 100% (#32).
pub async fn update_job_progress_with_total(
    pool: &DbPool,
    id: &str,
    processed: i32,
    failed: i32,
    total: i32,
) -> Result<Job> {
    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            processed_items = MIN(MAX(processed_items, ?1), MAX(COALESCE(total_items, 0), ?3)),
            failed_items = MAX(failed_items, ?2),
            total_items = MAX(COALESCE(total_items, 0), ?3)
        WHERE id = ?4
        RETURNING *
        "#,
    )
    .bind(processed)
    .bind(failed)
    .bind(total)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("Job not found: {}", id)))
}

/// Increment job progress.
pub async fn increment_job_progress(
    pool: &DbPool,
    id: &str,
    processed_delta: i32,
    failed_delta: i32,
) -> Result<Job> {
    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            processed_items = processed_items + ?,
            failed_items = failed_items + ?
        WHERE id = ?
        RETURNING *
        "#,
    )
    .bind(processed_delta)
    .bind(failed_delta)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("Job not found: {}", id)))
}

/// Update job metadata/result field mid-execution.
pub async fn update_job_metadata(
    pool: &DbPool,
    id: &str,
    metadata: &serde_json::Value,
) -> Result<Job> {
    let metadata_json = serde_json::to_string(metadata).unwrap_or_default();

    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            result = ?
        WHERE id = ?
        RETURNING *
        "#,
    )
    .bind(&metadata_json)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("Job not found: {}", id)))
}

/// Complete a job successfully.
pub async fn complete_job(pool: &DbPool, id: &str, result: Option<&JobResult>) -> Result<Job> {
    let result_json = result.map(|r| serde_json::to_string(r).unwrap_or_default());

    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'completed',
            completed_at = datetime('now'),
            locked_at = NULL,
            locked_by = NULL,
            result = ?
        WHERE id = ?
        RETURNING *
        "#,
    )
    .bind(&result_json)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("Job not found: {}", id)))
}

/// Complete a job only if the caller still owns its running attempt.
pub async fn complete_job_owned(
    pool: &DbPool,
    id: &str,
    worker_id: &str,
    result: Option<&JobResult>,
) -> Result<Option<Job>> {
    let result_json = result.map(|value| serde_json::to_string(value).unwrap_or_default());
    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'completed', completed_at = datetime('now'),
            locked_at = NULL, locked_by = NULL, result = ?, blocked_reason = NULL
        WHERE id = ? AND status = 'running' AND locked_by = ?
        RETURNING *
        "#,
    )
    .bind(result_json)
    .bind(id)
    .bind(worker_id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Database)
}

/// Fail a job permanently (no more retries).
pub async fn fail_job(pool: &DbPool, id: &str, error: &str) -> Result<Job> {
    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'failed',
            completed_at = datetime('now'),
            locked_at = NULL,
            locked_by = NULL,
            error = ?
        WHERE id = ?
        RETURNING *
        "#,
    )
    .bind(error)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("Job not found: {}", id)))
}

/// Cancel a job (pending, running, retry, or paused).
/// Running jobs are cancelled cooperatively — the worker checks `is_job_cancelled`.
pub async fn cancel_job(pool: &DbPool, id: &str) -> Result<Job> {
    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'cancelled',
            completed_at = datetime('now'),
            locked_at = NULL,
            locked_by = NULL
        WHERE id = ?
        AND status IN ('pending', 'running', 'retry', 'paused')
        RETURNING *
        "#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("Job not found or not cancellable: {}", id)))
}

/// Check whether a job has been cancelled (cooperative cancellation).
/// Running jobs call this periodically to know when to stop.
pub async fn is_job_cancelled(pool: &DbPool, job_id: &str) -> Result<bool> {
    let result: Option<(String,)> = sqlx::query_as("SELECT status FROM jobs WHERE id = ?")
        .bind(job_id)
        .fetch_optional(pool)
        .await
        .map_err(Error::Database)?;

    Ok(result.map(|(s,)| s == "cancelled").unwrap_or(false))
}

/// Cancel all pending/running/retry jobs for a project.
///
/// `reason` is recorded as `last_error` on each cancelled job (e.g.
/// "Project deleted" or "Project relocated") so job history explains why.
/// Returns the number of jobs cancelled.
/// Running jobs are marked as cancelled but may still be executing until they check status.
pub async fn cancel_project_jobs(pool: &DbPool, project_id: &str, reason: &str) -> Result<u64> {
    let result = sqlx::query(
        r#"
        UPDATE jobs SET
            status = 'cancelled',
            completed_at = datetime('now'),
            locked_at = NULL,
            locked_by = NULL,
            last_error = ?
        WHERE project_id = ?
        AND status IN ('pending', 'running', 'retry', 'paused')
        "#,
    )
    .bind(reason)
    .bind(project_id)
    .execute(pool)
    .await?;

    Ok(result.rows_affected())
}

/// Delete all jobs for a project (including completed/failed).
///
/// Returns the number of jobs deleted.
pub async fn delete_project_jobs(pool: &DbPool, project_id: &str) -> Result<u64> {
    let result = sqlx::query("DELETE FROM jobs WHERE project_id = ?")
        .bind(project_id)
        .execute(pool)
        .await?;

    Ok(result.rows_affected())
}

/// Pause a job (waiting for external resources like LLM/embedding providers).
pub async fn pause_job(pool: &DbPool, id: &str, reason: &str) -> Result<Job> {
    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'paused',
            last_error = ?,
            blocked_reason = ?,
            locked_at = NULL,
            locked_by = NULL
        WHERE id = ?
        AND status = 'running'
        RETURNING *
        "#,
    )
    .bind(reason)
    .bind(JOB_BLOCKED_PROVIDER_UNAVAILABLE)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("Job not found or not running: {}", id)))
}

/// Pause a provider-blocked job only while the caller owns its running attempt.
pub async fn pause_job_owned(
    pool: &DbPool,
    id: &str,
    worker_id: &str,
    reason: &str,
) -> Result<Option<Job>> {
    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'paused', last_error = ?, blocked_reason = ?,
            locked_at = NULL, locked_by = NULL
        WHERE id = ? AND status = 'running' AND locked_by = ?
        RETURNING *
        "#,
    )
    .bind(reason)
    .bind(JOB_BLOCKED_PROVIDER_UNAVAILABLE)
    .bind(id)
    .bind(worker_id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Database)
}

/// Yield an owned running job because its project is effectively paused.
///
/// The pause predicate is checked in the same statement as the transition, so
/// a timed or explicit resume racing this boundary lets the worker continue.
pub async fn pause_job_for_project(
    pool: &DbPool,
    id: &str,
    worker_id: &str,
) -> Result<Option<Job>> {
    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'paused', last_error = 'Indexing paused by project',
            blocked_reason = ?, locked_at = NULL, locked_by = NULL
        WHERE id = ? AND status = 'running' AND locked_by = ?
          AND EXISTS (
              SELECT 1 FROM project_runtime_state AS runtime
              WHERE runtime.project_id = jobs.project_id
                AND runtime.paused_at IS NOT NULL
                AND (runtime.paused_until IS NULL
                     OR julianday(runtime.paused_until) > julianday('now'))
          )
        RETURNING *
        "#,
    )
    .bind(JOB_BLOCKED_PROJECT_PAUSED)
    .bind(id)
    .bind(worker_id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Database)
}

/// The LLM providers named by projects whose jobs wait for a provider. Jobs on
/// the server's default providers aren't listed.
pub async fn list_paused_job_llm_providers(pool: &DbPool) -> Result<Vec<String>> {
    sqlx::query_scalar(
        r#"
        SELECT DISTINCT projects.llm_provider_id
        FROM jobs JOIN projects ON projects.id = jobs.project_id
        WHERE jobs.status = 'paused' AND jobs.blocked_reason = ?
          AND projects.llm_provider_id IS NOT NULL
        "#,
    )
    .bind(JOB_BLOCKED_PROVIDER_UNAVAILABLE)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// Resume the provider-paused jobs of the projects on one LLM provider, once
/// it answers. `None` is the server's default providers, which also covers
/// jobs without a project. Returns the number of jobs resumed.
///
/// A provider-paused job whose project is paused now is not resumed: it
/// is handed to the project pause instead (blocked as `project_paused`),
/// so it reads as paused by its project and only the project's resume
/// brings it back. Without this a job paused by a rate limit went back to
/// `pending` on provider recovery while its owner had paused the project
/// to stop spend.
pub async fn resume_paused_jobs(pool: &DbPool, llm_provider_id: Option<&str>) -> Result<u64> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"
        UPDATE jobs SET
            last_error = 'Indexing paused by project',
            blocked_reason = ?
        WHERE status = 'paused' AND blocked_reason = ?
          AND EXISTS (
              SELECT 1 FROM project_runtime_state AS runtime
              WHERE runtime.project_id = jobs.project_id
                AND runtime.paused_at IS NOT NULL
                AND (runtime.paused_until IS NULL
                     OR julianday(runtime.paused_until) > julianday('now'))
          )
        "#,
    )
    .bind(JOB_BLOCKED_PROJECT_PAUSED)
    .bind(JOB_BLOCKED_PROVIDER_UNAVAILABLE)
    .execute(&mut *tx)
    .await?;
    let result = sqlx::query(
        r#"
        UPDATE jobs SET
            status = 'pending',
            last_error = NULL,
            blocked_reason = NULL
        WHERE status = 'paused' AND blocked_reason = ?
          AND (SELECT llm_provider_id FROM projects
               WHERE projects.id = jobs.project_id) IS ?
        "#,
    )
    .bind(JOB_BLOCKED_PROVIDER_UNAVAILABLE)
    .bind(llm_provider_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(result.rows_affected())
}

/// Resume at most one provider-paused job on one LLM provider (canary mode).
///
/// Used when the 1-token LLM probe passes while real completions fail: waking
/// one job per recovery tick caps spend until a real completion succeeds,
/// instead of returning every paused job to `pending` every 30 s. Mirrors
/// [`resume_paused_jobs`]'s project-pause handoff first.
pub async fn resume_one_paused_job(pool: &DbPool, llm_provider_id: Option<&str>) -> Result<u64> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"
        UPDATE jobs SET
            last_error = 'Indexing paused by project',
            blocked_reason = ?
        WHERE status = 'paused' AND blocked_reason = ?
          AND EXISTS (
              SELECT 1 FROM project_runtime_state AS runtime
              WHERE runtime.project_id = jobs.project_id
                AND runtime.paused_at IS NOT NULL
                AND (runtime.paused_until IS NULL
                     OR julianday(runtime.paused_until) > julianday('now'))
          )
        "#,
    )
    .bind(JOB_BLOCKED_PROJECT_PAUSED)
    .bind(JOB_BLOCKED_PROVIDER_UNAVAILABLE)
    .execute(&mut *tx)
    .await?;
    let result = sqlx::query(
        r#"
        UPDATE jobs SET
            status = 'pending',
            last_error = NULL,
            blocked_reason = NULL
        WHERE id = (
            SELECT id FROM jobs
            WHERE status = 'paused' AND blocked_reason = ?
              AND (SELECT llm_provider_id FROM projects
                   WHERE projects.id = jobs.project_id) IS ?
            ORDER BY priority DESC, started_at ASC, created_at ASC, id ASC
            LIMIT 1
        )
        "#,
    )
    .bind(JOB_BLOCKED_PROVIDER_UNAVAILABLE)
    .bind(llm_provider_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(result.rows_affected())
}

/// Resume paused embedding-only jobs (`heal_embeddings`, `sync_commits`) when
/// embeddings are healthy even though no LLM provider is available.
///
/// Mirrors [`resume_paused_jobs`]: a job whose project is paused is handed to
/// `project_paused` instead of returning to `pending`.
pub async fn resume_paused_embedding_only_jobs(pool: &DbPool) -> Result<u64> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"
        UPDATE jobs SET
            last_error = 'Indexing paused by project',
            blocked_reason = ?
        WHERE status = 'paused'
          AND blocked_reason = ?
          AND type IN ('heal_embeddings', 'sync_commits')
          AND EXISTS (
              SELECT 1 FROM project_runtime_state AS runtime
              WHERE runtime.project_id = jobs.project_id
                AND runtime.paused_at IS NOT NULL
                AND (runtime.paused_until IS NULL
                     OR julianday(runtime.paused_until) > julianday('now'))
          )
        "#,
    )
    .bind(JOB_BLOCKED_PROJECT_PAUSED)
    .bind(JOB_BLOCKED_PROVIDER_UNAVAILABLE)
    .execute(&mut *tx)
    .await?;
    let result = sqlx::query(
        r#"
        UPDATE jobs SET
            status = 'pending',
            last_error = NULL,
            blocked_reason = NULL
        WHERE status = 'paused'
          AND blocked_reason = ?
          AND type IN ('heal_embeddings', 'sync_commits')
        "#,
    )
    .bind(JOB_BLOCKED_PROVIDER_UNAVAILABLE)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(result.rows_affected())
}

/// Resume a specific paused job by ID.
pub async fn resume_job(pool: &DbPool, id: &str) -> Result<Job> {
    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'pending',
            last_error = NULL,
            blocked_reason = NULL
        WHERE id = ?
        AND status = 'paused' AND blocked_reason = ?
        AND NOT EXISTS (
            SELECT 1 FROM project_runtime_state AS runtime
            WHERE runtime.project_id = jobs.project_id
              AND runtime.paused_at IS NOT NULL
              AND (runtime.paused_until IS NULL
                   OR julianday(runtime.paused_until) > julianday('now'))
        )
        RETURNING *
        "#,
    )
    .bind(id)
    .bind(JOB_BLOCKED_PROVIDER_UNAVAILABLE)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("Job not found or not paused: {}", id)))
}

/// List all paused jobs.
pub async fn list_paused_jobs(pool: &DbPool) -> Result<Vec<Job>> {
    sqlx::query_as::<_, Job>(
        r#"
        SELECT * FROM jobs
        WHERE status = 'paused'
        ORDER BY priority DESC, created_at ASC
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// Count paused jobs.
pub async fn count_paused_jobs(pool: &DbPool) -> Result<i64> {
    let result: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE status = 'paused'")
        .fetch_one(pool)
        .await
        .map_err(Error::Database)?;

    Ok(result.0)
}

// ============================================================================
// Job Execution Tracking
// ============================================================================

/// Record a job execution attempt.
pub async fn create_job_execution(
    pool: &DbPool,
    job_id: &str,
    attempt: i32,
    worker_id: &str,
) -> Result<JobExecution> {
    sqlx::query_as::<_, JobExecution>(
        r#"
        INSERT INTO job_executions (job_id, attempt, worker_id, status)
        VALUES (?, ?, ?, 'running')
        RETURNING *
        "#,
    )
    .bind(job_id)
    .bind(attempt)
    .bind(worker_id)
    .fetch_one(pool)
    .await
    .map_err(Error::Database)
}

/// Complete a job execution record.
pub async fn complete_job_execution(
    pool: &DbPool,
    execution_id: i64,
    status: &str,
    error: Option<&str>,
    duration_ms: i64,
) -> Result<JobExecution> {
    sqlx::query_as::<_, JobExecution>(
        r#"
        UPDATE job_executions SET
            completed_at = datetime('now'),
            status = ?,
            error = ?,
            duration_ms = ?
        WHERE id = ?
        RETURNING *
        "#,
    )
    .bind(status)
    .bind(error)
    .bind(duration_ms)
    .bind(execution_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("Execution not found: {}", execution_id)))
}

/// List executions for a job.
pub async fn list_job_executions(pool: &DbPool, job_id: &str) -> Result<Vec<JobExecution>> {
    sqlx::query_as::<_, JobExecution>(
        r#"
        SELECT * FROM job_executions
        WHERE job_id = ?
        ORDER BY attempt ASC
        "#,
    )
    .bind(job_id)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// Delete a job.
pub async fn delete_job(pool: &DbPool, id: &str) -> Result<()> {
    let result = sqlx::query("DELETE FROM jobs WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;

    if result.rows_affected() == 0 {
        return Err(Error::NotFound(format!("Job not found: {}", id)));
    }

    Ok(())
}

/// List jobs with optional filters.
pub async fn list_jobs(
    pool: &DbPool,
    statuses: &[JobStatus],
    job_type: Option<JobType>,
    project_id: Option<&str>,
    allowed_project_ids: Option<&[String]>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Job>> {
    let mut conditions = Vec::new();
    let mut bindings: Vec<String> = Vec::new();

    if !statuses.is_empty() {
        let placeholders: Vec<&str> = statuses.iter().map(|_| "?").collect();
        conditions.push(format!("status IN ({})", placeholders.join(", ")));
        for s in statuses {
            bindings.push(s.as_str().to_string());
        }
    }

    if let Some(t) = job_type {
        conditions.push("type = ?".to_string());
        bindings.push(t.as_str().to_string());
    }

    if let Some(pid) = project_id {
        conditions.push("project_id = ?".to_string());
        bindings.push(pid.to_string());
    }

    if let Some(ids) = allowed_project_ids {
        if ids.is_empty() {
            conditions.push("1=0".to_string());
        } else {
            let placeholders = vec!["?"; ids.len()].join(", ");
            conditions.push(format!("project_id IN ({})", placeholders));
            bindings.extend(ids.iter().cloned());
        }
    }

    let where_clause = if conditions.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conditions.join(" AND "))
    };

    let query = format!(
        r#"
        SELECT * FROM jobs
        {}
        ORDER BY created_at DESC
        LIMIT ? OFFSET ?
        "#,
        where_clause
    );

    let mut q = sqlx::query_as::<_, Job>(&query);
    for binding in &bindings {
        q = q.bind(binding);
    }
    q = q.bind(limit).bind(offset);

    q.fetch_all(pool).await.map_err(Error::Database)
}

/// List jobs by status.
/// Uses idx_jobs_status index.
pub async fn list_jobs_by_status(pool: &DbPool, status: JobStatus) -> Result<Vec<Job>> {
    sqlx::query_as::<_, Job>(
        r#"
        SELECT * FROM jobs
        WHERE status = ?
        ORDER BY created_at ASC
        "#,
    )
    .bind(status.as_str())
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// List pending/retry jobs ready for processing.
pub async fn list_pending_jobs(pool: &DbPool, limit: i64) -> Result<Vec<Job>> {
    sqlx::query_as::<_, Job>(
        r#"
        SELECT * FROM jobs
        WHERE status IN ('pending', 'retry')
        AND (scheduled_at IS NULL OR datetime(scheduled_at) <= datetime('now'))
        ORDER BY priority DESC, created_at ASC
        LIMIT ?
        "#,
    )
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// Get queue depth (number of pending/retry jobs).
pub async fn get_queue_depth(pool: &DbPool) -> Result<i64> {
    let (count,): (i64,) = sqlx::query_as(
        r#"
        SELECT COUNT(*) FROM jobs
        WHERE status IN ('pending', 'retry')
        AND (scheduled_at IS NULL OR datetime(scheduled_at) <= datetime('now'))
        "#,
    )
    .fetch_one(pool)
    .await?;
    Ok(count)
}

/// Get queue statistics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueStats {
    pub pending: i64,
    pub running: i64,
    pub retry: i64,
    pub completed_24h: i64,
    pub failed_24h: i64,
}

pub async fn get_queue_stats(pool: &DbPool) -> Result<QueueStats> {
    let (pending,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE status = 'pending'")
        .fetch_one(pool)
        .await?;

    let (running,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE status = 'running'")
        .fetch_one(pool)
        .await?;

    let (retry,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE status = 'retry'")
        .fetch_one(pool)
        .await?;

    let (completed_24h,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM jobs WHERE status = 'completed' AND completed_at >= datetime('now', '-1 day')",
    )
    .fetch_one(pool)
    .await?;

    let (failed_24h,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM jobs WHERE status = 'failed' AND completed_at >= datetime('now', '-1 day')",
    )
    .fetch_one(pool)
    .await?;

    Ok(QueueStats {
        pending,
        running,
        retry,
        completed_24h,
        failed_24h,
    })
}

/// List jobs for a project.
/// Uses idx_jobs_project index.
pub async fn list_project_jobs(
    pool: &DbPool,
    project_id: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<Job>> {
    sqlx::query_as::<_, Job>(
        r#"
        SELECT * FROM jobs
        WHERE project_id = ?
        ORDER BY created_at DESC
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

/// Get running job for project (to prevent duplicate indexing).
pub async fn get_running_project_job(
    pool: &DbPool,
    project_id: &str,
    job_type: JobType,
) -> Result<Option<Job>> {
    sqlx::query_as::<_, Job>(
        r#"
        SELECT * FROM jobs
        WHERE project_id = ? AND type = ? AND status = 'running'
        "#,
    )
    .bind(project_id)
    .bind(job_type.as_str())
    .fetch_optional(pool)
    .await
    .map_err(Error::Database)
}

/// Get an active (non-terminal) job for a project of a given type.
///
/// Returns the most recently created job with status pending, running, retry,
/// or paused. Used to deduplicate job creation -- if an active job already
/// exists for this project + type, callers can skip creating another.
pub async fn get_active_project_job(
    pool: &DbPool,
    project_id: &str,
    job_type: JobType,
) -> Result<Option<Job>> {
    sqlx::query_as::<_, Job>(
        r#"
        SELECT * FROM jobs
        WHERE project_id = ? AND type = ? AND status IN ('pending', 'running', 'retry', 'paused')
        ORDER BY created_at DESC
        LIMIT 1
        "#,
    )
    .bind(project_id)
    .bind(job_type.as_str())
    .fetch_optional(pool)
    .await
    .map_err(Error::Database)
}

/// Result of attempting to create a deduplicated project job.
#[derive(Debug)]
pub enum EnqueueResult {
    /// A new job was created.
    Created(Job),
    /// An existing active job was found; no new job created.
    AlreadyQueued(Job),
}

impl EnqueueResult {
    /// Get the job regardless of whether it was newly created or already queued.
    pub fn job(&self) -> &Job {
        match self {
            Self::Created(j) | Self::AlreadyQueued(j) => j,
        }
    }

    /// True if a new job was created.
    pub fn is_created(&self) -> bool {
        matches!(self, Self::Created(_))
    }

    /// Consume self and return the inner Job.
    pub fn into_job(self) -> Job {
        match self {
            Self::Created(j) | Self::AlreadyQueued(j) => j,
        }
    }
}

/// Latest job of one type for a project, any status.
pub async fn get_latest_project_job_of_type(
    pool: &DbPool,
    project_id: &str,
    job_type: JobType,
) -> Result<Option<Job>> {
    sqlx::query_as::<_, Job>(
        "SELECT * FROM jobs WHERE project_id = ? AND type = ? ORDER BY created_at DESC LIMIT 1",
    )
    .bind(project_id)
    .bind(job_type.as_str())
    .fetch_optional(pool)
    .await
    .map_err(Error::Database)
}

/// Recent jobs of one type for a project, newest first, any status.
///
/// Serves the heal history in the index health report (issue #44): the
/// latest job alone cannot show a repeated pattern of repairs.
pub async fn list_project_jobs_of_type(
    pool: &DbPool,
    project_id: &str,
    job_type: JobType,
    limit: i64,
) -> Result<Vec<Job>> {
    sqlx::query_as::<_, Job>(
        "SELECT * FROM jobs WHERE project_id = ? AND type = ? ORDER BY created_at DESC LIMIT ?",
    )
    .bind(project_id)
    .bind(job_type.as_str())
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// Job counts by status for one job type across every project.
pub async fn count_jobs_by_type(pool: &DbPool, job_type: JobType) -> Result<Vec<(String, i64)>> {
    sqlx::query_as::<_, (String, i64)>(
        "SELECT status, COUNT(*) FROM jobs WHERE type = ? GROUP BY status",
    )
    .bind(job_type.as_str())
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// Store a JSON result on a job: the counts and outcome an operator needs
/// to see why a job ran and what it did (issue #42).
pub async fn set_job_result(pool: &DbPool, id: &str, result: &serde_json::Value) -> Result<()> {
    sqlx::query("UPDATE jobs SET result = ? WHERE id = ?")
        .bind(result.to_string())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Create a project job, deduplicating against active jobs of the same type.
///
/// If there is already a pending/running/retry/paused job of the same type
/// for the same project, returns the existing job wrapped in
/// `EnqueueResult::AlreadyQueued` instead of creating a duplicate.
///
/// The `project_id` field on the input **must** be set.
pub async fn create_project_job_deduplicated(
    pool: &DbPool,
    input: CreateJob,
) -> Result<EnqueueResult> {
    let project_id = input.project_id.as_ref().ok_or_else(|| {
        Error::Validation("project_id is required for deduplicated job creation".into())
    })?;

    if let Some(existing) = get_active_project_job(pool, project_id, input.job_type).await? {
        return Ok(EnqueueResult::AlreadyQueued(existing));
    }

    let job = create_job(pool, input).await?;
    Ok(EnqueueResult::Created(job))
}

/// Enqueue a single-PR analysis job, atomically coalescing with an existing
/// queued job for the same project and pull request number.
///
/// Only coalesces against `pending`, `retry`, and `paused` jobs — if a job for
/// this PR is already `running`, a new `pending` job is created so a fresh push
/// (`synchronize`) is not lost while the older diff is being analyzed.
/// When coalescing, updates the queued payload to the newer event's metadata
/// and never downgrades a full analysis job to `metadata_only`.
pub async fn create_pr_analysis_job_deduplicated(
    pool: &DbPool,
    project_id: &str,
    pr_number: i32,
    payload: serde_json::Value,
) -> Result<EnqueueResult> {
    let mut tx = pool.begin().await?;

    let existing = sqlx::query_as::<_, Job>(
        r#"
        SELECT * FROM jobs
        WHERE project_id = ?
          AND type = ?
          AND status IN ('pending', 'retry', 'paused')
          AND json_extract(payload, '$.pr_number') = ?
        ORDER BY created_at DESC, rowid DESC
        LIMIT 1
        "#,
    )
    .bind(project_id)
    .bind(JobType::AnalyzePullRequest.as_str())
    .bind(pr_number)
    .fetch_optional(&mut *tx)
    .await
    .map_err(Error::Database)?;

    if let Some(existing) = existing {
        let mut merged = existing
            .payload
            .as_deref()
            .and_then(|p| serde_json::from_str::<serde_json::Value>(p).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        let existing_metadata_only = merged
            .get("metadata_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let incoming_metadata_only = payload
            .get("metadata_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if let Some(incoming_obj) = payload.as_object() {
            for (k, v) in incoming_obj {
                if k != "metadata_only" {
                    merged.insert(k.clone(), v.clone());
                }
            }
        }
        // Only stay metadata_only when BOTH existing and incoming are metadata_only.
        merged.insert(
            "metadata_only".to_string(),
            serde_json::json!(existing_metadata_only && incoming_metadata_only),
        );

        let merged_str = serde_json::to_string(&serde_json::Value::Object(merged))?;
        let updated = sqlx::query_as::<_, Job>(
            r#"
            UPDATE jobs
            SET payload = ?
            WHERE id = ? AND status IN ('pending', 'retry', 'paused')
            RETURNING *
            "#,
        )
        .bind(&merged_str)
        .bind(&existing.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(Error::Database)?;

        if let Some(updated) = updated {
            tx.commit().await?;
            return Ok(EnqueueResult::AlreadyQueued(updated));
        }
    }

    let id = crate::models::new_id();
    let payload_str = serde_json::to_string(&payload)?;
    let job = sqlx::query_as::<_, Job>(
        r#"
        INSERT INTO jobs (id, type, project_id, total_items, payload, priority, max_retries, scheduled_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, NULL)
        RETURNING *
        "#,
    )
    .bind(&id)
    .bind(JobType::AnalyzePullRequest.as_str())
    .bind(project_id)
    .bind(1_i32)
    .bind(&payload_str)
    .bind(JobPriority::Normal.as_i32())
    .bind(3_i32)
    .fetch_one(&mut *tx)
    .await
    .map_err(Error::Database)?;

    tx.commit().await?;
    Ok(EnqueueResult::Created(job))
}

/// True when a newer full `analyze_pull_request` job for the same project and
/// PR number has been enqueued (or already ran) after `current_job_id`.
///
/// Used as a staleness guard so an older in-flight diff analysis (or backfill)
/// never overwrites a newer push's analysis. Trailing `metadata_only` jobs
/// (e.g. `closed`/`edited`) are excluded so they wait for the in-flight full
/// analysis instead of aborting it.
pub async fn has_newer_full_pr_analysis_job(
    pool: &DbPool,
    project_id: &str,
    pr_number: i32,
    current_job_id: &str,
) -> Result<bool> {
    sqlx::query_scalar(
        r#"
        SELECT EXISTS(
            SELECT 1 FROM jobs AS newer
            WHERE newer.project_id = ?
              AND newer.type = ?
              AND newer.id != ?
              AND newer.status IN ('pending', 'running', 'retry', 'paused', 'completed')
              AND json_extract(newer.payload, '$.pr_number') = ?
              AND COALESCE(json_extract(newer.payload, '$.metadata_only'), 0) = 0
              AND newer.rowid > COALESCE(
                  (SELECT cur.rowid FROM jobs AS cur WHERE cur.id = ?),
                  0
              )
        )
        "#,
    )
    .bind(project_id)
    .bind(JobType::AnalyzePullRequest.as_str())
    .bind(current_job_id)
    .bind(pr_number)
    .bind(current_job_id)
    .fetch_one(pool)
    .await
    .map_err(Error::Database)
}

/// Count jobs by status.
pub async fn count_jobs_by_status(pool: &DbPool, status: JobStatus) -> Result<i64> {
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE status = ?")
        .bind(status.as_str())
        .fetch_one(pool)
        .await?;
    Ok(count)
}

/// Count jobs with the same filter logic as list_jobs (for correct pagination totals).
pub async fn count_jobs(
    pool: &DbPool,
    statuses: &[JobStatus],
    job_type: Option<JobType>,
    project_id: Option<&str>,
    allowed_project_ids: Option<&[String]>,
) -> Result<i64> {
    let mut conditions = Vec::new();
    let mut bindings: Vec<String> = Vec::new();

    if !statuses.is_empty() {
        let placeholders: Vec<&str> = statuses.iter().map(|_| "?").collect();
        conditions.push(format!("status IN ({})", placeholders.join(", ")));
        for s in statuses {
            bindings.push(s.as_str().to_string());
        }
    }

    if let Some(t) = job_type {
        conditions.push("type = ?".to_string());
        bindings.push(t.as_str().to_string());
    }

    if let Some(pid) = project_id {
        conditions.push("project_id = ?".to_string());
        bindings.push(pid.to_string());
    }

    if let Some(ids) = allowed_project_ids {
        if ids.is_empty() {
            conditions.push("1=0".to_string());
        } else {
            let placeholders = vec!["?"; ids.len()].join(", ");
            conditions.push(format!("project_id IN ({})", placeholders));
            bindings.extend(ids.iter().cloned());
        }
    }

    let where_clause = if conditions.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conditions.join(" AND "))
    };

    let query = format!("SELECT COUNT(*) FROM jobs {}", where_clause);

    let mut q = sqlx::query_as::<_, (i64,)>(&query);
    for binding in &bindings {
        q = q.bind(binding);
    }

    let (count,) = q.fetch_one(pool).await?;
    Ok(count)
}

/// Counts of jobs grouped by status, returned in a single query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStatusCounts {
    pub total: i64,
    pub pending: i64,
    pub running: i64,
    pub completed: i64,
    pub failed: i64,
    pub cancelled: i64,
    pub paused: i64,
    pub retry: i64,
}

/// Get all job status counts in a single query.
pub async fn get_job_status_counts(
    pool: &DbPool,
    allowed_project_ids: Option<&[String]>,
) -> Result<JobStatusCounts> {
    let mut sql = String::from("SELECT status, COUNT(*) as cnt FROM jobs");
    if let Some(ids) = allowed_project_ids {
        if ids.is_empty() {
            sql.push_str(" WHERE 1=0");
        } else {
            let placeholders = vec!["?"; ids.len()].join(", ");
            sql.push_str(&format!(" WHERE project_id IN ({})", placeholders));
        }
    }
    sql.push_str(" GROUP BY status");

    let mut query = sqlx::query_as::<_, (String, i64)>(&sql);
    if let Some(ids) = allowed_project_ids {
        for id in ids {
            query = query.bind(id);
        }
    }
    let rows = query.fetch_all(pool).await?;

    let mut counts = JobStatusCounts {
        total: 0,
        pending: 0,
        running: 0,
        completed: 0,
        failed: 0,
        cancelled: 0,
        paused: 0,
        retry: 0,
    };

    for (status, cnt) in &rows {
        counts.total += cnt;
        match status.as_str() {
            "pending" => counts.pending = *cnt,
            "running" => counts.running = *cnt,
            "completed" => counts.completed = *cnt,
            "failed" => counts.failed = *cnt,
            "cancelled" => counts.cancelled = *cnt,
            "paused" => counts.paused = *cnt,
            "retry" => counts.retry = *cnt,
            _ => {}
        }
    }

    Ok(counts)
}

/// Project-level job statistics.
#[derive(Debug, Clone)]
pub struct ProjectJobStats {
    pub total: i64,
    pub pending: i64,
    pub running: i64,
    pub completed: i64,
    pub failed: i64,
    pub paused: i64,
    pub completed_24h: i64,
    pub failed_24h: i64,
    pub last_completed_at: Option<String>,
    pub last_failed_at: Option<String>,
}

/// Get job statistics for a specific project.
pub async fn get_project_job_stats(pool: &DbPool, project_id: &str) -> Result<ProjectJobStats> {
    // Get counts by status
    let total: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE project_id = ?")
        .bind(project_id)
        .fetch_one(pool)
        .await?;

    let pending: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE project_id = ? AND status = 'pending'")
            .bind(project_id)
            .fetch_one(pool)
            .await?;

    let running: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE project_id = ? AND status = 'running'")
            .bind(project_id)
            .fetch_one(pool)
            .await?;

    let completed: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE project_id = ? AND status = 'completed'")
            .bind(project_id)
            .fetch_one(pool)
            .await?;

    let failed: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE project_id = ? AND status = 'failed'")
            .bind(project_id)
            .fetch_one(pool)
            .await?;

    let paused: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE project_id = ? AND status = 'paused'")
            .bind(project_id)
            .fetch_one(pool)
            .await?;

    // Get 24h counts
    let completed_24h: (i64,) = sqlx::query_as(
        r#"
        SELECT COUNT(*) FROM jobs
        WHERE project_id = ? AND status = 'completed'
        AND datetime(completed_at) > datetime('now', '-24 hours')
        "#,
    )
    .bind(project_id)
    .fetch_one(pool)
    .await?;

    let failed_24h: (i64,) = sqlx::query_as(
        r#"
        SELECT COUNT(*) FROM jobs
        WHERE project_id = ? AND status = 'failed'
        AND datetime(completed_at) > datetime('now', '-24 hours')
        "#,
    )
    .bind(project_id)
    .fetch_one(pool)
    .await?;

    // Get last completed/failed timestamps
    let last_completed: Option<(String,)> = sqlx::query_as(
        r#"
        SELECT completed_at FROM jobs
        WHERE project_id = ? AND status = 'completed'
        ORDER BY completed_at DESC LIMIT 1
        "#,
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await?;

    let last_failed: Option<(String,)> = sqlx::query_as(
        r#"
        SELECT completed_at FROM jobs
        WHERE project_id = ? AND status = 'failed'
        ORDER BY completed_at DESC LIMIT 1
        "#,
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await?;

    Ok(ProjectJobStats {
        total: total.0,
        pending: pending.0,
        running: running.0,
        completed: completed.0,
        failed: failed.0,
        paused: paused.0,
        completed_24h: completed_24h.0,
        failed_24h: failed_24h.0,
        last_completed_at: last_completed.map(|r| r.0),
        last_failed_at: last_failed.map(|r| r.0),
    })
}

/// Count jobs by type for a project.
pub async fn count_project_jobs_by_type(
    pool: &DbPool,
    project_id: &str,
    job_type: JobType,
) -> Result<i64> {
    let (count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE project_id = ? AND type = ?")
            .bind(project_id)
            .bind(job_type.as_str())
            .fetch_one(pool)
            .await?;
    Ok(count)
}

// ============================================================================
// Job Log Queries
// ============================================================================

/// Create a job log entry.
pub async fn create_job_log(pool: &DbPool, input: CreateJobLog) -> Result<JobLog> {
    let metadata_json = input
        .metadata
        .map(|m| serde_json::to_string(&m).unwrap_or_default());

    sqlx::query_as::<_, JobLog>(
        r#"
        INSERT INTO job_logs (job_id, level, message, metadata)
        VALUES (?, ?, ?, ?)
        RETURNING *
        "#,
    )
    .bind(&input.job_id)
    .bind(input.level.as_str())
    .bind(&input.message)
    .bind(&metadata_json)
    .fetch_one(pool)
    .await
    .map_err(Error::Database)
}

/// List logs for a job.
/// Uses idx_job_logs_job index.
pub async fn list_job_logs(pool: &DbPool, job_id: &str) -> Result<Vec<JobLog>> {
    sqlx::query_as::<_, JobLog>(
        r#"
        SELECT * FROM job_logs
        WHERE job_id = ?
        ORDER BY created_at ASC
        "#,
    )
    .bind(job_id)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// List logs for a job with level filter.
pub async fn list_job_logs_by_level(
    pool: &DbPool,
    job_id: &str,
    min_level: LogLevel,
) -> Result<Vec<JobLog>> {
    let levels = match min_level {
        LogLevel::Info => vec!["info", "warn", "error"],
        LogLevel::Warn => vec!["warn", "error"],
        LogLevel::Error => vec!["error"],
    };

    let placeholders: Vec<&str> = levels.iter().map(|_| "?").collect();
    let query = format!(
        r#"
        SELECT * FROM job_logs
        WHERE job_id = ? AND level IN ({})
        ORDER BY created_at ASC
        "#,
        placeholders.join(", ")
    );

    let mut q = sqlx::query_as::<_, JobLog>(&query);
    q = q.bind(job_id);
    for level in &levels {
        q = q.bind(*level);
    }

    q.fetch_all(pool).await.map_err(Error::Database)
}

/// Count errors in job logs.
pub async fn count_job_errors(pool: &DbPool, job_id: &str) -> Result<i64> {
    let (count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM job_logs WHERE job_id = ? AND level = 'error'")
            .bind(job_id)
            .fetch_one(pool)
            .await?;
    Ok(count)
}

/// Get latest logs for a job.
pub async fn get_latest_job_logs(pool: &DbPool, job_id: &str, limit: i64) -> Result<Vec<JobLog>> {
    sqlx::query_as::<_, JobLog>(
        r#"
        SELECT * FROM job_logs
        WHERE job_id = ?
        ORDER BY created_at DESC
        LIMIT ?
        "#,
    )
    .bind(job_id)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

// ============================================================================
// Webhook Delivery Queries
// ============================================================================

/// Create a webhook delivery.
pub async fn create_webhook_delivery(
    pool: &DbPool,
    input: CreateWebhookDelivery,
) -> Result<WebhookDelivery> {
    let payload_json = serde_json::to_string(&input.payload)?;

    sqlx::query_as::<_, WebhookDelivery>(
        r#"
        INSERT INTO webhook_deliveries (id, type, target_url, payload)
        VALUES (?, ?, ?, ?)
        RETURNING *
        "#,
    )
    .bind(&input.id)
    .bind(&input.delivery_type)
    .bind(&input.target_url)
    .bind(&payload_json)
    .fetch_one(pool)
    .await
    .map_err(Error::Database)
}

/// Get a webhook delivery by ID.
pub async fn get_webhook_delivery(pool: &DbPool, id: &str) -> Result<WebhookDelivery> {
    sqlx::query_as::<_, WebhookDelivery>("SELECT * FROM webhook_deliveries WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Webhook delivery not found: {}", id)))
}

/// Update webhook delivery after attempt.
pub async fn update_webhook_delivery_attempt(
    pool: &DbPool,
    id: &str,
    success: bool,
    error: Option<&str>,
    next_attempt_at: Option<&str>,
) -> Result<WebhookDelivery> {
    let _status = if success { "success" } else { "failed" };

    sqlx::query_as::<_, WebhookDelivery>(
        r#"
        UPDATE webhook_deliveries SET
            status = CASE WHEN ? THEN 'success' ELSE status END,
            attempts = attempts + 1,
            last_attempt_at = datetime('now'),
            next_attempt_at = ?,
            error = ?
        WHERE id = ?
        RETURNING *
        "#,
    )
    .bind(success)
    .bind(next_attempt_at)
    .bind(error)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| Error::NotFound(format!("Webhook delivery not found: {}", id)))
}

/// List pending webhook deliveries ready for retry.
/// Uses idx_webhook_deliveries_next index.
pub async fn list_pending_webhook_deliveries(
    pool: &DbPool,
    limit: i64,
) -> Result<Vec<WebhookDelivery>> {
    sqlx::query_as::<_, WebhookDelivery>(
        r#"
        SELECT * FROM webhook_deliveries
        WHERE status = 'pending'
        AND (next_attempt_at IS NULL OR next_attempt_at <= datetime('now'))
        ORDER BY created_at ASC
        LIMIT ?
        "#,
    )
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// Delete old successful webhook deliveries.
pub async fn cleanup_old_webhook_deliveries(pool: &DbPool, days: i64) -> Result<u64> {
    let result = sqlx::query(
        r#"
        DELETE FROM webhook_deliveries
        WHERE status = 'success'
        AND datetime(created_at, '+' || ? || ' days') < datetime('now')
        "#,
    )
    .bind(days)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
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

    #[test]
    fn job_type_strings_round_trip() {
        for jt in [
            JobType::IndexRepo,
            JobType::ReindexRepo,
            JobType::IndexHistory,
            JobType::SyncMetadata,
            JobType::ProcessWebhook,
            JobType::GenerateSummary,
            JobType::SyncCommits,
            JobType::HealEmbeddings,
            JobType::AnalyzePullRequest,
            JobType::SyncPullRequests,
            JobType::Custom,
        ] {
            assert_eq!(JobType::from_str(jt.as_str()), Some(jt));
        }
        assert_eq!(JobType::HealEmbeddings.as_str(), "heal_embeddings");
        assert_eq!(JobType::AnalyzePullRequest.as_str(), "analyze_pull_request");
        assert_eq!(JobType::SyncPullRequests.as_str(), "sync_pull_requests");
    }

    /// Issue #49: a graceful shutdown returns only this worker's running
    /// attempts to the queue, as pending, without touching other workers'
    /// jobs or the yielded jobs' retry counts.
    #[tokio::test]
    async fn yield_all_jobs_owned_by_returns_only_this_workers_running_jobs() {
        let pool = setup_test_db().await;
        for id in ["job-a", "job-b", "job-c"] {
            create_job(&pool, CreateJob::new(id.to_string(), JobType::IndexRepo))
                .await
                .unwrap();
        }
        assert!(claim_job_by_id(&pool, "job-a", "worker-1")
            .await
            .unwrap()
            .is_some());
        assert!(claim_job_by_id(&pool, "job-b", "worker-2")
            .await
            .unwrap()
            .is_some());
        // job-c stays pending and unclaimed.

        let mut yielded = yield_all_jobs_owned_by(&pool, "worker-1").await.unwrap();
        yielded.sort();
        assert_eq!(yielded, vec!["job-a".to_string()]);

        let a = get_job(&pool, "job-a").await.unwrap();
        assert_eq!(a.status, "pending");
        assert!(a.locked_by.is_none());
        assert!(a.locked_at.is_none());
        assert_eq!(a.retry_count.unwrap_or(0), 0, "a yield is not a retry");

        let b = get_job(&pool, "job-b").await.unwrap();
        assert_eq!(b.status, "running");
        assert_eq!(b.locked_by.as_deref(), Some("worker-2"));

        let c = get_job(&pool, "job-c").await.unwrap();
        assert_eq!(c.status, "pending");

        // Nothing left to yield for worker-1; idempotent.
        assert!(yield_all_jobs_owned_by(&pool, "worker-1")
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn test_job_lifecycle() {
        let pool = setup_test_db().await;

        // Create job using builder pattern
        let job = create_job(
            &pool,
            CreateJob::new("job-1".to_string(), JobType::IndexRepo)
                .with_project("proj-1")
                .with_total_items(100),
        )
        .await
        .unwrap();

        assert_eq!(job.status, "pending");
        assert_eq!(job.processed_items, 0);

        // Start job
        let job = start_job(&pool, "job-1").await.unwrap();
        assert!(job.is_running());
        assert!(job.started_at.is_some());

        // Update progress
        let job = update_job_progress(&pool, "job-1", 50, 2).await.unwrap();
        assert_eq!(job.processed_items, 50);
        assert_eq!(job.failed_items, 2);
        assert_eq!(job.progress_percent(), Some(50.0));

        // Complete job
        let result = JobResult {
            processed: 98,
            failed: 2,
            duration_ms: 5000,
            details: None,
        };
        let job = complete_job(&pool, "job-1", Some(&result)).await.unwrap();
        assert!(job.is_finished());
        assert!(job.completed_at.is_some());
    }

    #[tokio::test]
    async fn test_atomic_claim_job() {
        let pool = setup_test_db().await;

        // Create jobs with different priorities
        create_job(
            &pool,
            CreateJob::new("job-low".to_string(), JobType::IndexRepo)
                .with_priority(JobPriority::Low),
        )
        .await
        .unwrap();

        create_job(
            &pool,
            CreateJob::new("job-high".to_string(), JobType::IndexRepo)
                .with_priority(JobPriority::High),
        )
        .await
        .unwrap();

        create_job(
            &pool,
            CreateJob::new("job-normal".to_string(), JobType::IndexRepo)
                .with_priority(JobPriority::Normal),
        )
        .await
        .unwrap();

        // Claim should get highest priority first
        let claimed = claim_job(&pool, "worker-1").await.unwrap();
        assert!(claimed.is_some());
        assert_eq!(claimed.as_ref().unwrap().id, "job-high");
        assert_eq!(
            claimed.as_ref().unwrap().locked_by.as_deref(),
            Some("worker-1")
        );

        // Next claim should get normal priority
        let claimed = claim_job(&pool, "worker-2").await.unwrap();
        assert!(claimed.is_some());
        assert_eq!(claimed.as_ref().unwrap().id, "job-normal");

        // And finally low priority
        let claimed = claim_job(&pool, "worker-3").await.unwrap();
        assert!(claimed.is_some());
        assert_eq!(claimed.as_ref().unwrap().id, "job-low");

        // No more jobs available
        let claimed = claim_job(&pool, "worker-4").await.unwrap();
        assert!(claimed.is_none());
    }

    #[tokio::test]
    async fn test_retry_job() {
        let pool = setup_test_db().await;

        // Create job with max 2 retries
        create_job(
            &pool,
            CreateJob::new("job-1".to_string(), JobType::IndexRepo).with_max_retries(2),
        )
        .await
        .unwrap();

        // Claim and fail
        claim_job(&pool, "worker-1").await.unwrap();

        // First retry
        let job = retry_job(&pool, "job-1", "Error 1").await.unwrap();
        assert!(job.is_some());
        assert_eq!(job.as_ref().unwrap().status, "retry");
        assert_eq!(job.as_ref().unwrap().retry_count, Some(1));

        // Claim again and fail
        // Note: We need to wait for scheduled_at or skip it for testing
        // For now, just update the job to be ready
        sqlx::query("UPDATE jobs SET scheduled_at = NULL WHERE id = 'job-1'")
            .execute(&pool)
            .await
            .unwrap();

        claim_job(&pool, "worker-2").await.unwrap();

        // Second retry
        let job = retry_job(&pool, "job-1", "Error 2").await.unwrap();
        assert!(job.is_some());
        assert_eq!(job.as_ref().unwrap().retry_count, Some(2));

        // Reset scheduled_at
        sqlx::query("UPDATE jobs SET scheduled_at = NULL WHERE id = 'job-1'")
            .execute(&pool)
            .await
            .unwrap();

        claim_job(&pool, "worker-3").await.unwrap();

        // Third retry - should fail permanently (max_retries=2)
        let job = retry_job(&pool, "job-1", "Error 3").await.unwrap();
        assert!(job.is_none()); // None means max retries exceeded

        // Verify job is failed
        let job = get_job(&pool, "job-1").await.unwrap();
        assert_eq!(job.status, "failed");
    }

    #[tokio::test]
    async fn test_reset_running_jobs_stops_after_max_retries() {
        let pool = setup_test_db().await;

        create_job(
            &pool,
            CreateJob::new("oom-job".to_string(), JobType::IndexRepo).with_max_retries(1),
        )
        .await
        .unwrap();

        claim_job(&pool, "worker-1").await.unwrap().unwrap();

        let first_recovery = reset_running_jobs(&pool).await.unwrap();
        assert_eq!(
            first_recovery,
            ResetRunningJobsResult {
                retried: 1,
                failed: 0,
            }
        );

        let job = get_job(&pool, "oom-job").await.unwrap();
        assert_eq!(job.status, "retry");
        assert_eq!(job.retry_count, Some(1));
        assert!(job.scheduled_at.is_some());

        sqlx::query(
            "UPDATE jobs SET status = 'running', locked_by = 'worker-2', locked_at = datetime('now') WHERE id = 'oom-job'",
        )
        .execute(&pool)
        .await
        .unwrap();

        let second_recovery = reset_running_jobs(&pool).await.unwrap();
        assert_eq!(
            second_recovery,
            ResetRunningJobsResult {
                retried: 0,
                failed: 1,
            }
        );

        let job = get_job(&pool, "oom-job").await.unwrap();
        assert_eq!(job.status, "failed");
        assert_eq!(job.retry_count, Some(1));
        assert!(job.completed_at.is_some());
        assert!(job.scheduled_at.is_none());
        assert_eq!(
            job.error.as_deref(),
            Some("Server restarted after job exhausted its retry limit")
        );
    }

    #[tokio::test]
    async fn test_release_job() {
        let pool = setup_test_db().await;

        create_job(
            &pool,
            CreateJob::new("job-1".to_string(), JobType::IndexRepo),
        )
        .await
        .unwrap();

        // Claim job
        let claimed = claim_job(&pool, "worker-1").await.unwrap();
        assert!(claimed.is_some());
        assert_eq!(claimed.unwrap().status, "running");

        // Release job
        let released = release_job(&pool, "job-1").await.unwrap();
        assert_eq!(released.status, "pending");
        assert!(released.locked_by.is_none());
        assert!(released.locked_at.is_none());

        // Job should be claimable again
        let claimed = claim_job(&pool, "worker-2").await.unwrap();
        assert!(claimed.is_some());
    }

    #[tokio::test]
    async fn test_queue_stats() {
        let pool = setup_test_db().await;

        // Create various jobs
        for i in 1..=3 {
            create_job(
                &pool,
                CreateJob::new(format!("pending-{}", i), JobType::IndexRepo),
            )
            .await
            .unwrap();
        }

        // Claim one (makes it running)
        claim_job(&pool, "worker-1").await.unwrap();

        // Complete one
        complete_job(&pool, "pending-2", None).await.ok();

        // Force claim another then fail it
        claim_job(&pool, "worker-2").await.unwrap();
        fail_job(&pool, "pending-3", "test error").await.unwrap();

        let stats = get_queue_stats(&pool).await.unwrap();
        assert_eq!(stats.running, 1);
        // pending-2 was completed, pending-3 failed, so we should check actual counts
    }

    #[tokio::test]
    async fn test_job_logs() {
        let pool = setup_test_db().await;

        create_job(
            &pool,
            CreateJob::new("job-1".to_string(), JobType::IndexRepo),
        )
        .await
        .unwrap();

        // Add logs
        create_job_log(
            &pool,
            CreateJobLog {
                job_id: "job-1".to_string(),
                level: LogLevel::Info,
                message: "Starting job".to_string(),
                metadata: None,
            },
        )
        .await
        .unwrap();

        create_job_log(
            &pool,
            CreateJobLog {
                job_id: "job-1".to_string(),
                level: LogLevel::Error,
                message: "Failed to process file".to_string(),
                metadata: Some(serde_json::json!({"file": "test.rs"})),
            },
        )
        .await
        .unwrap();

        let logs = list_job_logs(&pool, "job-1").await.unwrap();
        assert_eq!(logs.len(), 2);

        let errors = count_job_errors(&pool, "job-1").await.unwrap();
        assert_eq!(errors, 1);
    }

    #[tokio::test]
    async fn test_list_pending_jobs() {
        let pool = setup_test_db().await;

        for i in 1..=3 {
            create_job(
                &pool,
                CreateJob::new(format!("job-{}", i), JobType::IndexRepo),
            )
            .await
            .unwrap();
        }

        // Start one job
        start_job(&pool, "job-2").await.unwrap();

        let pending = list_pending_jobs(&pool, 10).await.unwrap();
        assert_eq!(pending.len(), 2);

        let running = list_jobs_by_status(&pool, JobStatus::Running)
            .await
            .unwrap();
        assert_eq!(running.len(), 1);
    }

    #[tokio::test]
    async fn test_job_with_payload() {
        let pool = setup_test_db().await;

        let payload = serde_json::json!({
            "files": ["src/main.rs", "src/lib.rs"],
            "branch": "main",
            "commit_sha": "abc123"
        });

        let job = create_job(
            &pool,
            CreateJob::new("job-1".to_string(), JobType::IndexRepo)
                .with_payload(payload.clone())
                .with_priority(JobPriority::High),
        )
        .await
        .unwrap();

        assert!(job.payload.is_some());
        let stored_payload: serde_json::Value =
            serde_json::from_str(job.payload.as_ref().unwrap()).unwrap();
        assert_eq!(stored_payload["branch"], "main");
        assert_eq!(job.priority, Some(10)); // High = 10
    }

    #[tokio::test]
    async fn test_enqueue_job() {
        let pool = setup_test_db().await;

        let job = enqueue_job(
            &pool,
            JobType::SyncMetadata,
            Some(serde_json::json!({"repo": "test"})),
        )
        .await
        .unwrap();

        assert!(!job.id.is_empty());
        assert_eq!(job.job_type, "sync_metadata");
        assert_eq!(job.status, "pending");
    }

    #[tokio::test]
    async fn test_deduplicated_project_job() {
        let pool = setup_test_db().await;

        // First job should be created
        let result = create_project_job_deduplicated(
            &pool,
            CreateJob::new("job-a".to_string(), JobType::IndexRepo).with_project("proj-1"),
        )
        .await
        .unwrap();
        assert!(result.is_created());
        assert_eq!(result.job().id, "job-a");

        // Second job of the same type + project should be deduplicated
        let result = create_project_job_deduplicated(
            &pool,
            CreateJob::new("job-b".to_string(), JobType::IndexRepo).with_project("proj-1"),
        )
        .await
        .unwrap();
        assert!(!result.is_created());
        assert_eq!(result.job().id, "job-a"); // returns the existing one

        // Different job type for same project should still be created
        let result = create_project_job_deduplicated(
            &pool,
            CreateJob::new("job-c".to_string(), JobType::SyncCommits).with_project("proj-1"),
        )
        .await
        .unwrap();
        assert!(result.is_created());
        assert_eq!(result.job().id, "job-c");

        // Complete the first job -- then a new IndexRepo should be allowed
        complete_job(&pool, "job-a", None).await.unwrap();

        let result = create_project_job_deduplicated(
            &pool,
            CreateJob::new("job-d".to_string(), JobType::IndexRepo).with_project("proj-1"),
        )
        .await
        .unwrap();
        assert!(result.is_created());
        assert_eq!(result.job().id, "job-d");
    }

    #[tokio::test]
    async fn test_deduplicated_across_statuses() {
        let pool = setup_test_db().await;

        // Create a job and move it to running
        let result = create_project_job_deduplicated(
            &pool,
            CreateJob::new("run-1".to_string(), JobType::ReindexRepo).with_project("proj-1"),
        )
        .await
        .unwrap();
        assert!(result.is_created());

        claim_job_by_id(&pool, "run-1", "worker-1").await.unwrap();

        // Should still deduplicate against a running job
        let result = create_project_job_deduplicated(
            &pool,
            CreateJob::new("run-2".to_string(), JobType::ReindexRepo).with_project("proj-1"),
        )
        .await
        .unwrap();
        assert!(!result.is_created());
        assert_eq!(result.job().id, "run-1");

        // Fail the job -- then a new one should be allowed
        fail_job(&pool, "run-1", "test failure").await.unwrap();

        let result = create_project_job_deduplicated(
            &pool,
            CreateJob::new("run-3".to_string(), JobType::ReindexRepo).with_project("proj-1"),
        )
        .await
        .unwrap();
        assert!(result.is_created());
        assert_eq!(result.job().id, "run-3");
    }
}
