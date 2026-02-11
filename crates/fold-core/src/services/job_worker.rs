//! Background job worker for processing indexing tasks.
//!
//! Persistent SQLite-backed job queue with:
//! - Atomic job claiming (prevents duplicate processing)
//! - Priority-based scheduling
//! - Automatic retry with exponential backoff
//! - Stale job recovery
//! - Execution history tracking
//! - Heartbeat to prevent job timeouts

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::RwLock;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

use crate::db::{self, DbPool, JobType, LogLevel};
use crate::error::{Error, Result};
use crate::services::{
    CommitIndexerService, EmbeddingService, EventBroadcaster, GitHubService, GitLocalService,
    IndexerService, LlmService, MemoryService, MetadataSyncService,
};

/// Poll interval for checking new jobs (seconds)
const POLL_INTERVAL_SECS: u64 = 2;

/// Maximum jobs to process concurrently
const MAX_CONCURRENT_JOBS: usize = 5;

/// How often to send heartbeats (seconds)
const HEARTBEAT_INTERVAL_SECS: u64 = 30;

/// How often to check for stale jobs (seconds)
const STALE_CHECK_INTERVAL_SECS: u64 = 60;

/// Default polling interval for repository sync (seconds) - 5 minutes
const REPO_POLL_INTERVAL_SECS: u64 = 300;

/// How often to check for provider availability and resume paused jobs (seconds)
const PROVIDER_CHECK_INTERVAL_SECS: u64 = 30;

/// Maximum indexing jobs to run concurrently across all projects.
/// Indexing jobs (IndexRepo, ReindexRepo) are memory-intensive, so they are
/// serialised to prevent OOM when multiple projects trigger indexing at once.
const MAX_CONCURRENT_INDEXING_JOBS: usize = 1;

/// Background job worker service.
#[derive(Clone)]
pub struct JobWorker {
    inner: Arc<JobWorkerInner>,
}

struct JobWorkerInner {
    db: DbPool,
    memory: MemoryService,
    commit_indexer: CommitIndexerService,
    github: Arc<GitHubService>,
    git_local: Arc<GitLocalService>,
    indexer: IndexerService,
    llm: Arc<LlmService>,
    embeddings: Arc<EmbeddingService>,
    events: Arc<EventBroadcaster>,
    running: RwLock<bool>,
    active_jobs: RwLock<usize>,
    /// Number of memory-heavy indexing jobs currently running
    active_indexing_jobs: AtomicUsize,
    worker_id: String,
    /// Tracks whether providers are currently available
    providers_available: RwLock<bool>,
    /// Base path for cloned repositories
    repos_path: PathBuf,
}

impl JobWorker {
    /// Create a new job worker.
    pub fn new(
        db: DbPool,
        memory: MemoryService,
        commit_indexer: CommitIndexerService,
        github: Arc<GitHubService>,
        git_local: Arc<GitLocalService>,
        indexer: IndexerService,
        llm: Arc<LlmService>,
        embeddings: Arc<EmbeddingService>,
        events: Arc<EventBroadcaster>,
        repos_path: PathBuf,
    ) -> Self {
        // Generate unique worker ID
        let worker_id = format!("worker-{}-{}", hostname(), nanoid::nanoid!(8));

        Self {
            inner: Arc::new(JobWorkerInner {
                db,
                memory,
                commit_indexer,
                github,
                git_local,
                indexer,
                llm,
                embeddings,
                events,
                running: RwLock::new(false),
                active_jobs: RwLock::new(0),
                active_indexing_jobs: AtomicUsize::new(0),
                worker_id,
                providers_available: RwLock::new(true),
                repos_path,
            }),
        }
    }

    /// Get the worker ID.
    pub fn worker_id(&self) -> &str {
        &self.inner.worker_id
    }

    /// Resolve a valid access token for a project.
    ///
    /// If the project has a `connected_account_id`, looks up the connected
    /// account and refreshes the GitHub App token if it has expired.
    /// Falls back to the project's stored `access_token` for legacy tokens
    /// or projects without a connected account.
    async fn resolve_project_token(&self, project: &db::Project) -> Result<String> {
        if let Some(ref account_id) = project.connected_account_id {
            if let Some(account) = db::get_connected_account(&self.inner.db, account_id).await? {
                return crate::services::get_valid_token(&self.inner.db, &account).await;
            }
            warn!(
                project = %project.full_name(),
                connected_account_id = %account_id,
                "Connected account not found, falling back to project access_token"
            );
        }
        Ok(project.access_token.clone().unwrap_or_default())
    }

    /// Start the job worker background loop.
    /// Returns a handle that can be used to stop the worker.
    pub async fn start(&self) -> JobWorkerHandle {
        let worker = self.clone();

        // Set running flag
        *worker.inner.running.write().await = true;

        // Reset any jobs left in 'running' state from a previous server instance.
        // These are orphaned — the worker that claimed them no longer exists.
        match db::reset_running_jobs(&self.inner.db).await {
            Ok(count) if count > 0 => {
                warn!(count, "Reset orphaned running jobs to pending after restart");
            }
            Ok(_) => {}
            Err(e) => {
                error!(error = %e, "Failed to reset orphaned running jobs");
            }
        }

        // Check initial provider status
        let initial_available = self.check_providers_available().await;
        *self.inner.providers_available.write().await = initial_available;
        if !initial_available {
            warn!(
                "LLM/embedding providers not available at startup - indexing jobs will be paused"
            );
        }

        // Spawn main worker loop
        let worker_clone = worker.clone();
        let main_handle = tokio::spawn(async move {
            worker_clone.run_loop().await;
        });

        // Spawn stale job recovery loop
        let recovery_worker = self.clone();
        tokio::spawn(async move {
            recovery_worker.run_stale_recovery_loop().await;
        });

        // Spawn repository polling loop (for repos without webhooks)
        let polling_worker = self.clone();
        tokio::spawn(async move {
            polling_worker.run_repository_polling_loop().await;
        });

        // Spawn provider availability check loop
        let provider_worker = self.clone();
        tokio::spawn(async move {
            provider_worker.run_provider_check_loop().await;
        });

        info!(worker_id = %self.inner.worker_id, "Job worker started");

        JobWorkerHandle {
            worker: self.clone(),
            _handle: main_handle,
        }
    }

    /// Run the main processing loop.
    async fn run_loop(&self) {
        loop {
            // Check if we should stop
            if !*self.inner.running.read().await {
                info!(worker_id = %self.inner.worker_id, "Job worker stopping");
                break;
            }

            // Check active job count
            let active = *self.inner.active_jobs.read().await;
            if active >= MAX_CONCURRENT_JOBS {
                debug!(
                    active,
                    max = MAX_CONCURRENT_JOBS,
                    "At max concurrent jobs, waiting"
                );
                sleep(Duration::from_secs(1)).await;
                continue;
            }

            // Try to claim and process a job
            match self.claim_and_process().await {
                Ok(claimed) => {
                    if !claimed {
                        // No jobs available, wait before polling again
                        sleep(Duration::from_secs(POLL_INTERVAL_SECS)).await;
                    }
                }
                Err(e) => {
                    error!(error = %e, "Error claiming job");
                    sleep(Duration::from_secs(POLL_INTERVAL_SECS)).await;
                }
            }
        }
    }

    /// Run stale job recovery loop.
    async fn run_stale_recovery_loop(&self) {
        loop {
            if !*self.inner.running.read().await {
                break;
            }

            // Recover stale jobs (locked for more than 5 minutes)
            match db::recover_stale_jobs(&self.inner.db, Some(300)).await {
                Ok(recovered) => {
                    if recovered > 0 {
                        info!(count = recovered, "Recovered stale jobs");
                    }
                }
                Err(e) => {
                    warn!(error = %e, "Error recovering stale jobs");
                }
            }

            sleep(Duration::from_secs(STALE_CHECK_INTERVAL_SECS)).await;
        }
    }

    /// Check if LLM and embedding providers are available.
    async fn check_providers_available(&self) -> bool {
        let llm_available = self.inner.llm.is_available().await;
        let embeddings_available = self.inner.embeddings.has_providers().await;

        llm_available && embeddings_available
    }

    /// Run provider availability check loop.
    /// Resumes paused jobs when providers become available.
    async fn run_provider_check_loop(&self) {
        // Wait a bit before starting
        sleep(Duration::from_secs(5)).await;

        loop {
            if !*self.inner.running.read().await {
                break;
            }

            let was_available = *self.inner.providers_available.read().await;
            let now_available = self.check_providers_available().await;

            // Update the state
            *self.inner.providers_available.write().await = now_available;

            // If providers just became available, resume paused jobs
            if !was_available && now_available {
                info!("LLM/embedding providers are now available - resuming paused jobs");
                // Emit provider available events
                self.inner
                    .events
                    .provider_status_changed("llm", "all", true);
                self.inner
                    .events
                    .provider_status_changed("embedding", "all", true);
                match db::resume_paused_jobs(&self.inner.db).await {
                    Ok(count) => {
                        if count > 0 {
                            info!(count, "Resumed paused jobs");
                        }
                    }
                    Err(e) => {
                        error!(error = %e, "Failed to resume paused jobs");
                    }
                }
            } else if was_available && !now_available {
                warn!("LLM/embedding providers are no longer available - new indexing jobs will be paused");
                // Emit provider unavailable events
                self.inner
                    .events
                    .provider_status_changed("llm", "all", false);
                self.inner
                    .events
                    .provider_status_changed("embedding", "all", false);
            }

            // Log paused job count periodically
            if !now_available {
                match db::count_paused_jobs(&self.inner.db).await {
                    Ok(count) if count > 0 => {
                        debug!(count, "Jobs waiting for providers");
                    }
                    _ => {}
                }
            }

            sleep(Duration::from_secs(PROVIDER_CHECK_INTERVAL_SECS)).await;
        }
    }

    /// Run repository polling loop to check for new commits.
    ///
    /// Checks all repositories with `notification_type = 'polling'` every 5 minutes
    /// (or their custom interval) and creates sync jobs for any with new commits.
    async fn run_repository_polling_loop(&self) {
        // Wait a bit before starting to let the server fully initialize
        sleep(Duration::from_secs(10)).await;

        loop {
            if !*self.inner.running.read().await {
                break;
            }

            // Get all projects with polling enabled (remote providers without webhooks)
            match db::list_polling_projects(&self.inner.db).await {
                Ok(projects) => {
                    for project in projects {
                        // Check if we should poll this project based on its interval
                        let interval_secs = project
                            .sync_cursor
                            .as_deref()
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(REPO_POLL_INTERVAL_SECS);

                        let should_poll = project
                            .last_sync
                            .as_ref()
                            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                            .map(|last| {
                                let elapsed = chrono::Utc::now().signed_duration_since(last);
                                elapsed.num_seconds() as u64 >= interval_secs
                            })
                            .unwrap_or(true); // No last_sync means never polled

                        if !should_poll {
                            continue;
                        }

                        // Check for new commits
                        debug!(
                            project = %project.full_name(),
                            "Polling project for new commits"
                        );

                        match self.poll_project(&project).await {
                            Ok(new_commits) => {
                                if new_commits > 0 {
                                    info!(
                                        project = %project.full_name(),
                                        new_commits,
                                        "Found new commits during polling"
                                    );
                                }
                            }
                            Err(e) => {
                                warn!(
                                    project = %project.full_name(),
                                    error = %e,
                                    "Error polling project"
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    warn!(error = %e, "Error listing polling projects");
                }
            }

            // Wait before next poll cycle
            sleep(Duration::from_secs(REPO_POLL_INTERVAL_SECS)).await;
        }
    }

    /// Poll a single project for new commits.
    async fn poll_project(&self, project: &db::Project) -> Result<usize> {
        // Get remote repo info
        let owner = project.remote_owner.as_deref().ok_or_else(|| {
            Error::Internal("Project has no remote_owner configured".into())
        })?;
        let repo = project.remote_repo.as_deref().ok_or_else(|| {
            Error::Internal("Project has no remote_repo configured".into())
        })?;
        let branch = project.remote_branch.as_deref().unwrap_or("main");
        let access_token = self.resolve_project_token(&project).await?;

        // Fetch commits from GitHub since last sync
        let commits = self
            .inner
            .github
            .get_commits(
                owner,
                repo,
                Some(branch),
                project.last_commit_sha.as_deref(),
                100,
                &access_token,
            )
            .await
            .map_err(|e| Error::Internal(format!("Failed to fetch commits: {}", e)))?;

        let total_commit_count = commits.len();

        // Update last_sync time regardless of whether we found commits
        db::update_project_sync(&self.inner.db, &project.id, None, None).await?;

        if total_commit_count == 0 {
            return Ok(0);
        }

        // Always advance last_commit_sha to the newest commit (even if all are from bot)
        if let Some(newest) = commits.first() {
            db::update_project_sync(&self.inner.db, &project.id, Some(&newest.sha), None).await?;
        }

        // Filter out fold-meta-bot commits to prevent feedback loops
        let user_commits: Vec<_> = commits
            .iter()
            .filter(|c| {
                c.commit.author.name != "fold-meta-bot"
                    && c.commit.author.email != "fold-meta-bot@noreply.fold.dev"
            })
            .collect();

        if user_commits.is_empty() {
            debug!(
                project = %project.full_name(),
                total = total_commit_count,
                "All new commits are from fold-meta-bot, skipping sync"
            );
            return Ok(0);
        }

        // NOTE: No SyncMetadata job here. The poller only runs for remote
        // projects (github/gitlab), and metadata sync would push .fold/ files
        // back to the source repo -- which we never want for remote projects.

        // Create a commit memory sync job so new commits get indexed as memories
        let commit_job_id = crate::models::new_id();
        let commit_payload = serde_json::json!({
            "limit": user_commits.len(),
            "since": project.last_commit_sha,
        });

        db::create_job(
            &self.inner.db,
            db::CreateJob::new(commit_job_id, db::JobType::SyncCommits)
                .with_project(project.id.clone())
                .with_payload(commit_payload),
        )
        .await?;

        Ok(user_commits.len())
    }

    /// Atomically claim a job and process it.
    ///
    /// Serialises indexing jobs: when an indexing job is already running,
    /// only lightweight (non-indexing) jobs will be claimed. This prevents
    /// multiple projects from indexing simultaneously and exhausting memory.
    async fn claim_and_process(&self) -> Result<bool> {
        // Check if we can accept another indexing job
        let indexing_active = self.inner.active_indexing_jobs.load(Ordering::Relaxed);
        let job = if indexing_active >= MAX_CONCURRENT_INDEXING_JOBS {
            // Indexing slot full -- only claim lightweight jobs
            match db::claim_non_indexing_job(&self.inner.db, &self.inner.worker_id).await? {
                Some(job) => job,
                None => return Ok(false),
            }
        } else {
            match db::claim_job(&self.inner.db, &self.inner.worker_id).await? {
                Some(job) => job,
                None => return Ok(false),
            }
        };

        // Increment active job count
        *self.inner.active_jobs.write().await += 1;

        // Track indexing jobs separately
        let is_indexing = Self::is_indexing_job(&job.job_type);
        if is_indexing {
            self.inner.active_indexing_jobs.fetch_add(1, Ordering::Relaxed);
        }

        // Spawn job processing (don't block the loop)
        let worker = self.clone();
        let job_id = job.id.clone();
        let job_type = job.job_type.clone();
        let project_id = job.project_id.clone();
        let retry_count = job.retry_count.unwrap_or(0);

        // Look up project name for SSE events
        let project_name = if let Some(ref pid) = project_id {
            db::get_project(&worker.inner.db, pid)
                .await
                .ok()
                .map(|p| p.name)
        } else {
            None
        };

        // Emit job started event
        worker.inner.events.job_started(
            &job_id,
            &job_type,
            project_id.as_deref(),
            project_name.as_deref(),
        );

        tokio::spawn(async move {
            // Record execution attempt
            let execution = db::create_job_execution(
                &worker.inner.db,
                &job_id,
                retry_count + 1,
                &worker.inner.worker_id,
            )
            .await
            .ok();

            let start_time = Instant::now();

            // Spawn heartbeat task
            let heartbeat_worker = worker.clone();
            let heartbeat_job_id = job_id.clone();
            let heartbeat_handle = tokio::spawn(async move {
                heartbeat_worker.heartbeat_loop(&heartbeat_job_id).await;
            });

            // Process the job
            let result = worker.process_job(&job_id, &job_type).await;
            let duration_ms = start_time.elapsed().as_millis() as i64;

            // Stop heartbeat
            heartbeat_handle.abort();

            // Record execution result
            if let Some(exec) = execution {
                let (status, error) = match &result {
                    Ok(()) => ("success", None),
                    Err(ref e) if e.to_string().starts_with("PAUSED:") => ("paused", None),
                    Err(ref e) if e.to_string() == "CANCELLED" => ("cancelled", None),
                    Err(e) => ("failed", Some(e.to_string())),
                };
                let _ = db::complete_job_execution(
                    &worker.inner.db,
                    exec.id,
                    status,
                    error.as_deref(),
                    duration_ms,
                )
                .await;
            }

            // Handle result and emit SSE events
            match result {
                Ok(()) => {
                    info!(job_id = %job_id, duration_ms, "Job completed successfully");
                    // Emit job completed event
                    worker.inner.events.job_completed(
                        &job_id,
                        &job_type,
                        project_id.as_deref(),
                        project_name.as_deref(),
                    );
                }
                Err(ref e) if e.to_string().starts_with("PAUSED:") => {
                    // Job was paused, don't retry - it will resume when providers are available
                    info!(job_id = %job_id, duration_ms, "Job paused waiting for providers");
                    // Emit job paused event
                    worker.inner.events.job_paused(
                        &job_id,
                        &job_type,
                        project_id.as_deref(),
                        project_name.as_deref(),
                    );
                }
                Err(ref e) if e.to_string() == "CANCELLED" => {
                    // Job was cancelled by user, don't retry
                    info!(job_id = %job_id, duration_ms, "Job cancelled by user");
                }
                Err(e) => {
                    error!(job_id = %job_id, error = %e, "Job processing failed, scheduling retry");
                    // Emit job failed event
                    worker.inner.events.job_failed(
                        &job_id,
                        &job_type,
                        project_id.as_deref(),
                        project_name.as_deref(),
                        &e.to_string(),
                    );
                    // Attempt retry (this handles max retries automatically)
                    let _ = db::retry_job(&worker.inner.db, &job_id, &e.to_string()).await;
                }
            }

            // Decrement active job count
            *worker.inner.active_jobs.write().await -= 1;
            if is_indexing {
                worker.inner.active_indexing_jobs.fetch_sub(1, Ordering::Relaxed);
            }
        });

        Ok(true)
    }

    /// Send periodic heartbeats for a running job.
    async fn heartbeat_loop(&self, job_id: &str) {
        loop {
            sleep(Duration::from_secs(HEARTBEAT_INTERVAL_SECS)).await;

            if !*self.inner.running.read().await {
                break;
            }

            match db::heartbeat_job(&self.inner.db, job_id, &self.inner.worker_id).await {
                Ok(true) => {
                    debug!(job_id, "Heartbeat sent");
                }
                Ok(false) => {
                    // Job no longer owned by us, stop heartbeat
                    warn!(
                        job_id,
                        "Job no longer owned by this worker, stopping heartbeat"
                    );
                    break;
                }
                Err(e) => {
                    warn!(job_id, error = %e, "Failed to send heartbeat");
                }
            }
        }
    }

    /// Check if a job type is a memory-heavy indexing job.
    /// These are serialised (max 1 at a time) to prevent OOM.
    fn is_indexing_job(job_type: &str) -> bool {
        matches!(
            JobType::from_str(job_type),
            Some(JobType::IndexRepo) | Some(JobType::ReindexRepo)
        )
    }

    /// Check if a job type requires LLM/embedding providers.
    fn job_requires_providers(job_type: &JobType) -> bool {
        matches!(
            job_type,
            JobType::IndexRepo
                | JobType::ReindexRepo
                | JobType::IndexHistory
                | JobType::SyncCommits
                | JobType::GenerateSummary
        )
    }

    /// Process a single job.
    /// Returns Ok(()) on success, Err on failure (will trigger retry).
    /// Special case: Returns Err with "PAUSE:" prefix to pause instead of retry.
    async fn process_job(&self, job_id: &str, job_type: &str) -> Result<()> {
        info!(job_id, job_type, worker_id = %self.inner.worker_id, "Processing job");

        // Parse job type
        let parsed_type = JobType::from_str(job_type);

        // Check if this job requires providers and if they're available
        if let Some(ref jt) = parsed_type {
            if Self::job_requires_providers(jt) {
                let providers_ok = *self.inner.providers_available.read().await;
                if !providers_ok {
                    // Double-check by actually testing providers
                    let actually_available = self.check_providers_available().await;
                    *self.inner.providers_available.write().await = actually_available;

                    if !actually_available {
                        warn!(job_id, job_type, "Providers unavailable - pausing job");
                        self.log_job(
                            job_id,
                            LogLevel::Warn,
                            "Paused: LLM/embedding providers not available",
                        )
                        .await?;

                        // Pause the job instead of failing
                        db::pause_job(
                            &self.inner.db,
                            job_id,
                            "LLM/embedding providers not available",
                        )
                        .await?;

                        // Return a special error that the caller can detect
                        return Err(Error::Internal("PAUSED:providers_unavailable".to_string()));
                    }
                }
            }
        }

        // Process based on type
        let result = match parsed_type {
            Some(JobType::IndexRepo) => self.process_index_repo(job_id).await,
            Some(JobType::ReindexRepo) => self.process_reindex_repo(job_id).await,
            Some(JobType::IndexHistory) => self.process_index_history(job_id).await,
            Some(JobType::SyncMetadata) => self.process_sync_metadata(job_id).await,
            Some(JobType::SyncCommits) => self.process_sync_commits(job_id).await,
            Some(JobType::ProcessWebhook) => self.process_webhook(job_id).await,
            Some(JobType::GenerateSummary) => self.process_generate_summary(job_id).await,
            Some(JobType::Custom) => self.process_custom(job_id).await,
            None => {
                warn!(job_id, job_type, "Unknown job type");
                Err(Error::Internal(format!("Unknown job type: {}", job_type)))
            }
        };

        // Mark complete on success (retry handled by caller on error)
        if result.is_ok() {
            db::complete_job(&self.inner.db, job_id, None).await?;
        }

        result
    }

    /// Process webhook job (legacy — webhooks now create IndexRepo jobs directly).
    async fn process_webhook(&self, job_id: &str) -> Result<()> {
        warn!(job_id, "Legacy ProcessWebhook job type — webhooks now create IndexRepo jobs directly");
        self.log_job(
            job_id,
            LogLevel::Warn,
            "Legacy ProcessWebhook job type, no action taken",
        )
        .await?;
        Ok(())
    }

    /// Process summary generation job.
    async fn process_generate_summary(&self, job_id: &str) -> Result<()> {
        let job = db::get_job(&self.inner.db, job_id).await?;

        let payload: serde_json::Value = job
            .payload
            .as_ref()
            .and_then(|p| serde_json::from_str(p).ok())
            .unwrap_or_default();

        info!(job_id, "Generating summary");

        // Extract content to summarize from payload
        let content = payload
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        if content.is_empty() {
            self.log_job(job_id, LogLevel::Warn, "No content provided for summary")
                .await?;
            return Ok(());
        }

        // Get summary type for context
        let summary_type = payload
            .get("summary_type")
            .and_then(|v| v.as_str())
            .unwrap_or("general");

        // Build prompt based on summary type
        let prompt = match summary_type {
            "commit" => format!(
                "Generate a concise summary (2-3 sentences) of this git commit. Focus on what changed and why:\n\n{}",
                content
            ),
            "pr" | "pull_request" => format!(
                "Generate a concise summary (2-3 sentences) of this pull request. Focus on the main changes and their purpose:\n\n{}",
                content
            ),
            "code" => format!(
                "Generate a concise summary (2-3 sentences) of this code. Focus on its purpose and key functionality:\n\n{}",
                content
            ),
            _ => format!(
                "Generate a concise summary (2-3 sentences) of the following:\n\n{}",
                content
            ),
        };

        // Generate summary using LLM (max 500 tokens for concise output)
        match self.inner.llm.complete(&prompt, 500).await {
            Ok(summary) => {
                self.log_job(
                    job_id,
                    LogLevel::Info,
                    &format!(
                        "Generated {} char summary for {}",
                        summary.len(),
                        summary_type
                    ),
                )
                .await?;

                // Store summary in job metadata for retrieval
                let metadata = serde_json::json!({ "summary": summary });
                db::update_job_metadata(&self.inner.db, job_id, &metadata).await?;
            }
            Err(e) => {
                self.log_job(
                    job_id,
                    LogLevel::Error,
                    &format!("Failed to generate summary: {}", e),
                )
                .await?;
                return Err(Error::Internal(format!(
                    "LLM summary generation failed: {}",
                    e
                )));
            }
        }

        Ok(())
    }

    /// Process custom job (payload-driven).
    async fn process_custom(&self, job_id: &str) -> Result<()> {
        let job = db::get_job(&self.inner.db, job_id).await?;

        let payload: serde_json::Value = job
            .payload
            .as_ref()
            .and_then(|p| serde_json::from_str(p).ok())
            .unwrap_or_default();

        info!(job_id, payload = ?payload, "Processing custom job");

        // Custom jobs are entirely payload-driven
        // The payload should contain all necessary information

        self.log_job(job_id, LogLevel::Info, "Custom job processed")
            .await?;
        Ok(())
    }

    /// Process index_repo job - index files from a push event.
    /// Uses local clone for file reading.
    async fn process_index_repo(&self, job_id: &str) -> Result<()> {
        use std::path::PathBuf;

        let job = db::get_job(&self.inner.db, job_id).await?;

        let project_id = job
            .project_id
            .as_ref()
            .ok_or_else(|| Error::Internal("Job missing project_id".to_string()))?;

        // Get project details (project IS the repository now)
        let project = db::get_project(&self.inner.db, project_id).await?;

        info!(
            job_id,
            project = %project.full_name(),
            "Indexing project files from push event"
        );

        // Determine the local path for indexing
        let local_path = if project.is_remote() {
            // For remote projects, use the git_local service to get/create the clone path
            let owner = project.remote_owner.as_deref().unwrap_or("");
            let repo = project.remote_repo.as_deref().unwrap_or("");
            let branch = project.remote_branch.as_deref().unwrap_or("main");
            let access_token = self.resolve_project_token(&project).await?;

            // Get the path where the repo will be cloned
            let clone_path = self.inner.git_local.get_repo_path(&project.slug, owner, repo);

            // Clone if it doesn't exist
            if !clone_path.exists() {
                info!(job_id, project = %project.full_name(), "Cloning project repository locally");

                self.inner
                    .git_local
                    .clone_repo(
                        &project.slug,
                        owner,
                        repo,
                        branch,
                        &access_token,
                        &project.provider,
                    )
                    .await?;
            }

            // Pull latest changes
            if let Err(e) = self
                .inner
                .git_local
                .pull_repo(
                    &clone_path,
                    branch,
                    &access_token,
                    &project.provider,
                )
                .await
            {
                warn!(job_id, error = %e, "Failed to pull latest changes, using existing files");
            }

            clone_path
        } else {
            // For local projects, use the configured root_path
            PathBuf::from(&project.root_path)
        };

        // Extract files from job payload (set by webhook handler)
        let payload: serde_json::Value = job
            .payload
            .as_ref()
            .and_then(|p| serde_json::from_str(p).ok())
            .unwrap_or_default();

        // Get files to index from payload
        let files: Vec<String> = payload
            .get("files")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        // Get files to delete from payload (removed in the push)
        let removed: Vec<String> = payload
            .get("removed")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        // Delete memories for removed files first
        let mut deleted = 0i32;
        for file_path in &removed {
            let memory_id = IndexerService::path_hash(&project.slug, file_path);
            match self
                .inner
                .memory
                .delete(&project.id, &project.slug, &memory_id)
                .await
            {
                Ok(()) => {
                    deleted += 1;
                    info!(job_id, file = %file_path, memory_id = %memory_id, "Deleted memory for removed file");
                }
                Err(Error::NotFound(_)) => {
                    debug!(job_id, file = %file_path, memory_id = %memory_id, "No memory found for removed file (may not have been indexed)");
                }
                Err(e) => {
                    warn!(job_id, file = %file_path, memory_id = %memory_id, error = %e, "Failed to delete memory for removed file");
                }
            }
        }

        let total = files.len();
        let mut indexed = 0i32;
        let mut failed = 0i32;

        for (i, file_path) in files.iter().enumerate() {
            // Check cancellation every 10 files
            if i % 10 == 0 && db::is_job_cancelled(&self.inner.db, job_id).await.unwrap_or(false) {
                self.log_job(job_id, LogLevel::Info, "Job cancelled by user").await?;
                return Err(Error::Internal("CANCELLED".to_string()));
            }

            match self
                .index_file_from_local(&local_path, &project, file_path)
                .await
            {
                Ok(()) => {
                    indexed += 1;
                    debug!(job_id, file = %file_path, "Indexed file");
                }
                Err(e) => {
                    failed += 1;
                    warn!(job_id, file = %file_path, error = %e, "Failed to index file");
                }
            }

            // Update progress
            db::update_job_progress(&self.inner.db, job_id, indexed, failed).await?;

            // Log and emit progress periodically
            if (i + 1) % 10 == 0 || i + 1 == total {
                // Emit SSE progress event
                self.inner.events.job_progress(
                    job_id,
                    "index_repo",
                    Some(&project.id),
                    Some(&project.name),
                    indexed,
                    failed,
                    Some(total as i32),
                );
                debug!(
                    job_id,
                    processed = i + 1,
                    total,
                    indexed,
                    failed,
                    "Index progress"
                );
            }
        }

        // Log completion
        self.log_job(
            job_id,
            LogLevel::Info,
            &format!(
                "Indexed {} files, deleted {} memories from {}",
                total, deleted, project.full_name()
            ),
        )
        .await?;

        Ok(())
    }

    /// Index a single file from local clone.
    async fn index_file_from_local(
        &self,
        local_path: &std::path::Path,
        project: &db::Project,
        file_path: &str,
    ) -> Result<()> {
        use crate::services::IndexerService;
        use sha2::{Digest, Sha256};

        // Skip .fold/ metadata files to prevent feedback loops
        if file_path.starts_with(".fold/") || file_path.starts_with(".fold\\") {
            return Ok(());
        }

        // Skip non-code files
        let lang = IndexerService::detect_language(file_path);
        if lang.is_empty() {
            return Ok(());
        }

        let full_path = local_path.join(file_path);

        // Read file content from local clone
        let content = tokio::fs::read_to_string(&full_path).await.map_err(|e| {
            Error::Internal(format!("Failed to read {}: {}", full_path.display(), e))
        })?;

        // Skip empty files
        if content.trim().is_empty() {
            return Ok(());
        }

        // Skip large files (100KB)
        if content.len() > 100_000 {
            debug!(file = %file_path, size = content.len(), "Skipping large file");
            return Ok(());
        }

        // Generate stable memory ID from path
        let memory_id = IndexerService::path_hash(&project.slug, file_path);

        // Check if memory already exists with the same content hash (skip unchanged files)
        let content_hash = {
            let mut hasher = Sha256::new();
            hasher.update(content.as_bytes());
            hex::encode(hasher.finalize())
        };

        if let Ok(Some(existing_hash)) = self
            .inner
            .memory
            .get_content_hash(&project.id, &memory_id)
            .await
        {
            if existing_hash == content_hash {
                debug!(file = %file_path, "Skipping unchanged file (db hit)");
                return Ok(());
            }
        }

        // Create memory for the file
        let title = file_path.split('/').last().unwrap_or(file_path).to_string();

        let mut metadata = std::collections::HashMap::new();
        metadata.insert(
            "content_hash".to_string(),
            serde_json::Value::String(content_hash.clone()),
        );

        self.inner
            .memory
            .add(
                &project.id,
                &project.slug,
                crate::models::MemoryCreate {
                    id: Some(memory_id),
                    slug: None,
                    memory_type: crate::models::MemoryType::Codebase,
                    content,
                    embedding_content: None,
                    author: Some("system".to_string()),
                    source: Some(crate::models::MemorySource::File),
                    title: Some(title),
                    keywords: vec![],
                    tags: vec![lang.clone(), "code".to_string()],
                    context: None,
                    file_path: Some(file_path.to_string()),
                    language: Some(lang),
                    line_start: None,
                    line_end: None,
                    status: None,
                    assignee: None,
                    metadata,
                    created_at: None,
                    updated_at: None,
                },
                true, // auto_metadata
            )
            .await?;

        debug!(file = %file_path, "Indexed file from local clone");
        Ok(())
    }

    /// Process reindex_repo job - full repository reindex.
    /// Always uses local clone for efficient full-repo indexing.
    async fn process_reindex_repo(&self, job_id: &str) -> Result<()> {
        let job = db::get_job(&self.inner.db, job_id).await?;
        let retry_count = job.retry_count.unwrap_or(0);

        let project_id = job
            .project_id
            .as_ref()
            .ok_or_else(|| Error::Internal("Job missing project_id".to_string()))?;

        // Get project (project IS the repository now)
        let project = db::get_project(&self.inner.db, project_id).await?;

        info!(
            job_id,
            project = %project.full_name(),
            root_path = %project.root_path,
            retry_count,
            "Full project reindex"
        );

        // Clear in-memory file hash cache to force re-indexing all files
        self.inner.indexer.clear_cache(&project.slug).await;

        // Determine the local path for indexing
        let local_path = if project.is_remote() {
            // For remote projects, use the git_local service to get/create the clone path
            let owner = project.remote_owner.as_deref().unwrap_or("");
            let repo = project.remote_repo.as_deref().unwrap_or("");
            let branch = project.remote_branch.as_deref().unwrap_or("main");
            let access_token = self.resolve_project_token(&project).await?;

            // Get the path where the repo will be cloned
            let clone_path = self.inner.git_local.get_repo_path(&project.slug, owner, repo);

            // Clone if it doesn't exist
            if !clone_path.exists() {
                info!(job_id, project = %project.full_name(), "Cloning project repository locally");

                self.inner
                    .git_local
                    .clone_repo(
                        &project.slug,
                        owner,
                        repo,
                        branch,
                        &access_token,
                        &project.provider,
                    )
                    .await?;
            }

            clone_path.to_string_lossy().to_string()
        } else {
            // For local projects, use the configured root_path
            project.root_path.clone()
        };

        self.reindex_from_local(job_id, &project, &local_path, retry_count)
            .await
    }

    /// Reindex using local clone - indexes all files in the project.
    async fn reindex_from_local(
        &self,
        job_id: &str,
        project: &db::Project,
        local_path: &str,
        retry_count: i32,
    ) -> Result<()> {
        use std::path::PathBuf;

        // Log start of reindex to SSE
        self.log_job(
            job_id,
            LogLevel::Info,
            &format!("Starting reindex for {} from {}", project.full_name(), local_path),
        )
        .await?;

        info!(
            job_id,
            project = %project.full_name(),
            path = %local_path,
            "Reindexing from local path"
        );

        let path = PathBuf::from(local_path);

        // Pull latest changes first for remote projects
        if project.is_remote() {
            self.log_job(job_id, LogLevel::Info, "Pulling latest changes from remote")
                .await?;

            let branch = project.remote_branch.as_deref().unwrap_or("main");
            let access_token = self.resolve_project_token(&project).await?;

            if let Err(e) = self
                .inner
                .git_local
                .pull_repo(&path, branch, &access_token, &project.provider)
                .await
            {
                self.log_job(
                    job_id,
                    LogLevel::Warn,
                    &format!("Failed to pull latest changes: {}, using existing files", e),
                )
                .await?;

                warn!(
                    job_id,
                    project = %project.full_name(),
                    error = %e,
                    "Failed to pull latest changes, indexing existing files"
                );
            }
        }

        // Update the HEAD SHA after pulling (if it's a git repo)
        if let Ok(sha) = self.inner.git_local.get_head_sha(&path).await {
            db::update_project_indexed(&self.inner.db, &project.id, Some(&sha)).await?;
            self.log_job(job_id, LogLevel::Info, &format!("Updated HEAD to {}", &sha[..8]))
                .await?;
        }

        // Create a temporary project with the local path set
        // The indexer uses project.root_path for local indexing
        let mut indexed_project = crate::models::Project::new(project.name.clone());
        indexed_project.id = project.id.clone();
        indexed_project.slug = project.slug.clone();
        indexed_project.root_path = Some(local_path.to_string());
        // Disable auto-commit for remote projects to prevent pushing fold/
        // changes back to source repos (GitHub/GitLab).
        if project.is_remote() {
            indexed_project.auto_commit_enabled = Some(false);
        }

        // On retries, reduce concurrency to lower memory pressure.
        // Each retry halves concurrency (min 1) to progressively back off.
        let mut indexer = self.inner.indexer.clone();
        if retry_count > 0 {
            let reduced = 1usize.max(indexer.concurrency_limit() >> retry_count as usize);
            warn!(
                job_id,
                retry_count,
                concurrency = reduced,
                "Reducing indexer concurrency for retry"
            );
            indexer.set_concurrency_limit(reduced);
            self.log_job(
                job_id,
                LogLevel::Info,
                &format!("Retry {}: reduced concurrency to {}", retry_count, reduced),
            )
            .await?;
        }

        self.log_job(job_id, LogLevel::Info, "Scanning files and generating embeddings...")
            .await?;

        // Set up cooperative cancellation: poll DB status every 2 seconds
        let cancel_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_flag_writer = cancel_flag.clone();
        let cancel_db = self.inner.db.clone();
        let cancel_job_id = job_id.to_string();
        let cancel_handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if db::is_job_cancelled(&cancel_db, &cancel_job_id).await.unwrap_or(false) {
                    cancel_flag_writer.store(true, std::sync::atomic::Ordering::Relaxed);
                    break;
                }
            }
        });

        // Use the indexer service for local file indexing
        let result = indexer
            .index_project(
                &indexed_project,
                Some("system"),
                None,
                Some(cancel_flag.clone()),
            )
            .await;

        cancel_handle.abort();

        // Check if we were cancelled
        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
            self.log_job(job_id, LogLevel::Info, "Job cancelled by user").await?;
            return Err(Error::Internal("CANCELLED".to_string()));
        }

        match result
        {
            Ok(result) => {
                self.log_job(
                    job_id,
                    LogLevel::Info,
                    &format!(
                        "Reindex complete: {} files indexed, {} skipped, {} errors",
                        result.indexed_files,
                        result.skipped_files,
                        result.errors
                    ),
                )
                .await?;

                db::update_job_progress(
                    &self.inner.db,
                    job_id,
                    result.indexed_files as i32,
                    result.errors as i32,
                )
                .await?;
            }
            Err(e) => {
                self.log_job(
                    job_id,
                    LogLevel::Error,
                    &format!("Reindex failed: {}", e),
                )
                .await?;
                return Err(e);
            }
        }

        Ok(())
    }

    /// Process index_history job - index commit history.
    async fn process_index_history(&self, job_id: &str) -> Result<()> {
        let job = db::get_job(&self.inner.db, job_id).await?;

        let project_id = job
            .project_id
            .as_ref()
            .ok_or_else(|| Error::Internal("Job missing project_id".to_string()))?;

        // Get project (project IS the repository now)
        let project = db::get_project(&self.inner.db, project_id).await?;

        info!(
            job_id,
            project = %project.full_name(),
            "Indexing commit history"
        );

        // Get remote repo info
        let owner = project.remote_owner.as_deref().ok_or_else(|| {
            Error::Internal("Project has no remote_owner configured".into())
        })?;
        let repo = project.remote_repo.as_deref().ok_or_else(|| {
            Error::Internal("Project has no remote_repo configured".into())
        })?;
        let branch = project.remote_branch.as_deref().unwrap_or("main");
        let access_token = self.resolve_project_token(&project).await?;

        // Get recent commits
        let commits = self
            .inner
            .github
            .get_commits(
                owner,
                repo,
                Some(branch),
                None,
                100,
                &access_token,
            )
            .await
            .map_err(|e| Error::Internal(format!("Failed to get commits: {}", e)))?;

        let total = commits.len();

        for (i, commit) in commits.iter().enumerate() {
            // Check cancellation every 10 commits
            if i % 10 == 0 && db::is_job_cancelled(&self.inner.db, job_id).await.unwrap_or(false) {
                self.log_job(job_id, LogLevel::Info, "Job cancelled by user").await?;
                return Err(Error::Internal("CANCELLED".to_string()));
            }

            // Store commit in database
            // GitHubCommit has: sha, commit (GitHubCommitDetails), author (Option<GitHubUser>)
            let _ = db::create_git_commit(
                &self.inner.db,
                db::CreateGitCommit {
                    id: nanoid::nanoid!(),
                    project_id: project.id.clone(),
                    sha: commit.sha.clone(),
                    message: commit.commit.message.clone(),
                    author_name: Some(commit.commit.author.name.clone()),
                    author_email: Some(commit.commit.author.email.clone()),
                    files_changed: None,
                    insertions: commit.stats.as_ref().map(|s| s.additions),
                    deletions: commit.stats.as_ref().map(|s| s.deletions),
                    committed_at: commit.commit.author.date.clone(),
                },
            )
            .await;

            db::update_job_progress(&self.inner.db, job_id, i as i32 + 1, 0).await?;
        }

        self.log_job(
            job_id,
            LogLevel::Info,
            &format!("Indexed {} commits from {}", total, project.full_name()),
        )
        .await?;

        Ok(())
    }

    /// Process sync_commits job - index commits as memories.
    async fn process_sync_commits(&self, job_id: &str) -> Result<()> {
        let job = db::get_job(&self.inner.db, job_id).await?;

        let project_id = job
            .project_id
            .as_ref()
            .ok_or_else(|| Error::Internal("Job missing project_id".to_string()))?;

        let project = db::get_project(&self.inner.db, project_id).await?;

        // Only works with remote (git-backed) projects
        if !project.is_remote() {
            self.log_job(
                job_id,
                LogLevel::Warn,
                "SyncCommits only works with remote (git-backed) projects",
            )
            .await?;
            return Ok(());
        }

        let owner = project.remote_owner.as_deref().ok_or_else(|| {
            Error::Internal("Project has no remote_owner configured".into())
        })?;
        let repo = project.remote_repo.as_deref().ok_or_else(|| {
            Error::Internal("Project has no remote_repo configured".into())
        })?;
        let branch = project.remote_branch.as_deref().unwrap_or("main");
        let access_token = self.resolve_project_token(&project).await?;

        // Read limit from payload (default 100)
        let payload: serde_json::Value = job
            .payload
            .as_ref()
            .and_then(|p| serde_json::from_str(p).ok())
            .unwrap_or_default();

        let limit = payload
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(100) as u32;

        let since = payload
            .get("since")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        info!(
            job_id,
            project = %project.full_name(),
            limit,
            "Syncing commits as memories"
        );

        self.log_job(
            job_id,
            LogLevel::Info,
            &format!("Fetching up to {} commits from {}", limit, project.full_name()),
        )
        .await?;

        // Fetch commits from GitHub
        let commits = self
            .inner
            .github
            .get_commits(
                owner,
                repo,
                Some(branch),
                since.as_deref(),
                limit,
                &access_token,
            )
            .await
            .map_err(|e| Error::Internal(format!("Failed to fetch commits: {}", e)))?;

        if commits.is_empty() {
            self.log_job(job_id, LogLevel::Info, "No commits found")
                .await?;
            return Ok(());
        }

        db::update_job_progress(&self.inner.db, job_id, 0, 0).await?;

        // Index commits as memories
        let result = self
            .inner
            .commit_indexer
            .index_commits(&project, &commits)
            .await?;

        // Update last_commit_sha to the newest commit
        if let Some(newest) = commits.first() {
            db::update_project_sync(&self.inner.db, &project.id, Some(&newest.sha), None).await?;
        }

        db::update_job_progress(&self.inner.db, job_id, result.indexed as i32, 0).await?;

        self.log_job(
            job_id,
            LogLevel::Info,
            &format!(
                "Commit sync complete: {} indexed, {} skipped (existing), {} filtered (bots/merges) out of {} total",
                result.indexed, result.skipped, result.filtered, result.total
            ),
        )
        .await?;

        Ok(())
    }

    /// Process sync_metadata job - sync project metadata back to the repo.
    ///
    /// This generates Markdown files in `.fold/` directory and pushes them
    /// to the repository as commits from `fold-meta-bot`.
    async fn process_sync_metadata(&self, job_id: &str) -> Result<()> {
        let job = db::get_job(&self.inner.db, job_id).await?;

        let project_id = job
            .project_id
            .as_ref()
            .ok_or_else(|| Error::Internal("Job missing project_id".to_string()))?;

        // Get project (project IS the repository now)
        let project = db::get_project(&self.inner.db, project_id).await?;

        // Never sync metadata back to remote repositories. Metadata sync writes
        // .fold/ files and pushes them, which is only appropriate for local projects.
        if project.is_remote() {
            info!(
                job_id,
                project = %project.full_name(),
                "Skipping metadata sync for remote project"
            );
            self.log_job(
                job_id,
                LogLevel::Info,
                &format!("Skipped metadata sync for remote project {}", project.full_name()),
            )
            .await?;
            return Ok(());
        }

        info!(
            job_id,
            project = %project.full_name(),
            "Syncing project metadata"
        );

        self.log_job(
            job_id,
            LogLevel::Info,
            &format!("Starting metadata sync for {}", project.full_name()),
        )
        .await?;

        // Create metadata sync service using configured repos path
        let work_dir = self.inner.repos_path.join("metadata-sync");
        let metadata_sync = MetadataSyncService::new(self.inner.db.clone(), work_dir);

        // Sync metadata to project repository
        match metadata_sync.sync_project(&project).await {
            Ok(result) => {
                if let Some(ref commit_sha) = result.commit_sha {
                    self.log_job(
                        job_id,
                        LogLevel::Info,
                        &format!(
                            "Synced metadata for {}: {} files created, {} updated (commit: {})",
                            project.full_name(),
                            result.files_created,
                            result.files_updated,
                            &commit_sha[..8]
                        ),
                    )
                    .await?;
                } else {
                    self.log_job(
                        job_id,
                        LogLevel::Info,
                        &format!("No changes to sync for {}", project.full_name()),
                    )
                    .await?;
                }
            }
            Err(e) => {
                self.log_job(
                    job_id,
                    LogLevel::Error,
                    &format!("Failed to sync metadata for {}: {}", project.full_name(), e),
                )
                .await?;
                return Err(e);
            }
        }

        Ok(())
    }

    /// Helper to log job messages and emit SSE events.
    /// Fetches job context from the database for proper SSE event metadata.
    async fn log_job(&self, job_id: &str, level: LogLevel, message: &str) -> Result<()> {
        // Fetch job to get context for SSE event
        let (job_type, project_id, project_name) = match db::get_job(&self.inner.db, job_id).await {
            Ok(job) => {
                let project_name = if let Some(ref pid) = job.project_id {
                    db::get_project(&self.inner.db, pid)
                        .await
                        .ok()
                        .map(|p| p.name)
                } else {
                    None
                };
                (job.job_type, job.project_id, project_name)
            }
            Err(_) => ("unknown".to_string(), None, None),
        };

        self.log_job_with_context(
            job_id,
            &job_type,
            project_id.as_deref(),
            project_name.as_deref(),
            level,
            message,
        )
        .await
    }

    /// Helper to log job messages with full context for SSE.
    async fn log_job_with_context(
        &self,
        job_id: &str,
        job_type: &str,
        project_id: Option<&str>,
        project_name: Option<&str>,
        level: LogLevel,
        message: &str,
    ) -> Result<()> {
        // Store in database
        db::create_job_log(
            &self.inner.db,
            db::CreateJobLog {
                job_id: job_id.to_string(),
                level: level.clone(),
                message: message.to_string(),
                metadata: None,
            },
        )
        .await?;

        // Emit SSE event for admins
        self.inner.events.job_log(
            job_id,
            job_type,
            project_id,
            project_name,
            level.as_str(),
            message,
            None,
        );

        Ok(())
    }

    /// Stop the job worker.
    pub async fn stop(&self) {
        info!("Stopping job worker");
        *self.inner.running.write().await = false;
    }

    /// Get current job worker status.
    pub async fn status(&self) -> JobWorkerStatus {
        JobWorkerStatus {
            running: *self.inner.running.read().await,
            active_jobs: *self.inner.active_jobs.read().await,
            worker_id: self.inner.worker_id.clone(),
        }
    }
}

/// Handle for the running job worker.
pub struct JobWorkerHandle {
    worker: JobWorker,
    _handle: tokio::task::JoinHandle<()>,
}

impl JobWorkerHandle {
    /// Stop the job worker.
    pub async fn stop(self) {
        self.worker.stop().await;
    }
}

/// Job worker status.
#[derive(Debug, Clone, serde::Serialize)]
pub struct JobWorkerStatus {
    pub running: bool,
    pub active_jobs: usize,
    pub worker_id: String,
}

/// Get hostname for worker ID.
fn hostname() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "unknown".to_string())
}
