//! Background job worker for processing indexing tasks.
//!
//! Persistent SQLite-backed job queue with:
//! - Atomic job claiming (prevents duplicate processing)
//! - Priority-based scheduling
//! - Automatic retry with exponential backoff
//! - Stale job recovery
//! - Execution history tracking
//! - Heartbeat to prevent job timeouts

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::sync::{RwLock, Semaphore};
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

use crate::config;
use crate::db::{self, DbPool, JobType, LogLevel};
use crate::error::{Error, Result};
use crate::services::{
    CommitIndexerService, EventBroadcaster, FileTurn, GitHubService, GitLocalService, GuardRequest,
    IndexGuard, IndexJobCheckpoint, IndexPath, IndexerService, LlmRoute, LlmService, MemoryService,
    MetadataSyncService, PrIndexerService, ProviderNeeds, ScopeEstimate, WorkOrigin,
};

/// Poll interval for checking new jobs (seconds)
const POLL_INTERVAL_SECS: u64 = 2;

/// A reindex job reports its progress every ten files, and after any file
/// that finishes this long after the last report.
const PROGRESS_REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// Default maximum jobs of all types to process concurrently.
const DEFAULT_MAX_CONCURRENT_JOBS: usize = 5;

/// How often to send heartbeats (seconds)
const HEARTBEAT_INTERVAL_SECS: u64 = 30;

/// How often to check for stale jobs (seconds)
const STALE_CHECK_INTERVAL_SECS: u64 = 60;

/// How often to check for provider availability and resume paused jobs (seconds)
const PROVIDER_CHECK_INTERVAL_SECS: u64 = 30;

/// Bound on the startup live probe so a slow or hanging provider endpoint
/// cannot delay HTTP server startup or fail container health checks.
const STARTUP_PROBE_TIMEOUT_SECS: u64 = 5;

/// True for the `PAUSED:*` control sentinel that run control and the
/// provider gates raise. Matched on the variant's inner message — the
/// Display form carries an "Internal error: " prefix, so string comparison
/// on `to_string()` silently never matches (paused jobs used to be recorded
/// as failed executions and emitted job_failed events).
fn is_paused_sentinel(e: &Error) -> bool {
    matches!(e, Error::Internal(msg) if msg.starts_with("PAUSED:"))
}

/// True for the `CANCELLED` control sentinel raised by run control.
fn is_cancelled_sentinel(e: &Error) -> bool {
    matches!(e, Error::Internal(msg) if msg == "CANCELLED")
}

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
    events: Arc<EventBroadcaster>,
    running: RwLock<bool>,
    active_jobs: RwLock<usize>,
    /// Permits held for the complete lifetime of memory-heavy indexing jobs.
    indexing_slots: Arc<Semaphore>,
    /// Maximum indexing jobs allowed concurrently (from config)
    max_concurrent_indexing: usize,
    /// Overall job limit. Never lower than the configured indexing limit.
    max_concurrent_jobs: usize,
    worker_id: String,
    /// Tracks whether providers are currently available
    providers_available: RwLock<bool>,
    /// Base path for cloned repositories
    repos_path: PathBuf,
    /// The gate in front of every self-initiated path (issue #54).
    guard: IndexGuard,
    /// The LLM routes whose deferred-work sweep is being refused, so the
    /// reason is logged once per outage rather than once per second.
    resume_refusal_logged: RwLock<HashSet<LlmRoute>>,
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
        events: Arc<EventBroadcaster>,
        repos_path: PathBuf,
        guard: IndexGuard,
    ) -> Self {
        // Generate unique worker ID
        let worker_id = format!("worker-{}-{}", hostname(), nanoid::nanoid!(8));

        let max_concurrent_indexing = config::config().indexing.max_concurrent_indexing;
        let max_concurrent_jobs = DEFAULT_MAX_CONCURRENT_JOBS.max(max_concurrent_indexing);
        let indexer = indexer.with_guard(guard.clone());

        Self {
            inner: Arc::new(JobWorkerInner {
                db,
                memory,
                commit_indexer,
                github,
                git_local,
                indexer,
                llm,
                events,
                running: RwLock::new(false),
                active_jobs: RwLock::new(0),
                indexing_slots: Arc::new(Semaphore::new(max_concurrent_indexing)),
                max_concurrent_indexing,
                max_concurrent_jobs,
                worker_id,
                providers_available: RwLock::new(true),
                repos_path,
                guard,
                resume_refusal_logged: RwLock::new(HashSet::new()),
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
                return crate::services::get_token_for_provider(
                    &self.inner.db,
                    &account,
                    &project.provider,
                )
                .await;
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
            Ok(result) if result.total() > 0 => {
                warn!(
                    retried = result.retried,
                    failed = result.failed,
                    "Recovered orphaned running jobs after restart"
                );
            }
            Ok(_) => {}
            Err(e) => {
                error!(error = %e, "Failed to reset orphaned running jobs");
            }
        }

        // Check initial provider status with a real probe rather than assuming
        // healthy, bounded so a slow provider never stalls server startup.
        let initial_available = match tokio::time::timeout(
            Duration::from_secs(STARTUP_PROBE_TIMEOUT_SECS),
            self.probe_providers_available(),
        )
        .await
        {
            Ok(available) => available,
            Err(_) => {
                warn!(
                    timeout_secs = STARTUP_PROBE_TIMEOUT_SECS,
                    "Initial provider probe timed out; treating providers as unavailable until the check loop succeeds"
                );
                false
            }
        };
        *self.inner.providers_available.write().await = initial_available;
        if !initial_available {
            warn!(
                "LLM/embedding providers not available at startup - indexing jobs needing them will pause until recovery"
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

        // Spawn provider availability check loop
        let provider_worker = self.clone();
        tokio::spawn(async move {
            provider_worker.run_provider_check_loop().await;
        });

        // Projects with their own LLM provider recover in a loop of their own,
        // so a provider that hangs never delays claiming or the default's
        // recovery.
        let project_provider_worker = self.clone();
        tokio::spawn(async move {
            project_provider_worker.run_project_provider_loop().await;
        });

        info!(
            worker_id = %self.inner.worker_id,
            max_concurrent_indexing = self.inner.max_concurrent_indexing,
            max_concurrent_jobs = self.inner.max_concurrent_jobs,
            "Job worker started"
        );

        JobWorkerHandle {
            worker: self.clone(),
            _handle: main_handle,
        }
    }

    /// Run the main processing loop.
    async fn run_loop(&self) {
        let mut last_pause_sweep = Instant::now() - Duration::from_secs(1);
        loop {
            // Check if we should stop
            if !*self.inner.running.read().await {
                info!(worker_id = %self.inner.worker_id, "Job worker stopping");
                break;
            }

            if last_pause_sweep.elapsed() >= Duration::from_secs(1) {
                match self.sweep_due_project_resumes().await {
                    Ok(Some(resumed)) if !resumed.is_empty() => {
                        info!(projects = resumed.len(), "Resumed timed project pauses");
                    }
                    Ok(_) => {}
                    Err(error) => warn!(%error, "Failed to resume timed project pauses"),
                }
                last_pause_sweep = Instant::now();
            }

            // Check active job count
            let active = *self.inner.active_jobs.read().await;
            if active >= self.inner.max_concurrent_jobs {
                debug!(
                    active,
                    max = self.inner.max_concurrent_jobs,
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

    /// The LLM route a job's calls take: its project's, or the server default
    /// for a job without a project. Unreadable means unresolved, never default.
    async fn llm_route_for_job(&self, job_id: &str) -> LlmRoute {
        match db::get_job(&self.inner.db, job_id).await {
            Ok(job) => match job.project_id {
                Some(project_id) => self.inner.llm.route_for_project(&project_id).await,
                None => LlmRoute::ServerDefault,
            },
            Err(error) => {
                warn!(job_id, %error, "Failed to read the job's project");
                LlmRoute::Unresolved
            }
        }
    }

    /// Check if the server's default LLM and embedding providers are
    /// available. Projects on a provider of their own are asked for separately.
    ///
    /// Configuration alone is not availability: during the 2026-09 Gemini
    /// billing outage every provider was configured yet returned 403 for a
    /// day (issue #39). When a breaker is open, only a live probe may
    /// report recovery — otherwise paused jobs would flap between resume
    /// and re-pause on optimism alone.
    ///
    /// Delegated to the index guard (issue #54) so this loop, the claim
    /// gate and every self-initiated call site share one cached answer: a
    /// dead provider is asked once per 30 s for the whole process, not
    /// once per caller.
    async fn check_providers_available(&self) -> bool {
        self.inner
            .guard
            .providers_healthy(ProviderNeeds::EmbeddingAndLlm, &LlmRoute::ServerDefault)
            .await
    }

    /// Actively probe embedding and LLM providers on startup so
    /// `providers_available` begins from a real answer rather than `true`.
    async fn probe_providers_available(&self) -> bool {
        self.inner
            .guard
            .probe_providers_live(ProviderNeeds::EmbeddingAndLlm)
            .await
    }

    /// Un-pause provider-blocked jobs, but only on a live guard Allow for
    /// [`IndexPath::BreakerRecovery`] (issue #54).
    ///
    /// `Ok(None)` means the guard refused: the jobs stay paused. A resume
    /// restarts real indexing, so it must rest on an answer from the
    /// provider, not on the breaker's optimism window — a resume decided
    /// by optimism flaps the whole queue between resume and re-pause every
    /// interval, which is how one tenant paid a skip-scan on every restart.
    async fn resume_paused_jobs_if_recovered(&self) -> Result<Option<u64>> {
        self.resume_paused_jobs_on(None).await
    }

    /// The same for the projects on one LLM provider (`None` for the server's
    /// default), so each account's jobs wait only for that account.
    async fn resume_paused_jobs_on(&self, llm_provider_id: Option<&str>) -> Result<Option<u64>> {
        let route = LlmRoute::from_provider_id(llm_provider_id.map(String::from));
        let verdict = self
            .inner
            .guard
            .check(
                GuardRequest::self_initiated(
                    IndexPath::BreakerRecovery,
                    ScopeEstimate::incremental(),
                    ProviderNeeds::EmbeddingAndLlm,
                )
                .on_llm_route(route.clone()),
            )
            .await;
        if let Some(reason) = verdict.refusal() {
            debug!(
                code = reason.code.as_str(),
                "Paused jobs stay paused: {}", reason.detail
            );
            return Ok(None);
        }
        if self.inner.guard.is_llm_canary_mode(&route).await {
            return db::resume_one_paused_job(&self.inner.db, llm_provider_id)
                .await
                .map(Some);
        }
        db::resume_paused_jobs(&self.inner.db, llm_provider_id)
            .await
            .map(Some)
    }

    /// Resume the paused jobs of projects that name their own LLM provider,
    /// whatever the state of the server's default. The providers are asked side
    /// by side, so one that hangs doesn't hold up another's projects.
    /// Returns true when at least one of them still doesn't answer.
    async fn resume_paused_jobs_on_project_providers(&self) -> Result<bool> {
        let providers = db::list_paused_job_llm_providers(&self.inner.db).await?;
        let mut checks = Vec::with_capacity(providers.len());
        for provider_id in &providers {
            checks.push(self.resume_paused_jobs_on(Some(provider_id.as_str())));
        }
        let results = futures::future::join_all(checks).await;
        let mut still_waiting = false;
        for result in results {
            match result? {
                Some(count) if count > 0 => {
                    info!(
                        count,
                        "Resumed jobs of projects with their own LLM provider"
                    );
                }
                Some(_) => {}
                None => still_waiting = true,
            }
        }
        Ok(still_waiting)
    }

    /// Un-pause embedding-only jobs (`heal_embeddings`, `sync_commits`) when
    /// embeddings are healthy even if no LLM provider is available.
    async fn resume_paused_embedding_only_jobs_if_recovered(&self) -> Result<Option<u64>> {
        let verdict = self
            .inner
            .guard
            .check(GuardRequest::self_initiated(
                IndexPath::BreakerRecovery,
                ScopeEstimate::incremental(),
                ProviderNeeds::Embedding,
            ))
            .await;
        if verdict.refusal().is_some() {
            return Ok(None);
        }
        db::resume_paused_embedding_only_jobs(&self.inner.db)
            .await
            .map(Some)
    }

    /// Make deferred project work runnable again, once per sweep.
    ///
    /// Guarded (issue #54) because a resume is the start of real indexing:
    /// resuming a queue into a dead provider only re-pauses it, one job at
    /// a time, each paying its scan first. The check is made HERE, once
    /// for the sweep — never per project and never inside the sweep's
    /// transaction, where a probe would hold a database lock open across a
    /// network call.
    ///
    /// Covers the projects on the server's default providers. The others wait
    /// for their own: see [`Self::sweep_due_project_resumes_on_project_providers`].
    async fn sweep_due_project_resumes(&self) -> Result<Option<Vec<db::ProjectResumeResult>>> {
        self.sweep_due_project_resumes_on(None).await
    }

    /// End the expired timed pauses of projects that name their own LLM
    /// provider, asking the providers side by side. Never call it from the claim
    /// loop: it can wait for a provider that hangs.
    async fn sweep_due_project_resumes_on_project_providers(
        &self,
    ) -> Result<Vec<db::ProjectResumeResult>> {
        let providers = db::list_due_project_llm_providers(&self.inner.db).await?;
        let mut checks = Vec::with_capacity(providers.len());
        for provider_id in &providers {
            checks.push(self.sweep_due_project_resumes_on(Some(provider_id.as_str())));
        }
        let results = futures::future::join_all(checks).await;
        let mut resumed = Vec::new();
        for result in results {
            resumed.extend(result?.unwrap_or_default());
        }
        Ok(resumed)
    }

    async fn sweep_due_project_resumes_on(
        &self,
        llm_provider_id: Option<&str>,
    ) -> Result<Option<Vec<db::ProjectResumeResult>>> {
        let route = LlmRoute::from_provider_id(llm_provider_id.map(String::from));
        let verdict = self
            .inner
            .guard
            .check(
                GuardRequest::self_initiated(
                    IndexPath::DeferredWorkResume,
                    ScopeEstimate::incremental(),
                    ProviderNeeds::EmbeddingAndLlm,
                )
                .on_llm_route(route.clone()),
            )
            .await;
        if let Some(reason) = verdict.refusal() {
            if self.inner.resume_refusal_logged.write().await.insert(route) {
                warn!(
                    code = reason.code.as_str(),
                    "Timed project pauses stay paused: {}. The sweep resumes when the provider does",
                    reason.detail
                );
            }
            return Ok(None);
        }
        self.inner
            .resume_refusal_logged
            .write()
            .await
            .remove(&route);
        db::resume_due_projects(&self.inner.db, llm_provider_id, 100)
            .await
            .map(Some)
    }

    /// Recover projects that name their own LLM provider: expired timed pauses
    /// every second, as in the claim loop, and provider-paused jobs every
    /// [`PROVIDER_CHECK_INTERVAL_SECS`], as in the default's check loop.
    async fn run_project_provider_loop(&self) {
        let mut last_recovery: Option<Instant> = None;
        while *self.inner.running.read().await {
            match self.sweep_due_project_resumes_on_project_providers().await {
                Ok(resumed) if !resumed.is_empty() => {
                    info!(projects = resumed.len(), "Resumed timed project pauses");
                }
                Ok(_) => {}
                Err(error) => warn!(%error, "Failed to resume timed project pauses"),
            }

            let recovery_due = last_recovery
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(PROVIDER_CHECK_INTERVAL_SECS));
            if recovery_due {
                match self.resume_paused_jobs_on_project_providers().await {
                    // Embedding-only jobs don't need the LLM that is down.
                    Ok(true) => {
                        if let Err(e) = self.resume_paused_embedding_only_jobs_if_recovered().await
                        {
                            error!(error = %e, "Failed to resume paused embedding-only jobs");
                        }
                    }
                    Ok(false) => {}
                    Err(e) => error!(error = %e, "Failed to resume jobs on project LLM providers"),
                }
                last_recovery = Some(Instant::now());
            }

            sleep(Duration::from_secs(1)).await;
        }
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

            // Resume provider-blocked jobs whenever providers are available,
            // not only on the unavailable→available transition. A restart
            // during an outage (or an outage that ends while fold is down)
            // initialises the flag to true, so the transition never fires
            // and paused jobs would strand forever. resume_paused_jobs only
            // touches rows blocked on provider_unavailable and is a no-op
            // UPDATE when none exist, so running it every cycle is cheap.
            if now_available {
                if !was_available {
                    info!("LLM/embedding providers are now available - resuming paused jobs");
                    // Emit provider available events
                    self.inner
                        .events
                        .provider_status_changed("llm", "all", true);
                    self.inner
                        .events
                        .provider_status_changed("embedding", "all", true);
                }
                match self.resume_paused_jobs_if_recovered().await {
                    Ok(Some(count)) => {
                        if count > 0 {
                            info!(count, "Resumed provider-blocked jobs");
                        }
                    }
                    Ok(None) => {}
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

            // Even while LLM providers remain down, embedding-only jobs
            // (heal_embeddings, sync_commits) resume once embeddings answer.
            if !now_available
                && self
                    .inner
                    .guard
                    .providers_healthy(ProviderNeeds::Embedding, &LlmRoute::ServerDefault)
                    .await
            {
                match self.resume_paused_embedding_only_jobs_if_recovered().await {
                    Ok(Some(count)) if count > 0 => {
                        info!(count, "Resumed provider-blocked embedding-only jobs");
                    }
                    Ok(_) => {}
                    Err(e) => {
                        error!(error = %e, "Failed to resume paused embedding-only jobs");
                    }
                }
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

    /// Atomically claim a job and process it.
    ///
    /// Limits concurrent indexing jobs to `max_concurrent_indexing` (default 2,
    /// configurable via `JOB_MAX_CONCURRENT_INDEXING`). When the indexing slots
    /// are full, only lightweight (non-indexing) jobs will be claimed.
    async fn claim_and_process(&self) -> Result<bool> {
        // Reserve the slot before claiming. Holding the permit for the entire
        // task makes the configured limit an invariant, including for jobs
        // created by file watchers and external change notifications.
        let available_indexing_permit = self.inner.indexing_slots.clone().try_acquire_owned().ok();

        let job = if available_indexing_permit.is_none() {
            // All indexing slots are occupied, so only claim lightweight jobs.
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

        // The general claim path is only used after reserving a permit, so an
        // indexing job cannot start without holding one.
        let is_indexing = Self::is_indexing_job(&job.job_type);
        let indexing_permit = if is_indexing {
            Some(
                available_indexing_permit
                    .expect("indexing job claimed without an indexing-slot permit"),
            )
        } else {
            drop(available_indexing_permit);
            None
        };

        // Spawn job processing (don't block the loop)
        let worker = self.clone();
        let job_id = job.id.clone();
        let job_type = job.job_type.clone();
        let project_id = job.project_id.clone();
        let retry_count = job.retry_count.unwrap_or(0);

        if is_indexing {
            let active_indexing =
                self.inner.max_concurrent_indexing - self.inner.indexing_slots.available_permits();
            info!(
                job_id,
                active_indexing,
                max_concurrent_indexing = self.inner.max_concurrent_indexing,
                "Indexing slot acquired"
            );
        }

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
                    Err(e) if is_paused_sentinel(e) => ("paused", None),
                    Err(e) if is_cancelled_sentinel(e) => ("cancelled", None),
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
                Err(ref e) if is_paused_sentinel(e) => {
                    // Paused jobs retain identity and are resumed by their owning condition.
                    info!(job_id = %job_id, duration_ms, reason = %e, "Job paused");
                    // Emit job paused event
                    worker.inner.events.job_paused(
                        &job_id,
                        &job_type,
                        project_id.as_deref(),
                        project_name.as_deref(),
                    );
                }
                Err(ref e) if is_cancelled_sentinel(e) => {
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
                    // A cancel can land while the attempt is failing — never
                    // overwrite 'cancelled' with a retry (the job would
                    // resurrect and run alongside its replacement).
                    match db::get_job(&worker.inner.db, &job_id).await {
                        Ok(j) if j.status == "cancelled" => {
                            info!(job_id = %job_id, "Job was cancelled during the attempt, not retrying");
                        }
                        _ => {
                            // Attempt retry (this handles max retries automatically)
                            let _ = db::retry_job_owned(
                                &worker.inner.db,
                                &job_id,
                                &worker.inner.worker_id,
                                &e.to_string(),
                            )
                            .await;
                        }
                    }
                }
            }

            // Decrement the overall count, then release the indexing permit.
            *worker.inner.active_jobs.write().await -= 1;
            if indexing_permit.is_some() {
                let active_before_release = worker.inner.max_concurrent_indexing
                    - worker.inner.indexing_slots.available_permits();
                debug!(
                    job_id,
                    active_indexing = active_before_release.saturating_sub(1),
                    max_concurrent_indexing = worker.inner.max_concurrent_indexing,
                    "Indexing slot released"
                );
            }
            drop(indexing_permit);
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
    /// These are limited to `max_concurrent_indexing` at a time to prevent OOM.
    fn is_indexing_job(job_type: &str) -> bool {
        matches!(
            JobType::from_str(job_type),
            Some(JobType::IndexRepo) | Some(JobType::ReindexRepo)
        )
    }

    /// Provider requirements enforced at the claim gate before a job runs.
    ///
    /// File-indexing jobs (`IndexRepo`, `ReindexRepo`), PR jobs (trivial PRs
    /// and metadata-only refreshes need no LLM), and embedding-only jobs
    /// (`SyncCommits`, `HealEmbeddings`) gate on embeddings here: when only the
    /// LLM is down, work that needs no LLM still completes, while any item that
    /// does need the summariser stops immediately on `Error::LlmUnavailable`
    /// and pauses the job `provider_unavailable`.
    fn job_claim_provider_needs(job_type: &JobType) -> Option<ProviderNeeds> {
        match job_type {
            JobType::IndexRepo
            | JobType::ReindexRepo
            | JobType::SyncCommits
            | JobType::HealEmbeddings
            | JobType::AnalyzePullRequest
            | JobType::SyncPullRequests => Some(ProviderNeeds::Embedding),
            JobType::IndexHistory | JobType::GenerateSummary => {
                Some(ProviderNeeds::EmbeddingAndLlm)
            }
            JobType::SyncMetadata | JobType::ProcessWebhook | JobType::Custom => None,
        }
    }

    /// Stop at a durable item boundary when cancellation or project pause wins.
    async fn check_run_control(&self, job_id: &str) -> Result<()> {
        match db::job_run_control(&self.inner.db, job_id).await? {
            db::JobRunControl::Continue => Ok(()),
            db::JobRunControl::Cancelled => Err(Error::Internal("CANCELLED".to_owned())),
            db::JobRunControl::ProjectPaused => {
                if db::pause_job_for_project(&self.inner.db, job_id, &self.inner.worker_id)
                    .await?
                    .is_some()
                {
                    self.log_job(job_id, LogLevel::Info, "Indexing paused by project")
                        .await?;
                    Err(Error::Internal("PAUSED:project".to_owned()))
                } else {
                    // Cancellation or resume may have won after the read.
                    match db::job_run_control(&self.inner.db, job_id).await? {
                        db::JobRunControl::Continue => Ok(()),
                        db::JobRunControl::Cancelled => {
                            Err(Error::Internal("CANCELLED".to_owned()))
                        }
                        db::JobRunControl::ProjectPaused => {
                            Err(Error::Internal("PAUSED:project".to_owned()))
                        }
                    }
                }
            }
        }
    }

    /// Process a single job.
    /// Returns Ok(()) on success, Err on failure (will trigger retry).
    /// Special case: returns an error with a `PAUSED:` prefix to avoid retrying.
    pub async fn process_job(&self, job_id: &str, job_type: &str) -> Result<()> {
        info!(job_id, job_type, worker_id = %self.inner.worker_id, "Processing job");

        self.check_run_control(job_id).await?;

        // Parse job type
        let parsed_type = JobType::from_str(job_type);

        // Check if this job requires providers and if they're available
        if let Some(needs) = parsed_type
            .as_ref()
            .and_then(Self::job_claim_provider_needs)
        {
            let providers_ok = *self.inner.providers_available.read().await;
            if !providers_ok {
                // Double-check by asking the guard for the providers this job
                // actually needs up front.
                let route = self.llm_route_for_job(job_id).await;
                let actually_available = self.inner.guard.providers_healthy(needs, &route).await;
                // The flag stands for the server's default providers only.
                if needs == ProviderNeeds::EmbeddingAndLlm && route == LlmRoute::ServerDefault {
                    *self.inner.providers_available.write().await = actually_available;
                }

                if !actually_available {
                    warn!(job_id, job_type, "Providers unavailable - pausing job");
                    self.log_job(
                        job_id,
                        LogLevel::Warn,
                        "Paused: LLM/embedding providers not available",
                    )
                    .await?;

                    // Pause the job instead of failing
                    let paused = db::pause_job_owned(
                        &self.inner.db,
                        job_id,
                        &self.inner.worker_id,
                        "LLM/embedding providers not available",
                    )
                    .await?;

                    if paused.is_none() {
                        return self.check_run_control(job_id).await;
                    }

                    // Return a special error that the caller can detect
                    return Err(Error::Internal("PAUSED:providers_unavailable".to_string()));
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
            Some(JobType::HealEmbeddings) => self.process_heal_embeddings(job_id).await,
            Some(JobType::AnalyzePullRequest) => self.process_analyze_pull_request(job_id).await,
            Some(JobType::SyncPullRequests) => self.process_sync_pull_requests(job_id).await,
            Some(JobType::Custom) => self.process_custom(job_id).await,
            None => {
                warn!(job_id, job_type, "Unknown job type");
                Err(Error::Internal(format!("Unknown job type: {}", job_type)))
            }
        };

        // A sustained embedding outage is not a job failure: the work is
        // durable up to the stall and resumes exactly where it left off.
        // Pause the job (same shape as the claim-time provider gate) so the
        // provider check loop auto-resumes it once a live probe succeeds,
        // instead of burning bounded retries against a dead provider.
        // A sustained provider outage (embedding or LLM) is not a job failure:
        // completed items stay durable and resume where they left off. Pause
        // the job (`provider_unavailable`, zero retries spent) so the 30s
        // provider check loop auto-resumes it once a live probe succeeds.
        let result = match result {
            Err(e) if matches!(e, Error::EmbeddingUnavailable(_)) => {
                warn!(job_id, job_type, error = %e, "Embedding provider unavailable - pausing job");
                self.log_job(
                    job_id,
                    LogLevel::Warn,
                    &format!(
                        "Paused: {}. The job resumes automatically when the provider recovers.",
                        e
                    ),
                )
                .await?;

                *self.inner.providers_available.write().await = false;

                let paused = db::pause_job_owned(
                    &self.inner.db,
                    job_id,
                    &self.inner.worker_id,
                    &e.to_string(),
                )
                .await?;

                if paused.is_none() {
                    // Lost ownership or a cancel raced the pause; let run
                    // control decide the terminal state.
                    self.check_run_control(job_id).await?;
                }

                Err(Error::Internal("PAUSED:providers_unavailable".to_string()))
            }
            Err(e) if matches!(e, Error::LlmUnavailable(_)) => {
                warn!(job_id, job_type, error = %e, "LLM provider unavailable - pausing job");
                // Confirm with a live probe through the guard. When the probe
                // fails (401/403/500/offline), mark providers unavailable so
                // the recovery loop waits for a live 200 before resuming even
                // on the very first error. When the probe already passes
                // (transient blip, or a router that answers 1-token probes but
                // fails real calls), pause this job without marking the whole
                // queue down so other jobs keep moving and the 30s loop
                // retries this job without spending retry budget.
                // A project's own provider never marks the queue down: only
                // that project's jobs depend on it.
                let route = self.llm_route_for_job(job_id).await;
                let probe_ok = self.inner.guard.probe_llm_after_failure(&route).await;
                if !probe_ok && route == LlmRoute::ServerDefault {
                    *self.inner.providers_available.write().await = false;
                }

                self.log_job(
                    job_id,
                    LogLevel::Warn,
                    &format!(
                        "Paused: {}. The job resumes automatically when the provider recovers.",
                        e
                    ),
                )
                .await?;

                let paused = db::pause_job_owned(
                    &self.inner.db,
                    job_id,
                    &self.inner.worker_id,
                    &e.to_string(),
                )
                .await?;

                if paused.is_none() {
                    self.check_run_control(job_id).await?;
                }

                Err(Error::Internal("PAUSED:providers_unavailable".to_string()))
            }
            other => other,
        };

        // Mark complete on success (retry handled by caller on error)
        if result.is_ok() {
            self.check_run_control(job_id).await?;
            if db::complete_project_job_owned(&self.inner.db, job_id, &self.inner.worker_id, None)
                .await?
                .is_none()
            {
                return match self.check_run_control(job_id).await {
                    Err(stop) => Err(stop),
                    Ok(()) => Err(Error::Internal("CANCELLED".to_owned())),
                };
            }
        }

        result
    }

    /// Process heal_embeddings: rebuild one project's missing vectors in
    /// place from stored content, without the summariser (issue #42). The
    /// scan that queued this job recorded what it expected to find in the
    /// payload; the outcome is written to the job's result, progress and
    /// log so an operator can see what ran and what it cost.
    async fn process_heal_embeddings(&self, job_id: &str) -> Result<()> {
        let job = db::get_job(&self.inner.db, job_id).await?;
        if job.status == "cancelled" {
            info!(job_id, "Job was cancelled before execution, skipping");
            return Ok(());
        }
        let project_id = job
            .project_id
            .clone()
            .ok_or_else(|| Error::Internal("Job missing project_id".to_string()))?;
        let project = db::get_project(&self.inner.db, &project_id).await?;
        self.check_run_control(job_id).await?;

        let expected = job
            .payload
            .as_deref()
            .and_then(|p| serde_json::from_str::<serde_json::Value>(p).ok())
            .unwrap_or_default();
        let count = |key: &str| expected.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
        // A heal queued by `POST /projects/:id/heal` is a person asking;
        // one queued by the startup scan is fold asking itself. Only the
        // second is bound by the self-initiated size limit — otherwise a
        // project with more than the bound's worth of vectorless rows
        // could never be repaired at all (issue #54).
        let work_origin = match expected.get("requested_via").and_then(|v| v.as_str()) {
            Some("api") => WorkOrigin::OperatorRequest,
            _ => WorkOrigin::SelfInitiated,
        };
        let origin = match expected.get("missing_rows").and_then(|v| v.as_u64()) {
            Some(rows) => format!(
                "{} rows without a vector across {} files at scan time",
                rows,
                count("files_affected")
            ),
            None => "on-demand request, scanning now".to_string(),
        };
        self.log_job(
            job_id,
            LogLevel::Info,
            &format!(
                "Heal: rebuilding vectors in place for {} ({}). Embeddings only, no LLM calls.",
                project.name, origin
            ),
        )
        .await?;

        // Ask before the scan (issue #54). The heal asks again once it
        // knows the real row count; both share the guard's cached probe,
        // so this costs nothing extra and saves a vector-store scan when
        // the provider is already known to be down.
        let precheck = self
            .inner
            .guard
            .check(
                GuardRequest::self_initiated(
                    IndexPath::HealJob,
                    ScopeEstimate::Rows {
                        rows: count("missing_rows"),
                    },
                    ProviderNeeds::Embedding,
                )
                .with_origin(work_origin)
                .for_project(&project.id, &project.slug),
            )
            .await;
        if let Some(reason) = precheck.refusal() {
            // A refusal is a normal outcome, not a failure: returning Err
            // here would reach the retry path and burn this job's bounded
            // retries against a provider that is down.
            self.log_job(
                job_id,
                LogLevel::Warn,
                &reason.job_log_message("the in-place vector heal"),
            )
            .await?;
            return Ok(());
        }

        let progress = {
            let db = self.inner.db.clone();
            let events = self.inner.events.clone();
            let jid = job_id.to_string();
            let pid = project.id.clone();
            let pname = project.name.clone();
            move |processed: u64, failed: u64| {
                let db = db.clone();
                let events = events.clone();
                let jid = jid.clone();
                let pid = pid.clone();
                let pname = pname.clone();
                tokio::spawn(async move {
                    let _ =
                        db::update_job_progress(&db, &jid, processed as i32, failed as i32).await;
                    events.job_progress(
                        &jid,
                        "heal_embeddings",
                        Some(&pid),
                        Some(&pname),
                        processed as i32,
                        failed as i32,
                        None,
                    );
                });
            }
        };

        // EmbeddingUnavailable propagates so process_job pauses the job.
        // The heal stops between rows on a cancel or a project pause; the
        // run-control check then makes the job cancelled or paused. If the
        // project was resumed in between, heal again: the rescan skips the
        // rows that already have vectors.
        let mut progress = progress;
        let report = loop {
            let report = self
                .inner
                .memory
                .heal_project_embeddings(
                    &self.inner.guard,
                    work_origin,
                    &project.id,
                    job_id,
                    &mut progress,
                )
                .await?;
            if !report.interrupted {
                break report;
            }
            self.check_run_control(job_id).await?;
        };

        // The guard refused once it saw the real row count. Record the
        // reason and complete: nothing was spent, and a heal that is
        // above the self-initiated bound is waiting for a person, not for
        // a retry.
        if let Some(reason) = report.guard_refusal.as_ref() {
            let result = serde_json::to_value(&report).unwrap_or_else(|_| serde_json::json!({}));
            if let Err(e) = db::set_job_result(&self.inner.db, job_id, &result).await {
                warn!(job_id, error = %e, "Failed to store heal result on job");
            }
            self.log_job(
                job_id,
                LogLevel::Warn,
                &reason.job_log_message(&format!(
                    "the in-place vector heal of {} rows",
                    report.rows_missing
                )),
            )
            .await?;
            return Ok(());
        }

        db::update_job_progress_with_total(
            &self.inner.db,
            job_id,
            (report.reembedded + report.deferred) as i32,
            report.failed as i32,
            report.rows_missing as i32,
        )
        .await?;
        let mut result = serde_json::to_value(&report).unwrap_or_else(|_| serde_json::json!({}));
        // What the heal's embedding calls cost, from the job's usage
        // totals: provider-counted where the provider returns counts,
        // otherwise Fold's estimate, and labelled as such.
        let usage = match db::get_job_token_usage(&self.inner.db, &project.id, job_id).await {
            Ok(usage) => Some(usage),
            Err(e) => {
                warn!(job_id, error = %e, "Failed to read heal token usage");
                None
            }
        };
        if let (Some(usage), Some(object)) = (usage.as_ref(), result.as_object_mut()) {
            object.insert("usage".to_string(), heal_usage_json(usage));
        }
        if let Err(e) = db::set_job_result(&self.inner.db, job_id, &result).await {
            warn!(job_id, error = %e, "Failed to store heal result on job");
        }

        self.log_job(
            job_id,
            LogLevel::Info,
            &format!(
                "Heal complete: {} of {} vectors rebuilt in place; {} rows in {} files deferred to the next index pass (file changed or unreadable); {} failed",
                report.reembedded,
                report.rows_missing,
                report.deferred,
                report.files_deferred,
                report.failed
            ),
        )
        .await?;
        if let Some(usage) = usage.as_ref() {
            self.log_job(job_id, LogLevel::Info, &heal_usage_log_line(usage))
                .await?;
        }

        // Changed files need a real index pass. A non-forced reindex touches
        // only what change detection flags, so its cost is the changed
        // files, not the project.
        if report.files_deferred > 0 {
            // Issue #54: this is fold queueing indexing work for itself.
            // The pass is change-detected, but its size is the deferred
            // files, and the summariser is involved — so it needs both
            // providers and stays under the self-initiated bound.
            let verdict = self
                .inner
                .guard
                .check(
                    GuardRequest::self_initiated(
                        IndexPath::HealDeferredReindex,
                        ScopeEstimate::Rebuild {
                            rebuild_files: report.files_deferred,
                        },
                        ProviderNeeds::EmbeddingAndLlm,
                    )
                    .for_project(&project.id, &project.slug),
                )
                .await;
            if let Some(reason) = verdict.refusal() {
                self.log_job(
                    job_id,
                    LogLevel::Warn,
                    &reason.job_log_message(&format!(
                        "the follow-on reindex of {} deferred files",
                        report.files_deferred
                    )),
                )
                .await?;
                return Ok(());
            }
            let reindex = db::CreateJob::new(crate::models::new_id(), JobType::ReindexRepo)
                .with_project(project.id.clone());
            match db::create_project_job_deduplicated(&self.inner.db, reindex).await {
                Ok(_) => {
                    self.log_job(
                        job_id,
                        LogLevel::Info,
                        &format!(
                            "Queued a change-detected reindex for {} deferred files",
                            report.files_deferred
                        ),
                    )
                    .await?
                }
                Err(e) => {
                    self.log_job(
                        job_id,
                        LogLevel::Warn,
                        &format!("Failed to queue reindex for deferred files: {}", e),
                    )
                    .await?
                }
            }
        }

        if report.failed > 0 && report.reembedded == 0 && report.deferred == 0 {
            return Err(Error::Internal(format!(
                "Heal: all {} rows failed to re-embed",
                report.failed
            )));
        }
        Ok(())
    }

    /// Process webhook job (legacy — webhooks now create IndexRepo jobs directly).
    async fn process_webhook(&self, job_id: &str) -> Result<()> {
        warn!(
            job_id,
            "Legacy ProcessWebhook job type — webhooks now create IndexRepo jobs directly"
        );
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

        let input_hash = hex::encode(Sha256::digest(prompt.as_bytes()));
        let stored_result = job
            .result
            .as_deref()
            .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok());
        if stored_result.as_ref().is_some_and(|value| {
            value.get("_input_hash").and_then(|hash| hash.as_str()) == Some(input_hash.as_str())
                && value
                    .get("summary")
                    .and_then(|summary| summary.as_str())
                    .is_some()
        }) {
            self.log_job(
                job_id,
                LogLevel::Info,
                "Reusing summary completed by an earlier attempt",
            )
            .await?;
            return Ok(());
        }

        // Generate summary using LLM (max 500 tokens for concise output). Global jobs remain
        // deliberately unattributed; project jobs always use their canonical project ID.
        self.check_run_control(job_id).await?;
        let summary_result = match job.project_id.as_deref() {
            Some(project_id) => {
                self.inner
                    .llm
                    .complete_for_project(project_id, &prompt, 500)
                    .await
            }
            None => self.inner.llm.complete(&prompt, 500).await,
        };
        match summary_result {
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
                let metadata = serde_json::json!({
                    "summary": summary,
                    "_input_hash": input_hash,
                });
                db::update_job_metadata(&self.inner.db, job_id, &metadata).await?;
                db::record_job_item_checkpoint(
                    &self.inner.db,
                    job_id,
                    "summary",
                    summary_type,
                    metadata["_input_hash"].as_str().unwrap_or_default(),
                )
                .await?;
            }
            Err(e) if matches!(e, Error::LlmUnavailable(_)) => {
                return Err(e);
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

            // Ensure the repo is cloned locally. clone_repo handles all cases:
            // missing directory, empty directory (from eager creation), and
            // existing valid repo (pulls instead).
            let clone_path = self
                .inner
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

        // Delete all memories (sentinel + chunks) for removed files
        let mut deleted = 0i32;
        for file_path in &removed {
            self.check_run_control(job_id).await?;
            match self
                .inner
                .memory
                .delete_by_file_path(&project.id, &project.slug, file_path)
                .await
            {
                Ok(count) if count > 0 => {
                    deleted += count as i32;
                    info!(job_id, file = %file_path, memories = count, "Deleted memories for removed file");
                }
                Ok(_) => {
                    debug!(job_id, file = %file_path, "No memories found for removed file (may not have been indexed)");
                }
                Err(e) => {
                    warn!(job_id, file = %file_path, error = %e, "Failed to delete memories for removed file");
                }
            }
        }

        // Build a models::Project for the indexer (same pattern as reindex_from_local)
        let mut indexed_project = crate::models::Project::new(project.name.clone());
        indexed_project.id = project.id.clone();
        indexed_project.slug = project.slug.clone();
        indexed_project.root_path = Some(local_path.to_string_lossy().to_string());
        // Copy include/exclude patterns so the indexer respects them (keep raw JSON strings)
        indexed_project.index_patterns = project.index_patterns.clone();
        indexed_project.ignore_patterns = project.ignore_patterns.clone();
        // Without this the indexer would fall back to the server default
        // and re-skip files the project deliberately raised its cap for.
        indexed_project.max_file_bytes = project.max_file_bytes;
        if project.is_remote() {
            indexed_project.auto_commit_enabled = Some(false);
        }

        // Filter webhook files against include/exclude patterns
        let effective_ignore = project.effective_ignore_patterns();
        let index_pats = project.index_patterns_vec();
        let files: Vec<String> = files
            .into_iter()
            .filter(|f| {
                let rel = f.replace('\\', "/");
                // Must match at least one include pattern
                let included =
                    crate::services::IndexerService::matches_patterns_pub(&rel, &index_pats);
                // Must not match any exclude pattern
                let excluded =
                    crate::services::IndexerService::matches_patterns_pub(&rel, &effective_ignore);
                // Default dotfile layer (#52): same read-time filter the
                // walker applies, so webhook/watcher/notify-changes files
                // are treated identically.
                let dotfile_excluded =
                    crate::services::IndexerService::is_default_dotfile_excluded(&rel, &index_pats);
                included && !excluded && !dotfile_excluded
            })
            .collect();

        // Paths that already carried an index_failed marker before this job
        // started (issue #48). Snapshot taken before the loop so markers
        // written by this pass never read as previously known.
        let previously_failed: std::collections::HashSet<String> = self
            .inner
            .memory
            .list_index_failed_paths(&project.id)
            .await
            .unwrap_or_else(|e| {
                warn!(
                    job_id,
                    project = %project.slug,
                    error = %e,
                    "Could not load prior index-failure markers; treating all failures as new"
                );
                Default::default()
            });

        let total = files.len();
        let mut indexed = 0i32;
        let mut skipped = 0i32;
        let mut failed = 0i32;
        let mut known_failed = 0i32;
        let mut first_error: Option<String> = None;
        let mut llm_unavailable_error: Option<Error> = None;
        let mut logged_errors = 0usize;
        // One turn for the whole push, so a resumed job passes the files it
        // already indexed without queueing for a slot before each one.
        let mut file_turn = FileTurn::default();

        for (i, file_path) in files.iter().enumerate() {
            self.check_run_control(job_id).await?;

            let full_path = local_path.join(file_path);
            match self
                .inner
                .indexer
                .index_file_in_turn(
                    &mut file_turn,
                    &full_path,
                    &indexed_project,
                    &local_path,
                    Some("system"),
                    false,
                    job_id,
                    None,
                )
                .await
            {
                Ok(true) => {
                    indexed += 1;
                    debug!(job_id, file = %file_path, "Indexed file");
                }
                Ok(false) => {
                    skipped += 1;
                    debug!(job_id, file = %file_path, "Skipped file");
                }
                // A sustained embedding outage stalls every remaining file too.
                // Stop here so the job pauses and auto-resumes; completed files
                // are skipped by change detection on resume.
                Err(e) if matches!(e, Error::EmbeddingUnavailable(_)) => {
                    warn!(job_id, file = %file_path, error = %e, "Embedding provider unavailable, stopping index pass");
                    return Err(e);
                }
                // LLM unavailable: when the live probe fails, wait_for_llm_slot
                // fails fast with zero calls, so keep going through the remaining
                // files in this batch so raw/single-chunk and reused-summary files
                // still index, then pause the job at the end. When the probe
                // passes (probe-passes-calls-fail or blip), stop immediately so
                // remaining LLM-needing files don't each burn provider calls.
                Err(e) if matches!(e, Error::LlmUnavailable(_)) => {
                    let route = self.inner.llm.route_for_project(&project.id).await;
                    let probe_ok = self.inner.guard.probe_llm_after_failure(&route).await;
                    if probe_ok {
                        warn!(job_id, file = %file_path, error = %e, "LLM provider unavailable while probe passes, stopping index pass");
                        return Err(e);
                    }
                    if llm_unavailable_error.is_none() {
                        warn!(job_id, file = %file_path, error = %e, "LLM provider unavailable; deferring LLM-needing files while indexing LLM-free files");
                        llm_unavailable_error = Some(e);
                    }
                }
                Err(e) => {
                    if previously_failed.contains(&file_path.replace('\\', "/")) {
                        known_failed += 1;
                    }
                    failed += 1;
                    warn!(job_id, file = %file_path, error = %e, "Failed to index file");
                    if first_error.is_none() {
                        first_error = Some(format!("{}: {}", file_path, e));
                    }
                    // Per-file diagnostics in the job log, capped so a large
                    // failure burst cannot flood the table.
                    if logged_errors < crate::services::MAX_FILE_ERROR_DETAILS {
                        logged_errors += 1;
                        self.log_job_with_context(
                            job_id,
                            "index_repo",
                            Some(&project.id),
                            Some(&project.name),
                            LogLevel::Error,
                            &format!("Failed to index {}: {}", file_path, e),
                        )
                        .await?;
                    }
                }
            }

            // Update progress. A skipped file is dealt with too.
            let processed = indexed + skipped;
            db::update_job_progress(&self.inner.db, job_id, processed, failed).await?;

            // Log and emit progress periodically
            if (i + 1) % 10 == 0 || i + 1 == total {
                // Emit SSE progress event
                self.inner.events.job_progress(
                    job_id,
                    "index_repo",
                    Some(&project.id),
                    Some(&project.name),
                    processed,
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

        drop(file_turn);

        let suppressed = (failed as usize).saturating_sub(logged_errors);
        if suppressed > 0 {
            self.log_job_with_context(
                job_id,
                "index_repo",
                Some(&project.id),
                Some(&project.name),
                LogLevel::Error,
                &format!(
                    "{} further file failures not shown (first {} logged; see server logs for the rest)",
                    suppressed, logged_errors
                ),
            )
            .await?;
        }

        if let Some(err) = llm_unavailable_error {
            return Err(err);
        }

        // Log completion. The summary must report actual outcomes, not the
        // walk total — "Indexed 169 files" with 98 silent failures was the
        // misleading shape behind customer reports.
        self.log_job(
            job_id,
            LogLevel::Info,
            &format!(
                "Indexed {} files ({} skipped, {} failed), deleted {} memories from {}",
                indexed,
                skipped,
                failed,
                deleted,
                project.full_name()
            ),
        )
        .await?;

        // Never complete with a null error when nothing was ingested.
        // Exception (#48): when every failure was already recorded by a
        // previous pass (index_failed markers predating this job), complete
        // with the failed count instead of retrying the job in a loop.
        if indexed == 0 && failed > 0 {
            if push_errors_should_fail_job(indexed, failed, known_failed) {
                return Err(Error::Internal(format!(
                    "All {} files failed to index; first error: {}",
                    failed,
                    first_error.unwrap_or_default()
                )));
            }
            self.log_job(
                job_id,
                LogLevel::Warn,
                &format!(
                    "All {} failing file(s) already carried an index_failed marker; \
                     completing without retrying the job (each retries when its content changes)",
                    failed
                ),
            )
            .await?;
        }

        Ok(())
    }

    /// Process reindex_repo job - full repository reindex.
    /// Always uses local clone for efficient full-repo indexing.
    async fn process_reindex_repo(&self, job_id: &str) -> Result<()> {
        let job = db::get_job(&self.inner.db, job_id).await?;

        // A cancel can race the claim: the claim overwrites 'cancelled' with
        // 'running' and the job resurrects. Re-check before doing any work.
        if job.status == "cancelled" {
            info!(job_id, "Job was cancelled before execution, skipping");
            return Ok(());
        }

        let retry_count = job.retry_count.unwrap_or(0);

        // `force` in the job payload bypasses content-hash change detection,
        // re-summarising every file (e.g. after a chunker change).
        let force = job
            .payload
            .as_deref()
            .and_then(|p| serde_json::from_str::<serde_json::Value>(p).ok())
            .and_then(|v| v.get("force").and_then(|f| f.as_bool()))
            .unwrap_or(false);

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
            force,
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

            self.log_job(job_id, LogLevel::Info, "Pulling latest changes from remote")
                .await?;

            // Ensure the repo is cloned and synced locally. clone_repo handles
            // missing directories, invalid directories, and existing valid
            // clones (pulling in place). Abort on failure rather than walking
            // whatever happens to be on disk: walking a partial or stale clone
            // would cause orphan cleanup to drop existing memories.
            let clone_path = match self
                .inner
                .git_local
                .clone_repo(
                    &project.slug,
                    owner,
                    repo,
                    branch,
                    &access_token,
                    &project.provider,
                )
                .await
            {
                Ok(path) => path,
                Err(e) => {
                    self.log_job(
                        job_id,
                        LogLevel::Error,
                        &format!(
                            "Failed to pull latest changes: {}; aborting reindex to preserve existing memories",
                            e
                        ),
                    )
                    .await?;
                    warn!(
                        job_id,
                        project = %project.full_name(),
                        error = %e,
                        "Failed to pull latest changes, aborting reindex"
                    );
                    return Err(e);
                }
            };

            clone_path.to_string_lossy().to_string()
        } else {
            // For local projects, use the configured root_path
            project.root_path.clone()
        };

        // Self-heal root_path: a repo owner/name change moves the clone
        // directory (the old clone becomes a fossil), but the stored
        // root_path keeps pointing at it — and everything that reads
        // root_path (status file counts, health checks) then lies.
        if project.root_path != local_path {
            match db::update_project_root_path(&self.inner.db, &project.id, &local_path).await {
                Ok(_) => {
                    info!(
                        job_id,
                        project = %project.full_name(),
                        old = %project.root_path,
                        new = %local_path,
                        "Updated stale project root_path"
                    );
                    self.log_job(
                        job_id,
                        LogLevel::Info,
                        &format!("Updated stale root_path to {}", local_path),
                    )
                    .await?;
                }
                Err(e) => {
                    warn!(job_id, error = %e, "Failed to update project root_path");
                }
            }
        }

        self.reindex_from_local(job_id, &project, &local_path, retry_count, force)
            .await
    }

    /// Reindex using local clone - indexes all files in the project.
    async fn reindex_from_local(
        &self,
        job_id: &str,
        project: &db::Project,
        local_path: &str,
        retry_count: i32,
        force: bool,
    ) -> Result<()> {
        use std::path::PathBuf;

        // Log start of reindex to SSE
        self.log_job(
            job_id,
            LogLevel::Info,
            &format!(
                "Starting reindex for {} from {}",
                project.full_name(),
                local_path
            ),
        )
        .await?;

        info!(
            job_id,
            project = %project.full_name(),
            path = %local_path,
            "Reindexing from local path"
        );

        let path = PathBuf::from(local_path);

        // Remote projects were already cloned/pulled by `process_reindex_repo`
        // (which aborts on pull failure so orphan cleanup never runs against a
        // partial or stale clone). Verify HEAD is readable before walking.
        if project.is_remote() {
            let sha = match self.inner.git_local.get_head_sha(&path).await {
                Ok(sha) => sha,
                Err(e) => {
                    self.log_job(
                        job_id,
                        LogLevel::Error,
                        &format!(
                            "Local clone is unreadable before reindex: {}; aborting to preserve existing memories",
                            e
                        ),
                    )
                    .await?;
                    warn!(
                        job_id,
                        project = %project.full_name(),
                        path = %path.display(),
                        error = %e,
                        "Local clone is unreadable before reindex, aborting"
                    );
                    return Err(e);
                }
            };
            db::update_project_indexed(&self.inner.db, &project.id, Some(&sha)).await?;
            self.log_job(
                job_id,
                LogLevel::Info,
                &format!("Updated HEAD to {}", &sha[..8.min(sha.len())]),
            )
            .await?;
        } else if let Ok(sha) = self.inner.git_local.get_head_sha(&path).await {
            db::update_project_indexed(&self.inner.db, &project.id, Some(&sha)).await?;
            self.log_job(
                job_id,
                LogLevel::Info,
                &format!("Updated HEAD to {}", &sha[..8.min(sha.len())]),
            )
            .await?;
        }

        // Create a temporary project with the local path set
        // The indexer uses project.root_path for local indexing
        let mut indexed_project = crate::models::Project::new(project.name.clone());
        indexed_project.id = project.id.clone();
        indexed_project.slug = project.slug.clone();
        indexed_project.root_path = Some(local_path.to_string());
        // Copy include/exclude patterns so the indexer respects them (keep raw JSON strings)
        indexed_project.index_patterns = project.index_patterns.clone();
        indexed_project.ignore_patterns = project.ignore_patterns.clone();
        // Without this the indexer would fall back to the server default
        // and re-skip files the project deliberately raised its cap for.
        indexed_project.max_file_bytes = project.max_file_bytes;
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

        if force {
            self.log_job(
                job_id,
                LogLevel::Info,
                "Force mode: bypassing change detection, re-summarising every file",
            )
            .await?;
        }

        self.log_job(
            job_id,
            LogLevel::Info,
            "Scanning files and generating embeddings...",
        )
        .await?;

        // Set up cooperative stop signalling. The indexer observes this only
        // between files or before starting a provider-backed file operation.
        let cancel_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_flag_writer = cancel_flag.clone();
        let cancel_db = self.inner.db.clone();
        let cancel_job_id = job_id.to_string();
        let cancel_handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if !matches!(
                    db::job_run_control(&cancel_db, &cancel_job_id).await,
                    Ok(db::JobRunControl::Continue)
                ) {
                    cancel_flag_writer.store(true, std::sync::atomic::Ordering::Relaxed);
                    break;
                }
            }
        });

        // How many files an earlier pass left indexed, for the log only. It
        // must not feed the progress counter: this pass still has to check
        // those files, and a counter that starts at the end hides a job that
        // is waiting or stuck. Force passes redo everything.
        let already_indexed: usize = if force {
            0
        } else {
            self.inner
                .memory
                .list_indexed_file_paths(&project.id)
                .await
                .map(|paths| paths.len())
                .unwrap_or(0)
        };
        if already_indexed > 0 {
            self.log_job(
                job_id,
                LogLevel::Info,
                &format!(
                    "Resuming: ~{} files already indexed; fast skip-scan first",
                    already_indexed
                ),
            )
            .await?;
        }

        // Report progress as the walk proceeds — reindex jobs previously
        // wrote nothing until completion and read as stalled in the UI.
        // Counts the files this pass has dealt with, unchanged ones included.
        // Throttled to every 10 files while they go fast; slow files show as
        // they finish. DB write + SSE event off-thread.
        let progress_db = self.inner.db.clone();
        let progress_events = self.inner.events.clone();
        let progress_job_id = job_id.to_string();
        let progress_project_id = project.id.clone();
        let progress_project_name = project.name.clone();
        let last_report = std::sync::Mutex::new(None::<Instant>);
        let progress: crate::services::ProgressCallback =
            Box::new(move |completed, total, _current_file| {
                {
                    let mut last = last_report.lock().unwrap();
                    if completed % 10 != 0
                        && completed != total
                        && last.is_some_and(|at| at.elapsed() < PROGRESS_REPORT_INTERVAL)
                    {
                        return;
                    }
                    *last = Some(Instant::now());
                }
                let db = progress_db.clone();
                let events = progress_events.clone();
                let jid = progress_job_id.clone();
                let pid = progress_project_id.clone();
                let pname = progress_project_name.clone();
                tokio::spawn(async move {
                    let _ = db::update_job_progress_with_total(
                        &db,
                        &jid,
                        completed as i32,
                        0,
                        total as i32,
                    )
                    .await;
                    events.job_progress(
                        &jid,
                        "reindex_repo",
                        Some(&pid),
                        Some(&pname),
                        completed as i32,
                        0,
                        Some(total as i32),
                    );
                });
            });

        // Use the indexer service for local file indexing
        let result = indexer
            .index_project(
                &indexed_project,
                Some("system"),
                Some(progress),
                Some(cancel_flag.clone()),
                force,
                job_id,
                force.then(|| IndexJobCheckpoint::new(self.inner.db.clone(), job_id)),
            )
            .await;

        cancel_handle.abort();

        // Resolve whether cancellation or project pause raised the stop flag.
        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
            match self.check_run_control(job_id).await {
                Err(stop) => return Err(stop),
                Ok(()) => {
                    // A short timed pause may expire before this file boundary.
                    // Requeue the same job so its durable checkpoints resume it.
                    let _ =
                        db::yield_job_owned(&self.inner.db, job_id, &self.inner.worker_id).await?;
                    return Err(Error::Internal("PAUSED:boundary_yield".to_owned()));
                }
            }
        }

        match result {
            Ok(result) => {
                // Surface each captured file failure through the job log so
                // the API exposes actionable diagnostics, not just a count.
                for line in result.error_log_lines() {
                    self.log_job_with_context(
                        job_id,
                        "reindex_repo",
                        Some(&project.id),
                        Some(&project.name),
                        LogLevel::Error,
                        &line,
                    )
                    .await?;
                }

                // The large files this pass actually indexed, with the
                // estimate that was logged before it started (#43). The
                // pricing list also holds large files change detection
                // skipped; those are not reported as indexed.
                for large in result.large_files.iter().filter(|l| l.indexed) {
                    self.log_job(
                        job_id,
                        LogLevel::Info,
                        &format!(
                            "Indexed large file {} ({} bytes): roughly {} chunks, about {} summariser input tokens",
                            large.path, large.bytes, large.chunks, large.summary_input_tokens
                        ),
                    )
                    .await?;
                }

                self.log_job(
                    job_id,
                    LogLevel::Info,
                    &format!(
                        "Reindex complete: {} files indexed, {} skipped, {} errors, {} orphaned paths removed",
                        result.indexed_files,
                        result.skipped_files,
                        result.errors,
                        result.orphans_removed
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

                // A pass where every attempted file failed must not read as
                // success with a null error (the shape behind issue reports
                // of failed_items > 0, error: null). Exception (#48): when
                // every failure was already recorded by a previous pass
                // (current index_failed markers predating this one), a
                // job-level retry would only re-spend LLM work on the same
                // files; the job completes with its failed counts and the
                // per-file records keep the health verdict degraded.
                if result.errors_should_fail_job() {
                    return Err(Error::Internal(result.all_failed_error()));
                }
                if result.all_attempted_failed() {
                    self.log_job(
                        job_id,
                        LogLevel::Warn,
                        &format!(
                            "All {} failing files already carry index_failed markers from a \
                             previous pass; completing with failed counts instead of retrying. \
                             Each file is retried when its content changes.",
                            result.errors
                        ),
                    )
                    .await?;
                }
            }
            Err(e) => {
                // A provider stall is pause-bound, not a failure — the pause
                // intercept in process_job logs the resume promise.
                if matches!(e, Error::EmbeddingUnavailable(_) | Error::LlmUnavailable(_)) {
                    self.log_job(job_id, LogLevel::Warn, &format!("Reindex stalled: {}", e))
                        .await?;
                } else {
                    self.log_job(job_id, LogLevel::Error, &format!("Reindex failed: {}", e))
                        .await?;
                }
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

        if project.provider != "github" {
            self.log_job(
                job_id,
                LogLevel::Warn,
                "Commit history is only supported for GitHub projects; no commits were indexed",
            )
            .await?;
            return Ok(());
        }

        info!(
            job_id,
            project = %project.full_name(),
            "Indexing commit history"
        );

        // Get remote repo info
        let owner = project
            .remote_owner
            .as_deref()
            .ok_or_else(|| Error::Internal("Project has no remote_owner configured".into()))?;
        let repo = project
            .remote_repo
            .as_deref()
            .ok_or_else(|| Error::Internal("Project has no remote_repo configured".into()))?;
        let branch = project.remote_branch.as_deref().unwrap_or("main");
        let access_token = self.resolve_project_token(&project).await?;

        // Get recent commits
        let commits = self
            .inner
            .github
            .get_commits(owner, repo, Some(branch), 100, 1, &access_token)
            .await
            .map_err(|e| Error::Internal(format!("Failed to get commits: {}", e)))?;

        let total = commits.len();

        for (i, commit) in commits.iter().enumerate() {
            self.check_run_control(job_id).await?;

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
        if project.provider != "github" {
            self.log_job(
                job_id,
                LogLevel::Warn,
                "Commit sync is not supported for GitLab projects yet; no commits were indexed",
            )
            .await?;
            return Ok(());
        }

        let owner = project
            .remote_owner
            .as_deref()
            .ok_or_else(|| Error::Internal("Project has no remote_owner configured".into()))?;
        let repo = project
            .remote_repo
            .as_deref()
            .ok_or_else(|| Error::Internal("Project has no remote_repo configured".into()))?;
        let branch = project.remote_branch.as_deref().unwrap_or("main");
        let access_token = self.resolve_project_token(&project).await?;

        let payload: serde_json::Value = job
            .payload
            .as_ref()
            .and_then(|p| serde_json::from_str(p).ok())
            .unwrap_or_default();

        // Optional cap on commits fetched. None = the full history.
        let limit = payload
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|v| v as usize);

        // Force ignores the stored cursor (full history walk) and rewrites
        // commit memories even when they already exist.
        let force = payload
            .get("force")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // Cursor: SHA of the newest commit a previous sync indexed. Everything
        // from that commit onwards is already in the index, so the walk stops
        // there. A force sync starts from scratch.
        let cursor = if force {
            None
        } else {
            project.sync_cursor.clone()
        };

        info!(
            job_id,
            project = %project.full_name(),
            ?limit,
            force,
            cursor = cursor.as_deref().unwrap_or("none"),
            "Syncing commits as memories"
        );

        self.log_job(
            job_id,
            LogLevel::Info,
            &match &cursor {
                Some(sha) => format!(
                    "Syncing commits from {} since {}",
                    project.full_name(),
                    &sha[..7.min(sha.len())]
                ),
                None => format!("Syncing full commit history from {}", project.full_name()),
            },
        )
        .await?;

        // Best-effort local clone, used to read each commit's changed files.
        // clone_repo pulls when the clone already exists, so file lists stay
        // fresh; without a clone, commits are indexed without file lists.
        let clone_root = match self
            .inner
            .git_local
            .clone_repo(
                &project.slug,
                owner,
                repo,
                branch,
                &access_token,
                &project.provider,
            )
            .await
        {
            Ok(path) => Some(path),
            Err(e) => {
                self.log_job(
                    job_id,
                    LogLevel::Warn,
                    &format!(
                        "No local clone available ({}); commits will be indexed without file lists",
                        e
                    ),
                )
                .await?;
                None
            }
        };

        const PER_PAGE: u32 = 100;
        // Backstop against runaway walks (100k commits). Logged when hit;
        // the cursor is not advanced so the next run resumes the walk.
        const MAX_PAGES: u32 = 1000;

        let mut page: u32 = 1;
        let mut newest_sha: Option<String> = None;
        let mut fetched: usize = 0;
        let mut cursor_hit = false;
        let mut reached_end = false;
        let mut totals = crate::services::CommitIndexResult::default();

        loop {
            self.check_run_control(job_id).await?;

            let batch = self
                .inner
                .github
                .get_commits(owner, repo, Some(branch), PER_PAGE, page, &access_token)
                .await
                .map_err(|e| Error::Internal(format!("Failed to fetch commits: {}", e)))?;

            if batch.is_empty() {
                reached_end = true;
                break;
            }

            let batch_len = batch.len();
            if newest_sha.is_none() {
                newest_sha = batch.first().map(|c| c.sha.clone());
            }

            // Truncate at the cursor: the cursor commit and everything older
            // was covered by a previous sync.
            let mut commits = Vec::with_capacity(batch_len);
            for commit in batch {
                if Some(commit.sha.as_str()) == cursor.as_deref() {
                    cursor_hit = true;
                    break;
                }
                commits.push(commit);
            }

            if let Some(cap) = limit {
                if fetched + commits.len() > cap {
                    commits.truncate(cap - fetched);
                }
            }
            fetched += commits.len();

            for commit in &commits {
                self.check_run_control(job_id).await?;
                if force
                    && db::is_job_item_checkpointed(
                        &self.inner.db,
                        job_id,
                        "commit",
                        &commit.sha,
                        &commit.sha,
                    )
                    .await?
                {
                    totals.total += 1;
                    totals.skipped += 1;
                    continue;
                }

                let result = self
                    .inner
                    .commit_indexer
                    .index_commits(
                        &project,
                        std::slice::from_ref(commit),
                        force,
                        clone_root.as_deref(),
                        job_id,
                    )
                    .await?;
                totals.total += result.total;
                totals.indexed += result.indexed;
                totals.skipped += result.skipped;
                totals.filtered += result.filtered;
                if force {
                    db::record_job_item_checkpoint(
                        &self.inner.db,
                        job_id,
                        "commit",
                        &commit.sha,
                        &commit.sha,
                    )
                    .await?;
                }
                db::update_job_progress(&self.inner.db, job_id, totals.indexed as i32, 0).await?;
            }

            if cursor_hit {
                break;
            }
            if (batch_len as u32) < PER_PAGE {
                reached_end = true;
                break;
            }
            if limit.is_some_and(|cap| fetched >= cap) {
                self.log_job(
                    job_id,
                    LogLevel::Warn,
                    &format!(
                        "Stopped at limit of {} commits. Older ones may not be indexed yet: run Sync commits without a limit to add them",
                        fetched
                    ),
                )
                .await?;
                break;
            }
            page += 1;
            if page > MAX_PAGES {
                self.log_job(
                    job_id,
                    LogLevel::Warn,
                    &format!(
                        "Stopped after {} pages ({} commits); cursor not advanced, next sync resumes",
                        MAX_PAGES, fetched
                    ),
                )
                .await?;
                break;
            }
        }

        if newest_sha.is_none() {
            self.log_job(job_id, LogLevel::Info, "No commits found")
                .await?;
            return Ok(());
        }

        // Advance the cursor only after a complete walk (cursor reached or
        // history exhausted) so a capped or aborted run never skips commits.
        let walk_complete = cursor_hit || reached_end;
        if walk_complete {
            if let Some(newest) = &newest_sha {
                db::update_project_sync(&self.inner.db, &project.id, None, Some(newest)).await?;
            }
        }

        self.log_job(
            job_id,
            LogLevel::Info,
            &format!(
                "Commit sync complete: {} indexed, {} skipped (existing), {} filtered (bots/merges) out of {} fetched{}",
                totals.indexed,
                totals.skipped,
                totals.filtered,
                totals.total,
                if cursor_hit {
                    " (stopped at last synced commit)"
                } else if reached_end {
                    " (full history)"
                } else {
                    ""
                }
            ),
        )
        .await?;

        Ok(())
    }

    /// Process analyze_pull_request job — analyze one PR's diff and store a
    /// linked searchable `MemoryType::Pr` memory outside the webhook request.
    async fn process_analyze_pull_request(&self, job_id: &str) -> Result<()> {
        let job = db::get_job(&self.inner.db, job_id).await?;
        let project_id = job
            .project_id
            .as_ref()
            .ok_or_else(|| Error::Internal("Job missing project_id".to_string()))?;
        let project = db::get_project(&self.inner.db, project_id).await?;

        if project.provider != "github" {
            self.log_job(
                job_id,
                LogLevel::Warn,
                "AnalyzePullRequest only works with GitHub projects",
            )
            .await?;
            return Ok(());
        }

        let payload: serde_json::Value = job
            .payload
            .as_ref()
            .and_then(|p| serde_json::from_str(p).ok())
            .unwrap_or_default();

        let pr_number = payload
            .get("pr_number")
            .and_then(|v| v.as_i64())
            .and_then(|v| i32::try_from(v).ok())
            .filter(|&n| n > 0)
            .ok_or_else(|| {
                Error::Validation("AnalyzePullRequest job missing valid pr_number".to_string())
            })?;

        let mut pr_body = payload
            .get("body")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let metadata_only = payload
            .get("metadata_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // Staleness guard before starting work: if a newer full analysis job
        // for this PR is already queued/running/completed, skip this stale one.
        if !metadata_only
            && db::has_newer_full_pr_analysis_job(&self.inner.db, &project.id, pr_number, job_id)
                .await?
        {
            info!(
                job_id,
                project = %project.slug,
                pr_number,
                "Skipping stale PR analysis job superseded by a newer job"
            );
            self.log_job(
                job_id,
                LogLevel::Info,
                &format!(
                    "Skipped PR #{} analysis: superseded by a newer job",
                    pr_number
                ),
            )
            .await?;
            db::set_job_result(
                &self.inner.db,
                job_id,
                &serde_json::json!({
                    "pr_number": pr_number,
                    "superseded": true,
                }),
            )
            .await?;
            return Ok(());
        }

        let access_token = self.resolve_project_token(&project).await?;
        let pr = match db::get_git_pull_request(&self.inner.db, &project.id, pr_number).await? {
            Some(existing) => existing,
            None => {
                let owner = project.remote_owner.as_deref().ok_or_else(|| {
                    Error::Internal("Project has no remote_owner configured".into())
                })?;
                let repo = project.remote_repo.as_deref().ok_or_else(|| {
                    Error::Internal("Project has no remote_repo configured".into())
                })?;
                let info = self
                    .inner
                    .github
                    .get_pull_request(owner, repo, pr_number as u32, &access_token)
                    .await?;
                if pr_body.is_none() {
                    pr_body = info.body.clone();
                }
                PrIndexerService::upsert_from_github_info(&self.inner.db, &project.id, &info)
                    .await?
            }
        };

        self.check_run_control(job_id).await?;

        let pr_indexer = PrIndexerService::new(
            self.inner.db.clone(),
            self.inner.memory.clone(),
            self.inner.github.clone(),
            self.inner.llm.clone(),
        );

        // Cheap metadata-only refresh (e.g. closed/merged/edited on an already-indexed PR)
        // updates the PR memory's state/title/merged_at with zero GitHub or LLM calls.
        let outcome = if metadata_only {
            match pr_indexer
                .refresh_pr_memory_metadata(&project, &pr, job_id, pr_body.as_deref())
                .await?
            {
                Some(refreshed) => refreshed,
                None if pr.state == "merged" => {
                    self.log_job(
                        job_id,
                        LogLevel::Info,
                        &format!(
                            "Analyzing merged pull request #{} ({}) in {}",
                            pr.number,
                            pr.title,
                            project.full_name()
                        ),
                    )
                    .await?;
                    pr_indexer
                        .index_pull_request(
                            &project,
                            &pr,
                            &access_token,
                            job_id,
                            pr_body.as_deref(),
                            Some(&self.inner.worker_id),
                        )
                        .await?
                }
                None => {
                    self.log_job(
                        job_id,
                        LogLevel::Info,
                        &format!(
                            "Skipped metadata refresh for PR #{}: no indexed memory yet",
                            pr.number
                        ),
                    )
                    .await?;
                    return Ok(());
                }
            }
        } else {
            self.log_job(
                job_id,
                LogLevel::Info,
                &format!(
                    "Analyzing pull request #{} ({}) in {}",
                    pr.number,
                    pr.title,
                    project.full_name()
                ),
            )
            .await?;
            pr_indexer
                .index_pull_request(
                    &project,
                    &pr,
                    &access_token,
                    job_id,
                    pr_body.as_deref(),
                    Some(&self.inner.worker_id),
                )
                .await?
        };

        db::update_job_progress(&self.inner.db, job_id, 1, 0).await?;
        db::set_job_result(
            &self.inner.db,
            job_id,
            &serde_json::json!({
                "pr_number": outcome.pr_number,
                "memory_id": outcome.memory_id,
                "files_total": outcome.files_total,
                "files_analyzed": outcome.files_analyzed,
                "links_created": outcome.links_created,
                "metadata_only": metadata_only,
                "superseded": outcome.superseded,
            }),
        )
        .await?;

        self.log_job(
            job_id,
            LogLevel::Info,
            &if outcome.superseded {
                format!(
                    "Skipped stale write for PR #{}: superseded by a newer analysis job",
                    outcome.pr_number
                )
            } else if metadata_only && outcome.files_analyzed == 0 {
                format!(
                    "Refreshed PR #{} memory {} metadata (state={})",
                    outcome.pr_number, outcome.memory_id, pr.state
                )
            } else {
                format!(
                    "Indexed PR #{} as memory {} ({}/{} files analyzed, {} file links)",
                    outcome.pr_number,
                    outcome.memory_id,
                    outcome.files_analyzed,
                    outcome.files_total,
                    outcome.links_created
                )
            },
        )
        .await?;

        Ok(())
    }

    /// Process sync_pull_requests job — explicit backfill for missed PRs.
    ///
    /// Fetches pull requests from GitHub (or only already-recorded rows when
    /// `db_only: true`), skips PRs that already have a linked memory unless
    /// `force: true`, and runs the unified `PrIndexerService` pipeline on each.
    async fn process_sync_pull_requests(&self, job_id: &str) -> Result<()> {
        let job = db::get_job(&self.inner.db, job_id).await?;
        let project_id = job
            .project_id
            .as_ref()
            .ok_or_else(|| Error::Internal("Job missing project_id".to_string()))?;
        let project = db::get_project(&self.inner.db, project_id).await?;

        if project.provider != "github" {
            self.log_job(
                job_id,
                LogLevel::Warn,
                "SyncPullRequests only works with GitHub projects",
            )
            .await?;
            return Ok(());
        }

        let owner = project
            .remote_owner
            .as_deref()
            .ok_or_else(|| Error::Internal("Project has no remote_owner configured".into()))?;
        let repo = project
            .remote_repo
            .as_deref()
            .ok_or_else(|| Error::Internal("Project has no remote_repo configured".into()))?;
        let access_token = self.resolve_project_token(&project).await?;

        let payload: serde_json::Value = job
            .payload
            .as_ref()
            .and_then(|p| serde_json::from_str(p).ok())
            .unwrap_or_default();

        let force = payload
            .get("force")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let limit = payload
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|v| (v as usize).clamp(1, crate::api::projects::MAX_PR_BACKFILL_LIMIT))
            .unwrap_or(crate::api::projects::DEFAULT_PR_BACKFILL_LIMIT);
        let state = payload
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("all")
            .to_string();
        let db_only = payload
            .get("db_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let pr_numbers: Option<Vec<u32>> = payload.get("pr_numbers").and_then(|v| {
            v.as_array().map(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_u64().and_then(|n| u32::try_from(n).ok()))
                    .filter(|&n| n > 0)
                    .collect()
            })
        });

        info!(
            job_id,
            project = %project.full_name(),
            force,
            limit,
            state = %state,
            db_only,
            pr_numbers_count = pr_numbers.as_ref().map(|v| v.len()),
            "Backfilling pull request analyses"
        );
        self.log_job(
            job_id,
            LogLevel::Info,
            &format!(
                "Backfilling pull requests for {} (state={}, limit={}, force={}, db_only={})",
                project.full_name(),
                state,
                limit,
                force,
                db_only
            ),
        )
        .await?;

        let pr_indexer = PrIndexerService::new(
            self.inner.db.clone(),
            self.inner.memory.clone(),
            self.inner.github.clone(),
            self.inner.llm.clone(),
        );

        let mut total_seen: usize = 0;
        let mut analyzed: usize = 0;
        let mut skipped: usize = 0;
        let mut failed: usize = 0;

        // Collect (PR row, optional PR body) candidates from the requested source.
        if let Some(numbers) = pr_numbers {
            for num in numbers {
                if analyzed >= limit {
                    break;
                }
                self.check_run_control(job_id).await?;
                total_seen += 1;

                let info = match self
                    .inner
                    .github
                    .get_pull_request(owner, repo, num, &access_token)
                    .await
                {
                    Ok(info) => info,
                    Err(e) => {
                        warn!(job_id, pr_number = num, error = %e, "Failed to fetch PR metadata during backfill");
                        self.log_job(
                            job_id,
                            LogLevel::Warn,
                            &format!("Failed to fetch PR #{}: {}", num, e),
                        )
                        .await?;
                        failed += 1;
                        db::update_job_progress(
                            &self.inner.db,
                            job_id,
                            analyzed as i32,
                            failed as i32,
                        )
                        .await?;
                        continue;
                    }
                };

                let pr_row =
                    PrIndexerService::upsert_from_github_info(&self.inner.db, &project.id, &info)
                        .await?;

                if info.merged_at.is_none()
                    && !PrIndexerService::is_trusted_author_association(
                        info.author_association.as_deref(),
                    )
                {
                    debug!(
                        job_id,
                        pr_number = num,
                        author_association = info.author_association.as_deref().unwrap_or("NONE"),
                        "Skipping unmerged non-member PR during backfill"
                    );
                    skipped += 1;
                    continue;
                }

                self.backfill_one_pr(
                    job_id,
                    &project,
                    &pr_indexer,
                    &pr_row,
                    info.body.as_deref(),
                    &access_token,
                    force,
                    &mut analyzed,
                    &mut skipped,
                    &mut failed,
                )
                .await?;
            }
        } else if db_only {
            let fetch_cap = crate::api::projects::MAX_PR_BACKFILL_LIMIT as i64;
            let rows = if force {
                db::list_project_pull_requests(&self.inner.db, &project.id, fetch_cap).await?
            } else {
                db::list_pull_requests_without_memory(&self.inner.db, &project.id, fetch_cap)
                    .await?
            };
            for pr_row in rows {
                if analyzed >= limit {
                    break;
                }
                self.check_run_control(job_id).await?;
                total_seen += 1;

                // Unmerged DB rows do not store author_association, so verify
                // against GitHub before indexing to keep the outsider trust gate
                // consistent across all backfill modes.
                let (effective_row, pr_body) = if pr_row.state == "merged" {
                    (pr_row, None)
                } else {
                    match self
                        .inner
                        .github
                        .get_pull_request(owner, repo, pr_row.number as u32, &access_token)
                        .await
                    {
                        Ok(info) => {
                            let refreshed = PrIndexerService::upsert_from_github_info(
                                &self.inner.db,
                                &project.id,
                                &info,
                            )
                            .await?;
                            if info.merged_at.is_none()
                                && !PrIndexerService::is_trusted_author_association(
                                    info.author_association.as_deref(),
                                )
                            {
                                skipped += 1;
                                continue;
                            }
                            (refreshed, info.body)
                        }
                        Err(e) => {
                            warn!(job_id, pr_number = pr_row.number, error = %e, "Failed to verify PR trust during db_only backfill");
                            self.log_job(
                                job_id,
                                LogLevel::Warn,
                                &format!("Failed to verify PR #{}: {}", pr_row.number, e),
                            )
                            .await?;
                            failed += 1;
                            db::update_job_progress(
                                &self.inner.db,
                                job_id,
                                analyzed as i32,
                                failed as i32,
                            )
                            .await?;
                            continue;
                        }
                    }
                };

                self.backfill_one_pr(
                    job_id,
                    &project,
                    &pr_indexer,
                    &effective_row,
                    pr_body.as_deref(),
                    &access_token,
                    force,
                    &mut analyzed,
                    &mut skipped,
                    &mut failed,
                )
                .await?;
            }
        } else {
            const PER_PAGE: u32 = 100;
            const MAX_PAGES: u32 = 100;
            let mut page: u32 = 1;
            let mut limit_hit = false;

            while page <= MAX_PAGES {
                self.check_run_control(job_id).await?;
                let batch = self
                    .inner
                    .github
                    .list_pull_requests(owner, repo, &state, PER_PAGE, page, &access_token)
                    .await
                    .map_err(|e| Error::Internal(format!("Failed to list pull requests: {}", e)))?;

                if batch.is_empty() {
                    break;
                }
                let batch_len = batch.len();

                for info in batch {
                    self.check_run_control(job_id).await?;
                    total_seen += 1;
                    let pr_row = PrIndexerService::upsert_from_github_info(
                        &self.inner.db,
                        &project.id,
                        &info,
                    )
                    .await?;

                    if info.merged_at.is_none()
                        && !PrIndexerService::is_trusted_author_association(
                            info.author_association.as_deref(),
                        )
                    {
                        debug!(
                            job_id,
                            pr_number = info.number,
                            author_association =
                                info.author_association.as_deref().unwrap_or("NONE"),
                            "Skipping unmerged non-member PR during backfill"
                        );
                        skipped += 1;
                        continue;
                    }

                    if !force && pr_row.memory_id.is_some() {
                        skipped += 1;
                        continue;
                    }
                    if analyzed >= limit {
                        limit_hit = true;
                        break;
                    }

                    self.backfill_one_pr(
                        job_id,
                        &project,
                        &pr_indexer,
                        &pr_row,
                        info.body.as_deref(),
                        &access_token,
                        force,
                        &mut analyzed,
                        &mut skipped,
                        &mut failed,
                    )
                    .await?;
                }

                if limit_hit || (batch_len as u32) < PER_PAGE {
                    break;
                }
                page += 1;
            }
        }

        db::set_job_result(
            &self.inner.db,
            job_id,
            &serde_json::json!({
                "total_seen": total_seen,
                "analyzed": analyzed,
                "skipped": skipped,
                "failed": failed,
            }),
        )
        .await?;

        self.log_job(
            job_id,
            LogLevel::Info,
            &format!(
                "Pull request backfill complete: {} analyzed, {} skipped (already indexed), {} failed out of {} seen",
                analyzed, skipped, failed, total_seen
            ),
        )
        .await?;

        if analyzed == 0 && failed > 0 {
            return Err(Error::Internal(format!(
                "Pull request backfill failed for all {} attempted PR(s)",
                failed
            )));
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn backfill_one_pr(
        &self,
        job_id: &str,
        project: &db::Project,
        pr_indexer: &PrIndexerService,
        pr_row: &db::GitPullRequest,
        pr_body: Option<&str>,
        access_token: &str,
        force: bool,
        analyzed: &mut usize,
        skipped: &mut usize,
        failed: &mut usize,
    ) -> Result<()> {
        if !force && pr_row.memory_id.is_some() {
            *skipped += 1;
            return Ok(());
        }

        let pr_key = pr_row.number.to_string();
        if force
            && db::is_job_item_checkpointed(&self.inner.db, job_id, "pr", &pr_key, &pr_key).await?
        {
            *skipped += 1;
            return Ok(());
        }

        match pr_indexer
            .index_pull_request(
                project,
                pr_row,
                access_token,
                job_id,
                pr_body,
                Some(&self.inner.worker_id),
            )
            .await
        {
            Ok(outcome) => {
                if outcome.superseded {
                    *skipped += 1;
                } else {
                    *analyzed += 1;
                    if force {
                        db::record_job_item_checkpoint(
                            &self.inner.db,
                            job_id,
                            "pr",
                            &pr_key,
                            &pr_key,
                        )
                        .await?;
                    }
                    db::update_job_progress(
                        &self.inner.db,
                        job_id,
                        *analyzed as i32,
                        *failed as i32,
                    )
                    .await?;
                }
                Ok(())
            }
            Err(e)
                if matches!(e, Error::EmbeddingUnavailable(_) | Error::LlmUnavailable(_))
                    || is_paused_sentinel(&e)
                    || is_cancelled_sentinel(&e) =>
            {
                Err(e)
            }
            Err(e) => {
                warn!(
                    job_id,
                    project = %project.slug,
                    pr_number = pr_row.number,
                    error = %e,
                    "Failed to backfill pull request"
                );
                self.log_job(
                    job_id,
                    LogLevel::Warn,
                    &format!("Failed to analyze PR #{}: {}", pr_row.number, e),
                )
                .await?;
                *failed += 1;
                db::update_job_progress(&self.inner.db, job_id, *analyzed as i32, *failed as i32)
                    .await?;
                Ok(())
            }
        }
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
                &format!(
                    "Skipped metadata sync for remote project {}",
                    project.full_name()
                ),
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
                level: level,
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

    /// Graceful shutdown (issue #49): stop claiming, then return every
    /// attempt this worker owns to the queue so the process can exit at
    /// once. Yielded jobs keep their identity, progress and retry count and
    /// are resumed by the next worker. An in-flight task dies with the
    /// process; its later retry, pause and completion writes are no-ops
    /// because they are lock-guarded and the lock is gone, while a
    /// progress write is keyed by id only and may still land, harmlessly,
    /// before exit and is overwritten on resume. Without this, a watchdog's SIGTERM
    /// force-killed fold mid-pass after Docker's grace period and the
    /// orphaned attempt came back as a retry. Returns the number yielded.
    pub async fn shutdown(&self) -> usize {
        self.stop().await;
        match db::yield_all_jobs_owned_by(&self.inner.db, &self.inner.worker_id).await {
            Ok(ids) => {
                if !ids.is_empty() {
                    info!(
                        count = ids.len(),
                        jobs = ?ids,
                        "Yielded running jobs back to the queue for shutdown"
                    );
                }
                ids.len()
            }
            Err(e) => {
                error!(error = %e, "Failed to yield running jobs during shutdown");
                0
            }
        }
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

    /// Graceful shutdown: stop claiming and yield this worker's running
    /// jobs back to the queue (issue #49). Returns the number yielded.
    pub async fn shutdown(&self) -> usize {
        self.worker.shutdown().await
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

/// Issue #48 decision for push (`index_repo`) jobs: fail the job when every
/// file failed and at least one failure was not already recorded by a prior
/// `index_failed` marker.
fn push_errors_should_fail_job(indexed: i32, failed: i32, known_failed: i32) -> bool {
    indexed == 0 && failed > 0 && known_failed < failed
}

/// The heal's embedding usage for its job result: tokens and requests from
/// the job's usage totals, and `accuracy` saying whether the provider
/// counted them ("measured"), Fold estimated them from the input size
/// ("estimated"), or both ("mixed").
fn heal_usage_json(usage: &db::JobTokenUsage) -> serde_json::Value {
    serde_json::json!({
        "input_tokens": usage.totals.input_tokens,
        "total_tokens": usage.totals.total_tokens,
        "requests": usage.totals.requests,
        "estimated_requests": usage.totals.estimated_requests,
        "accuracy": usage.accuracy,
    })
}

/// One job log line for the same figures, saying plainly when they are an
/// estimate.
fn heal_usage_log_line(usage: &db::JobTokenUsage) -> String {
    if usage.totals.requests == 0 {
        return "Heal embedding usage: no embedding calls recorded".to_string();
    }
    let source = match usage.accuracy {
        db::TokenUsageAccuracy::Measured => "counted by the provider",
        db::TokenUsageAccuracy::Estimated => {
            "an estimate (the provider returned no counts; Fold counts about 4 bytes per token)"
        }
        db::TokenUsageAccuracy::Mixed => {
            "partly an estimate (the provider returned counts for some requests only)"
        }
    };
    format!(
        "Heal embedding usage: {} input tokens over {} requests, {}",
        usage.totals.input_tokens, usage.totals.requests, source
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_sentinels_match_on_variant_not_display() {
        let paused = Error::Internal("PAUSED:providers_unavailable".to_string());
        let cancelled = Error::Internal("CANCELLED".to_string());
        assert!(is_paused_sentinel(&paused));
        assert!(is_cancelled_sentinel(&cancelled));

        // The Display form carries an "Internal error: " prefix, so the old
        // `to_string().starts_with("PAUSED:")` comparison silently never
        // matched. Keep the sentinel checks on the variant's inner message.
        assert!(paused.to_string().starts_with("Internal error: "));

        assert!(!is_paused_sentinel(&Error::EmbeddingUnavailable(
            "x".into()
        )));
        assert!(!is_paused_sentinel(&Error::Internal("CANCELLED".into())));
        assert!(!is_cancelled_sentinel(&Error::Internal(
            "PAUSED:project".into()
        )));
    }

    // ── The guard in the worker (issue #54) ─────────────────────────

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};

    use crate::services::EmbeddingService;

    /// A counting embeddings endpoint that can be switched between
    /// answering and failing.
    struct ProviderStub {
        hits: Arc<AtomicUsize>,
        healthy: Arc<AtomicBool>,
        embeddings: Arc<EmbeddingService>,
        server: tokio::task::JoinHandle<()>,
    }

    async fn provider_stub(healthy: bool) -> ProviderStub {
        use axum::{extract::State, http::StatusCode, routing::post, Json, Router};
        use serde_json::json;

        let hits = Arc::new(AtomicUsize::new(0));
        let healthy = Arc::new(AtomicBool::new(healthy));
        let app = Router::new()
            .route(
                "/embeddings",
                post(
                    |State((hits, healthy)): State<(Arc<AtomicUsize>, Arc<AtomicBool>)>| async move {
                        hits.fetch_add(1, AtomicOrdering::SeqCst);
                        if healthy.load(AtomicOrdering::SeqCst) {
                            (
                                StatusCode::OK,
                                Json(json!({"data": [{"embedding": vec![0.01_f32; 768], "index": 0}]})),
                            )
                        } else {
                            (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({"error": {"message": "upstream is down"}})),
                            )
                        }
                    },
                ),
            )
            .with_state((hits.clone(), healthy.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let embeddings = Arc::new(
            EmbeddingService::from_config(&crate::config::EmbeddingConfig {
                providers: vec![crate::config::EmbeddingProvider {
                    name: "openai".to_string(),
                    base_url: format!("http://{address}"),
                    model: "text-embedding-3-small".to_string(),
                    api_key: "test-key".to_string(),
                    priority: 1,
                    search_priority: None,
                }],
                dimension: 768,
            })
            .unwrap(),
        );
        ProviderStub {
            hits,
            healthy,
            embeddings,
            server,
        }
    }

    /// An LLM that always answers, so the embedding half decides every
    /// verdict in these tests.
    async fn healthy_llm() -> (Arc<LlmService>, tokio::task::JoinHandle<()>) {
        use axum::{routing::post, Json, Router};
        use serde_json::json;

        let app = Router::new().route(
            "/chat/completions",
            post(|| async { Json(json!({"choices": [{"message": {"content": "ok"}}]})) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let llm = Arc::new(LlmService::from_config(&crate::config::LlmConfig {
            providers: vec![crate::config::LlmProvider {
                name: "test".to_string(),
                provider_type: Some("openai_compat".to_string()),
                base_url: format!("http://{address}"),
                model: "test".to_string(),
                api_key: "unused".to_string(),
                priority: 1,
                extra_headers: None,
            }],
        }));
        (llm, server)
    }

    const TEST_PROJECT: &str = "project-54";

    async fn worker_db() -> DbPool {
        let pool = db::init_pool(":memory:").await.unwrap();
        db::migrate(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO projects (id, slug, name, provider, root_path)
             VALUES (?, ?, ?, 'local', '/tmp/project-54')",
        )
        .bind(TEST_PROJECT)
        .bind(TEST_PROJECT)
        .bind(TEST_PROJECT)
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    fn test_worker(
        db: DbPool,
        embeddings: Arc<EmbeddingService>,
        llm: Arc<LlmService>,
    ) -> JobWorker {
        use crate::services::{FoldStorageService, QdrantService};

        let qdrant = Arc::new(
            QdrantService::new_unchecked(&fold_qdrant::QdrantConfig::new(
                "http://127.0.0.1:1",
                "test54_",
            ))
            .unwrap(),
        );
        let memory = MemoryService::new(
            db.clone(),
            qdrant,
            embeddings.clone(),
            llm.clone(),
            Arc::new(FoldStorageService::new()),
        );
        let commit_indexer = CommitIndexerService::new(db.clone(), memory.clone());
        let indexer = IndexerService::new(memory.clone(), llm.clone());
        JobWorker::new(
            db,
            memory,
            commit_indexer,
            Arc::new(GitHubService::new()),
            Arc::new(GitLocalService::with_base_dir("./test-repos")),
            indexer,
            llm.clone(),
            Arc::new(EventBroadcaster::new()),
            PathBuf::from("./test-repos"),
            IndexGuard::new(llm, embeddings),
        )
    }

    /// Drive the embedding breaker open with real calls, then forget what
    /// they cost.
    async fn arm_breaker(stub: &ProviderStub) {
        for _ in 0..3 {
            let _ = stub.embeddings.embed_single("real work").await;
        }
        assert!(stub.embeddings.is_in_error_state().await);
        stub.hits.store(0, AtomicOrdering::SeqCst);
    }

    async fn job_log_messages(db: &DbPool, job_id: &str) -> Vec<(String, String)> {
        sqlx::query_as::<_, (String, String)>(
            "SELECT level, message FROM job_logs WHERE job_id = ? ORDER BY id",
        )
        .bind(job_id)
        .fetch_all(db)
        .await
        .unwrap()
    }

    /// A heal job the guard refuses COMPLETES, with the reason on its log.
    /// Returning an error instead would reach retry_job_owned and spend
    /// the job's bounded retries on a provider that is down, and an
    /// operator would read "failed" where the truth is "never started".
    #[tokio::test]
    async fn a_refused_heal_job_completes_with_the_reason_logged() {
        let pool = worker_db().await;
        let stub = provider_stub(false).await;
        arm_breaker(&stub).await;
        let (llm, llm_server) = healthy_llm().await;
        let worker = test_worker(pool.clone(), stub.embeddings.clone(), llm);

        let job_id = crate::models::new_id();
        db::create_project_job_deduplicated(
            &pool,
            db::CreateJob::new(job_id.clone(), JobType::HealEmbeddings)
                .with_project(TEST_PROJECT)
                .with_payload(serde_json::json!({
                    "missing_rows": 12,
                    "mode": "in_place",
                    "requested_via": "startup_scan",
                })),
        )
        .await
        .unwrap();
        let claimed = db::claim_job(&pool, worker.worker_id())
            .await
            .unwrap()
            .expect("the job is claimable");
        assert_eq!(claimed.id, job_id);

        worker
            .process_job(&job_id, "heal_embeddings")
            .await
            .expect("a refusal must not fail the job");

        let job = db::get_job(&pool, &job_id).await.unwrap();
        assert_eq!(job.status, "completed", "not failed, not retrying");
        let logs = job_log_messages(&pool, &job_id).await;
        assert!(
            logs.iter()
                .any(|(level, message)| level == "warn" && message.contains("Skipped")),
            "the refusal is on the job log: {logs:?}"
        );
        // One probe for the whole job, and no per-row embedding calls.
        assert_eq!(stub.hits.load(AtomicOrdering::SeqCst), 1);

        stub.server.abort();
        llm_server.abort();
    }

    /// A worker over an already indexed project, sharing its services.
    fn heal_worker(p: &crate::services::memory::heal_tests::IndexedProject) -> JobWorker {
        let commit_indexer = CommitIndexerService::new(p.db.clone(), p.memory.clone());
        let indexer = IndexerService::new(p.memory.clone(), p.llm.clone());
        JobWorker::new(
            p.db.clone(),
            p.memory.clone(),
            commit_indexer,
            Arc::new(GitHubService::new()),
            Arc::new(GitLocalService::with_base_dir("./test-repos")),
            indexer,
            p.llm.clone(),
            Arc::new(EventBroadcaster::new()),
            PathBuf::from("./test-repos"),
            IndexGuard::new(p.llm.clone(), p.embeddings.service.clone()),
        )
    }

    /// Queue an operator-requested heal and claim it as `worker`.
    async fn claimed_heal_job(pool: &DbPool, worker: &JobWorker, project_id: &str) -> String {
        let job_id = crate::models::new_id();
        db::create_project_job_deduplicated(
            pool,
            db::CreateJob::new(job_id.clone(), JobType::HealEmbeddings)
                .with_project(project_id)
                .with_payload(serde_json::json!({"mode": "in_place", "requested_via": "api"})),
        )
        .await
        .unwrap();
        db::claim_job_by_id(pool, &job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("the job is claimable");
        job_id
    }

    /// A cancel that lands mid-heal ends the job cancelled after one call,
    /// not after the rest of the project.
    #[tokio::test]
    async fn a_cancelled_heal_job_stops_after_one_call() {
        use crate::services::memory::heal_tests::{indexed_project, StopOnNextEmbed};

        let p = indexed_project().await;
        p.lose_vectors().await;
        let worker = heal_worker(&p);
        let job_id = claimed_heal_job(&p.db, &worker, &p.project_id).await;

        p.embeddings
            .stop_on_next_embed(StopOnNextEmbed::CancelJob(job_id.clone()));
        let err = worker
            .process_job(&job_id, "heal_embeddings")
            .await
            .expect_err("a cancelled heal does not complete");

        assert!(is_cancelled_sentinel(&err), "{err:?}");
        assert_eq!(p.embeddings.take_inputs().len(), 1);
        assert_eq!(
            db::get_job(&p.db, &job_id).await.unwrap().status,
            "cancelled"
        );
        p.stop();
    }

    /// A project pause parks a running heal (paused by the project, so a
    /// provider recovery cannot restart it); a resume finishes it, and no
    /// row is paid for twice.
    #[tokio::test]
    async fn a_paused_heal_job_parks_and_resumes_without_repeating_calls() {
        use crate::services::memory::heal_tests::{indexed_project, StopOnNextEmbed};

        let p = indexed_project().await;
        let rows = p.indexed_inputs.len();
        p.lose_vectors().await;
        let worker = heal_worker(&p);
        let job_id = claimed_heal_job(&p.db, &worker, &p.project_id).await;

        p.embeddings
            .stop_on_next_embed(StopOnNextEmbed::PauseProject(p.project_id.clone()));
        let err = worker
            .process_job(&job_id, "heal_embeddings")
            .await
            .expect_err("a paused heal does not complete");

        assert!(is_paused_sentinel(&err), "{err:?}");
        let mut sent = p.embeddings.take_inputs();
        assert_eq!(sent.len(), 1, "one call, then the pause holds");
        let job = db::get_job(&p.db, &job_id).await.unwrap();
        assert_eq!(job.status, "paused");
        assert_eq!(
            db::resume_paused_jobs(&p.db, None).await.unwrap(),
            0,
            "a provider recovery does not resume a project-paused heal"
        );

        db::resume_project(&p.db, &p.project_id).await.unwrap();
        db::claim_job_by_id(&p.db, &job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("the resumed job is claimable");
        worker
            .process_job(&job_id, "heal_embeddings")
            .await
            .expect("the resumed heal completes");

        sent.extend(p.embeddings.take_inputs());
        assert_eq!(sent.len(), rows, "each row embedded once across the pause");
        sent.sort();
        let mut indexed = p.indexed_inputs.clone();
        indexed.sort();
        assert_eq!(sent, indexed);
        p.stop();
    }

    /// A finished heal states what its embedding calls cost and whether
    /// the provider counted it: this stub returns no counts, so the figure
    /// is Fold's estimate and says so.
    #[tokio::test]
    async fn a_finished_heal_reports_its_usage_and_labels_an_estimate() {
        use crate::services::memory::heal_tests::indexed_project;

        let p = indexed_project().await;
        let rows = p.indexed_inputs.len();
        p.lose_vectors().await;
        let worker = heal_worker(&p);
        let job_id = claimed_heal_job(&p.db, &worker, &p.project_id).await;
        worker
            .process_job(&job_id, "heal_embeddings")
            .await
            .expect("the heal completes");

        let sent = p.embeddings.take_inputs();
        assert_eq!(sent.len(), rows);
        let expected_tokens: i64 = sent
            .iter()
            .map(|text| crate::services::token_usage::estimate_tokens(text))
            .sum();
        let job = db::get_job(&p.db, &job_id).await.unwrap();
        let result: serde_json::Value =
            serde_json::from_str(job.result.as_deref().expect("a result")).unwrap();
        let usage = &result["usage"];
        assert_eq!(usage["requests"], serde_json::json!(rows));
        assert_eq!(usage["estimated_requests"], serde_json::json!(rows));
        assert_eq!(usage["accuracy"], serde_json::json!("estimated"));
        assert_eq!(usage["input_tokens"], serde_json::json!(expected_tokens));

        let logs = job_log_messages(&p.db, &job_id).await;
        assert!(
            logs.iter().any(|(_, m)| m
                == &format!(
                    "Heal embedding usage: {expected_tokens} input tokens over {rows} requests, an estimate (the provider returned no counts; Fold counts about 4 bytes per token)"
                )),
            "{logs:?}"
        );
        p.stop();
    }

    #[test]
    fn heal_usage_line_says_who_counted() {
        let usage = |requests, estimated_requests| {
            let totals = db::ProjectTokenUsageTotals {
                input_tokens: 10,
                total_tokens: 10,
                requests,
                estimated_requests,
                ..Default::default()
            };
            db::JobTokenUsage {
                job_id: "j".into(),
                project_id: "p".into(),
                operation: db::ProjectTokenUsageOperation::Indexing,
                accuracy: totals.accuracy(),
                totals,
                updated_at: chrono::Utc::now(),
            }
        };
        assert!(heal_usage_log_line(&usage(2, 0)).ends_with("counted by the provider"));
        assert!(heal_usage_log_line(&usage(2, 1)).contains("partly an estimate"));
        assert!(heal_usage_log_line(&usage(2, 2)).contains(", an estimate ("));
        assert_eq!(heal_usage_json(&usage(2, 2))["accuracy"], "estimated");
    }

    /// Ten concurrent claim-gate checks cost one provider call: the gate,
    /// the recovery loop and every other caller share the guard's cached
    /// answer instead of each probing a provider that is already sick.
    #[tokio::test]
    async fn concurrent_provider_checks_cost_one_call() {
        let pool = worker_db().await;
        let stub = provider_stub(false).await;
        arm_breaker(&stub).await;
        let (llm, llm_server) = healthy_llm().await;
        let worker = test_worker(pool, stub.embeddings.clone(), llm);

        let mut handles = Vec::new();
        for _ in 0..10 {
            let worker = worker.clone();
            handles.push(tokio::spawn(async move {
                worker.check_providers_available().await
            }));
        }
        for handle in handles {
            assert!(!handle.await.unwrap());
        }
        assert_eq!(stub.hits.load(AtomicOrdering::SeqCst), 1);

        stub.server.abort();
        llm_server.abort();
    }

    /// Paused jobs stay paused while the probe says no, and resume once it
    /// says yes. Resuming on the breaker's optimism window instead would
    /// flap the whole queue between resume and re-pause every interval.
    #[tokio::test]
    async fn paused_jobs_resume_only_on_a_live_probe() {
        let pool = worker_db().await;
        let stub = provider_stub(false).await;
        arm_breaker(&stub).await;
        let (llm, llm_server) = healthy_llm().await;

        let job_id = crate::models::new_id();
        db::create_project_job_deduplicated(
            &pool,
            db::CreateJob::new(job_id.clone(), JobType::ReindexRepo).with_project(TEST_PROJECT),
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE jobs SET status = 'paused', blocked_reason = 'provider_unavailable'
             WHERE id = ?",
        )
        .bind(&job_id)
        .execute(&pool)
        .await
        .unwrap();

        let worker = test_worker(pool.clone(), stub.embeddings.clone(), llm.clone());
        assert_eq!(
            worker.resume_paused_jobs_if_recovered().await.unwrap(),
            None,
            "a failing probe resumes nothing"
        );
        assert_eq!(db::get_job(&pool, &job_id).await.unwrap().status, "paused");
        assert_eq!(stub.hits.load(AtomicOrdering::SeqCst), 1);

        // The provider comes back. A fresh worker stands in for the next
        // probe window, since the cached answer is deliberately sticky.
        stub.healthy.store(true, AtomicOrdering::SeqCst);
        let recovered = test_worker(pool.clone(), stub.embeddings.clone(), llm);
        assert_eq!(
            recovered.resume_paused_jobs_if_recovered().await.unwrap(),
            Some(1),
            "a succeeding probe resumes the queue once"
        );
        assert_eq!(db::get_job(&pool, &job_id).await.unwrap().status, "pending");

        stub.server.abort();
        llm_server.abort();
    }

    /// The deferred-work sweep asks once per sweep and no-ops on a
    /// refusal. The check belongs here, not inside the sweep's
    /// transaction: a probe holding a database lock open across a network
    /// call is a different outage.
    #[tokio::test]
    async fn the_deferred_work_sweep_no_ops_while_the_provider_is_down() {
        let pool = worker_db().await;
        let stub = provider_stub(false).await;
        arm_breaker(&stub).await;
        let (llm, llm_server) = healthy_llm().await;
        let worker = test_worker(pool, stub.embeddings.clone(), llm);

        assert!(worker.sweep_due_project_resumes().await.unwrap().is_none());
        // A second sweep within the TTL costs nothing and says nothing.
        assert!(worker.sweep_due_project_resumes().await.unwrap().is_none());
        assert_eq!(
            stub.hits.load(AtomicOrdering::SeqCst),
            1,
            "one probe for the sweep, whatever the sweep rate"
        );

        stub.server.abort();
        llm_server.abort();
    }

    #[test]
    fn push_errors_should_fail_job_keeps_issue_48_semantics() {
        // New failure(s) with nothing indexed: fail the job into retry.
        assert!(push_errors_should_fail_job(0, 1, 0));
        assert!(push_errors_should_fail_job(0, 2, 1));
        // All failures already known from prior markers: complete with failed count.
        assert!(!push_errors_should_fail_job(0, 1, 1));
        assert!(!push_errors_should_fail_job(0, 3, 3));
        // Partial success or clean pass: never trips the all-failed rule.
        assert!(!push_errors_should_fail_job(1, 1, 0));
        assert!(!push_errors_should_fail_job(0, 0, 0));
    }

    /// End-to-end check of `process_index_repo`:
    /// - A push containing one skipped (`Ok(false)`, e.g. tiny/unreadable) file
    ///   plus one newly failing file has `indexed == 0, failed == 1`, so it
    ///   errors into retry (issue #48 parity with `index_project`) and writes
    ///   an `index_failed` marker for the failing file.
    /// - Re-running a push for that now-known failing file completes with its
    ///   failed count instead of retrying in a loop.
    /// - A push containing only skipped files (`failed == 0`) completes cleanly.
    #[tokio::test]
    async fn process_index_repo_separates_skipped_from_indexed_for_issue_48() {
        use axum::{http::StatusCode, routing::post, Json, Router};
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        // Tiny file returns Ok(false) (settled skip, no provider call).
        std::fs::write(dir.path().join("tiny.md"), "x").unwrap();
        // Normal single-line file triggers the stub 400 embedding rejection.
        std::fs::write(
            dir.path().join("broken.md"),
            "A single-line pushed file whose embedding request will be rejected with 400.",
        )
        .unwrap();
        let root = dir.path().to_string_lossy().to_string();

        let pool = db::init_pool(":memory:").await.unwrap();
        db::migrate(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO projects (id, slug, name, provider, root_path) \
             VALUES ('push-proj', 'push-proj', 'Push Proj', 'local', ?)",
        )
        .bind(&root)
        .execute(&pool)
        .await
        .unwrap();

        let app = Router::new().route(
            "/embeddings",
            post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": {
                            "message": "Invalid 'input': rejected for test",
                            "type": "invalid_request_error"
                        }
                    })),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let emb_server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let embeddings = Arc::new(
            EmbeddingService::from_config(&crate::config::EmbeddingConfig {
                providers: vec![crate::config::EmbeddingProvider {
                    name: "openai".to_string(),
                    base_url: format!("http://{address}"),
                    model: "text-embedding-3-small".to_string(),
                    api_key: "test-key".to_string(),
                    priority: 1,
                    search_priority: None,
                }],
                dimension: 768,
            })
            .unwrap(),
        );
        let (llm, llm_server) = healthy_llm().await;
        let worker = test_worker(pool.clone(), embeddings, llm);

        // Job 1: 1 skipped (tiny.md) + 1 new failure (broken.md).
        // Must return Err because indexed == 0 and broken.md is a NEW failure.
        let job1 = "push-job-1".to_string();
        db::create_job(
            &pool,
            db::CreateJob::new(job1.clone(), JobType::IndexRepo)
                .with_project("push-proj")
                .with_payload(json!({"files": ["tiny.md", "broken.md"]})),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE jobs SET status = 'running' WHERE id = ?")
            .bind(&job1)
            .execute(&pool)
            .await
            .unwrap();

        let err = worker
            .process_index_repo(&job1)
            .await
            .expect_err("skip + new failure must fail the push job into retry");
        assert!(err.to_string().contains("All 1 files failed"));
        assert_eq!(
            db::list_index_failed_paths(&pool, "push-proj")
                .await
                .unwrap(),
            vec!["broken.md".to_string()]
        );

        // Job 2: retry same pair now that broken.md carries an index_failed marker.
        // Must complete (issue #48) instead of retrying in a loop.
        let job2 = "push-job-2".to_string();
        db::create_job(
            &pool,
            db::CreateJob::new(job2.clone(), JobType::IndexRepo)
                .with_project("push-proj")
                .with_payload(json!({"files": ["tiny.md", "broken.md"]})),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE jobs SET status = 'running' WHERE id = ?")
            .bind(&job2)
            .execute(&pool)
            .await
            .unwrap();

        worker
            .process_index_repo(&job2)
            .await
            .expect("known-failure-only push must complete under issue #48");

        // Job 3: only skipped files -> completes cleanly with 0 failures.
        let job3 = "push-job-3".to_string();
        db::create_job(
            &pool,
            db::CreateJob::new(job3.clone(), JobType::IndexRepo)
                .with_project("push-proj")
                .with_payload(json!({"files": ["tiny.md"]})),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE jobs SET status = 'running' WHERE id = ?")
            .bind(&job3)
            .execute(&pool)
            .await
            .unwrap();

        worker
            .process_index_repo(&job3)
            .await
            .expect("skip-only push must complete cleanly");
        assert_eq!(
            db::get_job(&pool, &job3).await.unwrap().processed_items,
            1,
            "a skipped file has been dealt with"
        );

        emb_server.abort();
        llm_server.abort();
    }

    // ── Pause and auto-resume when no LLM provider answers ──────────

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum LlmStubMode {
        Healthy,
        Auth401,
        Server500,
        ProbePassesCallsFail401,
        TransientBlip,
    }

    struct ConfigurableLlmStub {
        base_url: String,
        mode: Arc<std::sync::Mutex<LlmStubMode>>,
        probe_hits: Arc<AtomicUsize>,
        real_hits: Arc<AtomicUsize>,
        llm: Arc<LlmService>,
        server: tokio::task::JoinHandle<()>,
    }

    impl ConfigurableLlmStub {
        fn set_mode(&self, mode: LlmStubMode) {
            *self.mode.lock().unwrap() = mode;
        }
    }

    #[derive(Clone)]
    struct LlmStubState {
        mode: Arc<std::sync::Mutex<LlmStubMode>>,
        probe_hits: Arc<AtomicUsize>,
        real_hits: Arc<AtomicUsize>,
        blip_fired: Arc<AtomicBool>,
    }

    async fn configurable_llm_stub(initial_mode: LlmStubMode) -> ConfigurableLlmStub {
        use axum::{
            extract::State, http::StatusCode, response::IntoResponse, routing::post, Json, Router,
        };
        use serde_json::{json, Value};

        let mode = Arc::new(std::sync::Mutex::new(initial_mode));
        let probe_hits = Arc::new(AtomicUsize::new(0));
        let real_hits = Arc::new(AtomicUsize::new(0));
        let blip_fired = Arc::new(AtomicBool::new(false));

        let state = LlmStubState {
            mode: mode.clone(),
            probe_hits: probe_hits.clone(),
            real_hits: real_hits.clone(),
            blip_fired: blip_fired.clone(),
        };
        let app = Router::new()
            .route(
                "/chat/completions",
                post(
                    |State(state): State<LlmStubState>, Json(body): Json<Value>| async move {
                        let prompt = body["messages"][0]["content"].as_str().unwrap_or("");
                        let max_tokens = body["max_tokens"].as_u64().unwrap_or(0);
                        let is_probe = prompt == "ping" && max_tokens == 1;
                        if is_probe {
                            state.probe_hits.fetch_add(1, AtomicOrdering::SeqCst);
                        } else {
                            state.real_hits.fetch_add(1, AtomicOrdering::SeqCst);
                        }

                        let current = *state.mode.lock().unwrap();
                        let should_fail: Option<(StatusCode, &'static str)> = match current {
                            LlmStubMode::Healthy => None,
                            LlmStubMode::Auth401 => {
                                Some((StatusCode::UNAUTHORIZED, "No model to run on"))
                            }
                            LlmStubMode::Server500 => {
                                Some((StatusCode::INTERNAL_SERVER_ERROR, "upstream internal error"))
                            }
                            LlmStubMode::ProbePassesCallsFail401 => {
                                if is_probe {
                                    None
                                } else {
                                    Some((StatusCode::UNAUTHORIZED, "No model to run on"))
                                }
                            }
                            LlmStubMode::TransientBlip => {
                                if !is_probe && !state.blip_fired.swap(true, AtomicOrdering::SeqCst)
                                {
                                    Some((StatusCode::UNAUTHORIZED, "transient blip"))
                                } else {
                                    None
                                }
                            }
                        };

                        if let Some((status, msg)) = should_fail {
                            return (status, Json(json!({"error": {"message": msg}})))
                                .into_response();
                        }

                        let n = prompt.matches("### Section ").count();
                        let content = if is_probe {
                            "ok".to_string()
                        } else if n > 0 && prompt.contains("\"sections\"") {
                            let sections: Vec<Value> = (1..=n)
                                .map(|id| {
                                    json!({
                                        "id": id,
                                        "title": format!("Section {id}"),
                                        "summary": format!("Summary for section {id}.")
                                    })
                                })
                                .collect();
                            json!({
                                "sections": sections,
                                "file": {
                                    "title": "Guide",
                                    "summary": "A multi-section guide document.",
                                    "keywords": ["guide", "sections"],
                                    "tags": ["docs"],
                                    "created_date": null
                                }
                            })
                            .to_string()
                        } else {
                            "A concise summary.".to_string()
                        };
                        Json(json!({"choices": [{"message": {"content": content}}]}))
                            .into_response()
                    },
                ),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let llm = Arc::new(LlmService::from_config(&crate::config::LlmConfig {
            providers: vec![crate::config::LlmProvider {
                name: "test".to_string(),
                provider_type: Some("openai_compat".to_string()),
                base_url: format!("http://{address}"),
                model: "test".to_string(),
                api_key: "unused".to_string(),
                priority: 1,
                extra_headers: None,
            }],
        }));
        ConfigurableLlmStub {
            base_url: format!("http://{address}"),
            mode,
            probe_hits,
            real_hits,
            llm,
            server,
        }
    }

    /// Two markdown sections large enough to split into two chunks and
    /// therefore require LLM summarisation.
    fn two_chunk_markdown() -> String {
        let para_a: String = (1..=60)
            .map(|i| {
                format!("Line {i} of section one explains how background indexing pauses cleanly on outages.\n")
            })
            .collect();
        let para_b: String = (1..=60)
            .map(|i| {
                format!("Line {i} of section two explains how the recovery loop resumes paused work later.\n")
            })
            .collect();
        format!("# Section One\n\n{para_a}\n# Section Two\n\n{para_b}")
    }

    async fn project_in_tempdir(project_id: &str) -> (DbPool, tempfile::TempDir) {
        let pool = db::init_pool(":memory:").await.unwrap();
        db::migrate(&pool).await.unwrap();
        let dir = tempfile::TempDir::new().unwrap();
        let root_str = dir.path().to_string_lossy().to_string();
        sqlx::query(
            "INSERT INTO projects (id, slug, name, provider, root_path)
             VALUES (?, ?, ?, 'local', ?)",
        )
        .bind(project_id)
        .bind(project_id)
        .bind(project_id)
        .bind(&root_str)
        .execute(&pool)
        .await
        .unwrap();
        (pool, dir)
    }

    fn worker_with_stub_qdrant(
        db: DbPool,
        embeddings: Arc<EmbeddingService>,
        llm: Arc<LlmService>,
    ) -> (JobWorker, MemoryService) {
        use crate::services::{FoldStorageService, QdrantService};

        let qdrant = Arc::new(
            QdrantService::new_stub_store(&fold_qdrant::QdrantConfig::new(
                "http://127.0.0.1:1",
                "llm_pause_",
            ))
            .unwrap(),
        );
        let memory = MemoryService::new(
            db.clone(),
            qdrant,
            embeddings.clone(),
            llm.clone(),
            Arc::new(FoldStorageService::new()),
        );
        let commit_indexer = CommitIndexerService::new(db.clone(), memory.clone());
        let indexer = IndexerService::new(memory.clone(), llm.clone());
        let worker = JobWorker::new(
            db,
            memory.clone(),
            commit_indexer,
            Arc::new(GitHubService::new()),
            Arc::new(GitLocalService::with_base_dir("./test-repos")),
            indexer,
            llm.clone(),
            Arc::new(EventBroadcaster::new()),
            PathBuf::from("./test-repos"),
            IndexGuard::new(llm, embeddings),
        );
        (worker, memory)
    }

    /// Push route (`notify-changes` / webhook `index_repo`) with a 401 LLM
    /// pauses `provider_unavailable` with zero retries spent, stays paused
    /// while 401 persists, and auto-resumes + indexes once a model connects.
    #[tokio::test]
    async fn push_index_repo_pauses_on_llm_401_and_resumes_after_connect() {
        let (pool, dir) = project_in_tempdir("proj-push-401").await;
        std::fs::write(dir.path().join("guide.md"), two_chunk_markdown()).unwrap();

        let embed_stub = provider_stub(true).await;
        let llm_stub = configurable_llm_stub(LlmStubMode::Auth401).await;
        let (worker, memory) = worker_with_stub_qdrant(
            pool.clone(),
            embed_stub.embeddings.clone(),
            llm_stub.llm.clone(),
        );

        let job_id = crate::models::new_id();
        db::create_job(
            &pool,
            db::CreateJob::new(job_id.clone(), JobType::IndexRepo)
                .with_project("proj-push-401")
                .with_payload(serde_json::json!({"files": ["guide.md"]})),
        )
        .await
        .unwrap();
        db::claim_job_by_id(&pool, &job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("push job is claimable");

        let err = worker
            .process_job(&job_id, "index_repo")
            .await
            .expect_err("401 LLM must pause the push job");
        assert!(is_paused_sentinel(&err), "{err:?}");

        let job = db::get_job(&pool, &job_id).await.unwrap();
        assert_eq!(job.status, "paused");
        assert_eq!(job.blocked_reason.as_deref(), Some("provider_unavailable"));
        assert_eq!(job.retry_count.unwrap_or(0), 0, "no retries spent");
        assert!(!*worker.inner.providers_available.read().await);
        assert_eq!(llm_stub.probe_hits.load(AtomicOrdering::SeqCst), 1);

        // Recovery loop stays paused while 401 continues, reusing the cached probe.
        assert_eq!(
            worker.resume_paused_jobs_if_recovered().await.unwrap(),
            None
        );
        assert_eq!(db::get_job(&pool, &job_id).await.unwrap().status, "paused");
        assert_eq!(llm_stub.probe_hits.load(AtomicOrdering::SeqCst), 1);

        // Even after the 30 s probe TTL expires, a still-401 LLM stays paused
        // on one fresh live probe (never resumes on closed-breaker optimism).
        worker.inner.guard.expire_probe_cache().await;
        assert_eq!(
            worker.resume_paused_jobs_if_recovered().await.unwrap(),
            None
        );
        assert_eq!(db::get_job(&pool, &job_id).await.unwrap().status, "paused");
        assert_eq!(llm_stub.probe_hits.load(AtomicOrdering::SeqCst), 2);

        // A chat model connects. On the next 30 s probe window, the live probe
        // passes, resumes the job, and the same worker indexes guide.md.
        llm_stub.set_mode(LlmStubMode::Healthy);
        worker.inner.guard.expire_probe_cache().await;
        assert_eq!(
            worker.resume_paused_jobs_if_recovered().await.unwrap(),
            Some(1)
        );
        assert_eq!(llm_stub.probe_hits.load(AtomicOrdering::SeqCst), 3);
        assert_eq!(db::get_job(&pool, &job_id).await.unwrap().status, "pending");

        db::claim_job_by_id(&pool, &job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("resumed job is claimable");
        worker
            .process_job(&job_id, "index_repo")
            .await
            .expect("resumed push job completes once LLM answers");

        let done = db::get_job(&pool, &job_id).await.unwrap();
        assert_eq!(done.status, "completed");
        let indexed = memory
            .list_indexed_file_paths("proj-push-401")
            .await
            .unwrap();
        assert!(
            indexed.iter().any(|p| p == "guide.md"),
            "guide.md must be indexed after resume: {indexed:?}"
        );

        embed_stub.server.abort();
        llm_stub.server.abort();
    }

    /// Project walk (`reindex_repo`) with a 401 LLM pauses `provider_unavailable`
    /// without writing `index_failed` markers or pruning orphans, then completes
    /// and prunes orphans once a model connects.
    #[tokio::test]
    async fn walk_reindex_repo_pauses_on_llm_401_and_resumes_after_connect() {
        let (pool, dir) = project_in_tempdir("proj-walk-401").await;
        std::fs::write(dir.path().join("guide.md"), two_chunk_markdown()).unwrap();

        let embed_stub = provider_stub(true).await;
        let llm_stub = configurable_llm_stub(LlmStubMode::Auth401).await;
        let (worker, memory) = worker_with_stub_qdrant(
            pool.clone(),
            embed_stub.embeddings.clone(),
            llm_stub.llm.clone(),
        );

        // Pre-existing orphan row: must NOT be removed when the walk stalls.
        memory
            .add_index_skip_marker(
                "proj-walk-401",
                "orphan-row",
                "gone.md",
                std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        let job_id = crate::models::new_id();
        db::create_job(
            &pool,
            db::CreateJob::new(job_id.clone(), JobType::ReindexRepo).with_project("proj-walk-401"),
        )
        .await
        .unwrap();
        db::claim_job_by_id(&pool, &job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("walk job is claimable");

        let err = worker
            .process_job(&job_id, "reindex_repo")
            .await
            .expect_err("401 LLM must pause the walk job");
        assert!(is_paused_sentinel(&err), "{err:?}");

        let job = db::get_job(&pool, &job_id).await.unwrap();
        assert_eq!(job.status, "paused");
        assert_eq!(job.blocked_reason.as_deref(), Some("provider_unavailable"));
        assert_eq!(job.retry_count.unwrap_or(0), 0);

        // No failure marker written for guide.md, and orphan kept intact.
        let guide_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM memories WHERE project_id = 'proj-walk-401' AND file_path = 'guide.md'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            guide_rows, 0,
            "outage must not write an index_failed marker"
        );
        let orphan_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM memories WHERE project_id = 'proj-walk-401' AND file_path = 'gone.md'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(orphan_rows, 1, "stalled walk must not prune orphans");

        // Model connects: after the probe TTL expires, the recovery loop
        // live-probes, resumes the walk, indexes guide.md, and prunes the orphan.
        llm_stub.set_mode(LlmStubMode::Healthy);
        worker.inner.guard.expire_probe_cache().await;
        assert_eq!(
            worker.resume_paused_jobs_if_recovered().await.unwrap(),
            Some(1)
        );
        db::claim_job_by_id(&pool, &job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("resumed walk job is claimable");
        worker
            .process_job(&job_id, "reindex_repo")
            .await
            .expect("resumed walk completes");

        assert_eq!(
            db::get_job(&pool, &job_id).await.unwrap().status,
            "completed"
        );
        let indexed = memory
            .list_indexed_file_paths("proj-walk-401")
            .await
            .unwrap();
        assert!(indexed.iter().any(|p| p == "guide.md"));
        let orphan_after: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM memories WHERE project_id = 'proj-walk-401' AND file_path = 'gone.md'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(orphan_after, 0, "completed walk prunes the orphan");

        embed_stub.server.abort();
        llm_stub.server.abort();
    }

    /// A reindex job of an already indexed project counts the files it has
    /// checked, not the files an earlier pass left indexed: while it waits
    /// for a file slot it shows none done, out of a known total.
    #[tokio::test]
    async fn a_reindex_waiting_for_a_file_slot_shows_no_files_done() {
        const FILES: i32 = 12;

        async fn job_when(
            pool: &DbPool,
            job_id: &str,
            what: &str,
            ready: impl Fn(&db::Job) -> bool,
        ) -> db::Job {
            for _ in 0..600 {
                let job = db::get_job(pool, job_id).await.unwrap();
                if ready(&job) {
                    return job;
                }
                sleep(Duration::from_millis(50)).await;
            }
            panic!("the job never showed {what}");
        }

        let (pool, dir) = project_in_tempdir("proj-progress").await;
        for i in 0..FILES {
            std::fs::write(dir.path().join(format!("tiny-{i}.md")), "x").unwrap();
        }
        let embed_stub = provider_stub(true).await;
        let (llm, llm_server) = healthy_llm().await;
        let (worker, memory) =
            worker_with_stub_qdrant(pool.clone(), embed_stub.embeddings.clone(), llm);

        let mut jobs = Vec::new();
        for _ in 0..2 {
            let job_id = crate::models::new_id();
            db::create_job(
                &pool,
                db::CreateJob::new(job_id.clone(), JobType::ReindexRepo)
                    .with_project("proj-progress"),
            )
            .await
            .unwrap();
            jobs.push(job_id);
        }

        // First pass: every file is settled, so the next one finds them all
        // already dealt with.
        db::claim_job_by_id(&pool, &jobs[0], worker.worker_id())
            .await
            .unwrap()
            .expect("first pass is claimable");
        worker.process_job(&jobs[0], "reindex_repo").await.unwrap();
        assert_eq!(
            memory
                .list_indexed_file_paths("proj-progress")
                .await
                .unwrap()
                .len(),
            FILES as usize
        );

        // Second pass, with every file slot taken by other jobs.
        let others = worker.inner.indexer.occupy_file_slots();
        db::claim_job_by_id(&pool, &jobs[1], worker.worker_id())
            .await
            .unwrap()
            .expect("second pass is claimable");
        let second = {
            let worker = worker.clone();
            let job_id = jobs[1].clone();
            tokio::spawn(async move { worker.process_job(&job_id, "reindex_repo").await })
        };
        let waiting = job_when(&pool, &jobs[1], "its total", |job| {
            job.total_items.is_some()
        })
        .await;
        assert_eq!(waiting.status, "running");
        assert_eq!(waiting.total_items, Some(FILES));
        assert_eq!(waiting.processed_items, 0, "nothing is done while waiting");

        drop(others);
        second.await.unwrap().unwrap();
        // The last report is written off-thread.
        job_when(&pool, &jobs[1], "every file done", |job| {
            job.processed_items == FILES
        })
        .await;

        embed_stub.server.abort();
        llm_server.abort();
    }

    /// Push route with a 500-returning LLM pauses `provider_unavailable`
    /// instead of exhausting retries into `failed`, then resumes and indexes
    /// once the provider recovers.
    #[tokio::test]
    async fn push_index_repo_pauses_on_llm_500_and_resumes_after_connect() {
        let (pool, dir) = project_in_tempdir("proj-push-500").await;
        std::fs::write(dir.path().join("guide.md"), two_chunk_markdown()).unwrap();

        let embed_stub = provider_stub(true).await;
        let llm_stub = configurable_llm_stub(LlmStubMode::Server500).await;
        let (worker, memory) = worker_with_stub_qdrant(
            pool.clone(),
            embed_stub.embeddings.clone(),
            llm_stub.llm.clone(),
        );

        let job_id = crate::models::new_id();
        db::create_job(
            &pool,
            db::CreateJob::new(job_id.clone(), JobType::IndexRepo)
                .with_project("proj-push-500")
                .with_payload(serde_json::json!({"files": ["guide.md"]})),
        )
        .await
        .unwrap();
        db::claim_job_by_id(&pool, &job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("job claimable");

        let err = worker
            .process_job(&job_id, "index_repo")
            .await
            .expect_err("500 LLM must pause the job");
        assert!(is_paused_sentinel(&err), "{err:?}");

        let job = db::get_job(&pool, &job_id).await.unwrap();
        assert_eq!(job.status, "paused");
        assert_eq!(job.blocked_reason.as_deref(), Some("provider_unavailable"));
        assert_eq!(job.retry_count.unwrap_or(0), 0);
        assert_eq!(
            worker.resume_paused_jobs_if_recovered().await.unwrap(),
            None
        );

        llm_stub.set_mode(LlmStubMode::Healthy);
        worker.inner.guard.expire_probe_cache().await;
        assert_eq!(
            worker.resume_paused_jobs_if_recovered().await.unwrap(),
            Some(1)
        );
        db::claim_job_by_id(&pool, &job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("resumed job claimable");
        worker
            .process_job(&job_id, "index_repo")
            .await
            .expect("resumed job completes");

        assert_eq!(
            db::get_job(&pool, &job_id).await.unwrap().status,
            "completed"
        );
        let indexed = memory
            .list_indexed_file_paths("proj-push-500")
            .await
            .unwrap();
        assert!(indexed.iter().any(|p| p == "guide.md"));

        embed_stub.server.abort();
        llm_stub.server.abort();
    }

    /// Boot-window case: a local router passes the 1-token probe at startup
    /// but fails real summarisation calls until a working model is connected.
    /// The pushed job must pause `provider_unavailable` (never spending retries
    /// into `failed`) and index the file automatically on the recovery tick
    /// after the model connects, with nothing pressed.
    #[tokio::test]
    async fn probe_passing_call_failing_boot_window_pauses_and_indexes_after_connect() {
        let (pool, dir) = project_in_tempdir("proj-boot-win").await;
        std::fs::write(dir.path().join("guide.md"), two_chunk_markdown()).unwrap();

        let embed_stub = provider_stub(true).await;
        let llm_stub = configurable_llm_stub(LlmStubMode::ProbePassesCallsFail401).await;
        let (worker, memory) = worker_with_stub_qdrant(
            pool.clone(),
            embed_stub.embeddings.clone(),
            llm_stub.llm.clone(),
        );

        // Startup probe passes because the router answers 1-token pings.
        assert!(worker.probe_providers_available().await);

        let job_id = crate::models::new_id();
        db::create_job(
            &pool,
            db::CreateJob::new(job_id.clone(), JobType::IndexRepo)
                .with_project("proj-boot-win")
                .with_payload(serde_json::json!({"files": ["guide.md"]})),
        )
        .await
        .unwrap();
        db::claim_job_by_id(&pool, &job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("job claimable");

        // Attempt 1 fails real call -> paused provider_unavailable, 0 retries.
        let err = worker
            .process_job(&job_id, "index_repo")
            .await
            .expect_err("call failure must pause even when probe passes");
        assert!(is_paused_sentinel(&err), "{err:?}");
        let job = db::get_job(&pool, &job_id).await.unwrap();
        assert_eq!(job.status, "paused");
        assert_eq!(job.blocked_reason.as_deref(), Some("provider_unavailable"));
        assert_eq!(job.retry_count.unwrap_or(0), 0);

        // Next 30 s tick resumes while real calls still fail -> pauses again,
        // still 0 retries (never ends failed).
        assert_eq!(
            worker.resume_paused_jobs_if_recovered().await.unwrap(),
            Some(1)
        );
        db::claim_job_by_id(&pool, &job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("re-claimable");
        let err2 = worker
            .process_job(&job_id, "index_repo")
            .await
            .expect_err("still pauses while real calls fail");
        assert!(is_paused_sentinel(&err2), "{err2:?}");
        let job2 = db::get_job(&pool, &job_id).await.unwrap();
        assert_eq!(job2.status, "paused");
        assert_eq!(job2.retry_count.unwrap_or(0), 0);

        // User connects a working model inside the boot window: next recovery
        // tick resumes the job and indexes the file with nothing pressed.
        llm_stub.set_mode(LlmStubMode::Healthy);
        assert_eq!(
            worker.resume_paused_jobs_if_recovered().await.unwrap(),
            Some(1)
        );
        db::claim_job_by_id(&pool, &job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("claimable after connect");
        worker
            .process_job(&job_id, "index_repo")
            .await
            .expect("file indexes after model connects");

        assert_eq!(
            db::get_job(&pool, &job_id).await.unwrap().status,
            "completed"
        );
        let indexed = memory
            .list_indexed_file_paths("proj-boot-win")
            .await
            .unwrap();
        assert!(indexed.iter().any(|p| p == "guide.md"));

        embed_stub.server.abort();
        llm_stub.server.abort();
    }

    /// A short/single-chunk file that goes through the raw-content path (no LLM
    /// needed) still indexes even when the startup probe found the LLM down.
    #[tokio::test]
    async fn single_chunk_raw_file_still_indexes_when_llm_returns_401() {
        let (pool, dir) = project_in_tempdir("proj-raw-ok").await;
        std::fs::write(
            dir.path().join("note.md"),
            "A short single-line note that indexes raw with embeddings only and no LLM summary.",
        )
        .unwrap();

        let embed_stub = provider_stub(true).await;
        let llm_stub = configurable_llm_stub(LlmStubMode::Auth401).await;
        let (worker, memory) = worker_with_stub_qdrant(
            pool.clone(),
            embed_stub.embeddings.clone(),
            llm_stub.llm.clone(),
        );

        // Startup probe finds embeddings healthy and LLM 401 -> flag false.
        let initial = worker.probe_providers_available().await;
        assert!(!initial);
        *worker.inner.providers_available.write().await = initial;

        let job_id = crate::models::new_id();
        db::create_job(
            &pool,
            db::CreateJob::new(job_id.clone(), JobType::IndexRepo)
                .with_project("proj-raw-ok")
                .with_payload(serde_json::json!({"files": ["note.md"]})),
        )
        .await
        .unwrap();
        db::claim_job_by_id(&pool, &job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("job claimable");

        worker
            .process_job(&job_id, "index_repo")
            .await
            .expect("raw file needing no LLM must still index");

        assert_eq!(
            db::get_job(&pool, &job_id).await.unwrap().status,
            "completed"
        );
        assert_eq!(
            llm_stub.real_hits.load(AtomicOrdering::SeqCst),
            0,
            "raw file must not call the LLM"
        );
        let indexed = memory.list_indexed_file_paths("proj-raw-ok").await.unwrap();
        assert!(indexed.iter().any(|p| p == "note.md"));

        embed_stub.server.abort();
        llm_stub.server.abort();
    }

    /// A transient LLM blip pauses the affected job (spending 0 retries) but
    /// because the guard's live probe already passes, it does NOT flip
    /// `providers_available` false for the rest of the queue.
    #[tokio::test]
    async fn transient_llm_blip_does_not_pause_rest_of_queue() {
        let (pool, dir) = project_in_tempdir("proj-blip").await;
        std::fs::write(dir.path().join("guide.md"), two_chunk_markdown()).unwrap();

        let embed_stub = provider_stub(true).await;
        let llm_stub = configurable_llm_stub(LlmStubMode::TransientBlip).await;
        let (worker, _) = worker_with_stub_qdrant(
            pool.clone(),
            embed_stub.embeddings.clone(),
            llm_stub.llm.clone(),
        );

        let push_job_id = crate::models::new_id();
        db::create_job(
            &pool,
            db::CreateJob::new(push_job_id.clone(), JobType::IndexRepo)
                .with_project("proj-blip")
                .with_payload(serde_json::json!({"files": ["guide.md"]})),
        )
        .await
        .unwrap();
        db::claim_job_by_id(&pool, &push_job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("push job claimable");

        // Job 1 hits the single-call blip -> pauses, but live probe passes so
        // providers_available remains true for other jobs.
        let err = worker
            .process_job(&push_job_id, "index_repo")
            .await
            .expect_err("blip pauses affected job");
        assert!(is_paused_sentinel(&err), "{err:?}");
        assert!(
            *worker.inner.providers_available.read().await,
            "passing live probe must keep providers_available true for the queue"
        );

        // Job 2 (LLM-requiring GenerateSummary) runs straight away without pausing.
        let summary_job_id = crate::models::new_id();
        db::create_job(
            &pool,
            db::CreateJob::new(summary_job_id.clone(), JobType::GenerateSummary)
                .with_project("proj-blip")
                .with_payload(
                    serde_json::json!({"content": "hello world", "summary_type": "code"}),
                ),
        )
        .await
        .unwrap();
        db::claim_job_by_id(&pool, &summary_job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("summary job claimable");
        worker
            .process_job(&summary_job_id, "generate_summary")
            .await
            .expect("rest of queue must keep moving after a transient blip");
        assert_eq!(
            db::get_job(&pool, &summary_job_id).await.unwrap().status,
            "completed"
        );

        // And the recovery loop resumes Job 1 immediately on the next tick.
        assert_eq!(
            worker.resume_paused_jobs_if_recovered().await.unwrap(),
            Some(1)
        );
        db::claim_job_by_id(&pool, &push_job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("resumed push job claimable");
        worker
            .process_job(&push_job_id, "index_repo")
            .await
            .expect("job 1 completes after blip");
        assert_eq!(
            db::get_job(&pool, &push_job_id).await.unwrap().status,
            "completed"
        );

        embed_stub.server.abort();
        llm_stub.server.abort();
    }

    /// A burst of failing push jobs during a 401 outage costs at most one
    /// probe call across the whole burst, and once cached, later jobs pause
    /// without issuing any further LLM calls.
    #[tokio::test]
    async fn burst_of_401_jobs_costs_one_probe_across_jobs() {
        let (pool, dir) = project_in_tempdir("proj-burst").await;
        std::fs::write(dir.path().join("a.md"), two_chunk_markdown()).unwrap();
        std::fs::write(dir.path().join("b.md"), two_chunk_markdown()).unwrap();
        std::fs::write(dir.path().join("c.md"), two_chunk_markdown()).unwrap();

        let embed_stub = provider_stub(true).await;
        let llm_stub = configurable_llm_stub(LlmStubMode::Auth401).await;
        let (worker, _) = worker_with_stub_qdrant(
            pool.clone(),
            embed_stub.embeddings.clone(),
            llm_stub.llm.clone(),
        );

        for name in ["a.md", "b.md", "c.md"] {
            let job_id = crate::models::new_id();
            db::create_job(
                &pool,
                db::CreateJob::new(job_id.clone(), JobType::IndexRepo)
                    .with_project("proj-burst")
                    .with_payload(serde_json::json!({"files": [name]})),
            )
            .await
            .unwrap();
            db::claim_job_by_id(&pool, &job_id, worker.worker_id())
                .await
                .unwrap()
                .expect("job claimable");
            let err = worker
                .process_job(&job_id, "index_repo")
                .await
                .expect_err("each job must pause");
            assert!(is_paused_sentinel(&err), "{err:?}");
            let job = db::get_job(&pool, &job_id).await.unwrap();
            assert_eq!(job.status, "paused");
            assert_eq!(job.blocked_reason.as_deref(), Some("provider_unavailable"));
            assert_eq!(job.retry_count.unwrap_or(0), 0);
        }

        assert_eq!(
            llm_stub.probe_hits.load(AtomicOrdering::SeqCst),
            1,
            "the whole 401 burst must cost exactly one probe"
        );
        assert_eq!(
            llm_stub.real_hits.load(AtomicOrdering::SeqCst),
            1,
            "once the first job caches the failed probe, later jobs pause without extra LLM calls"
        );

        embed_stub.server.abort();
        llm_stub.server.abort();
    }

    /// An install with ONLY an embedding provider (no LLM configured) can
    /// still run `heal_embeddings` in place, and recovers paused heal jobs
    /// without waiting for an LLM provider while keeping LLM-needing jobs paused.
    #[tokio::test]
    async fn heal_job_runs_and_recovers_on_embeddings_only_install() {
        use crate::services::memory::heal_tests::indexed_project;

        let p = indexed_project().await;
        let rows = p.indexed_inputs.len();
        p.lose_vectors().await;

        // Swap in a no-LLM service (embeddings-only install).
        let no_llm = Arc::new(LlmService::from_config(&crate::config::LlmConfig {
            providers: vec![],
        }));
        let memory = MemoryService::new(
            p.db.clone(),
            p.qdrant.clone(),
            p.embeddings.service.clone(),
            no_llm.clone(),
            Arc::new(crate::services::FoldStorageService::new()),
        );
        let commit_indexer = CommitIndexerService::new(p.db.clone(), memory.clone());
        let indexer = IndexerService::new(memory.clone(), no_llm.clone());
        let worker = JobWorker::new(
            p.db.clone(),
            memory,
            commit_indexer,
            Arc::new(GitHubService::new()),
            Arc::new(GitLocalService::with_base_dir("./test-repos")),
            indexer,
            no_llm.clone(),
            Arc::new(EventBroadcaster::new()),
            PathBuf::from("./test-repos"),
            IndexGuard::new(no_llm, p.embeddings.service.clone()),
        );

        // Startup probe sees no LLM -> providers_available is false.
        // Drain the single probe input from the recording stub before checking
        // the heal's own inputs.
        let initial = worker.probe_providers_available().await;
        assert!(!initial);
        *worker.inner.providers_available.write().await = initial;
        let _ = p.embeddings.take_inputs();

        // Heal still runs because its claim gate checks Embedding only.
        let heal_job_id = claimed_heal_job(&p.db, &worker, &p.project_id).await;
        worker
            .process_job(&heal_job_id, "heal_embeddings")
            .await
            .expect("heal must run on an embeddings-only install");
        assert_eq!(
            db::get_job(&p.db, &heal_job_id).await.unwrap().status,
            "completed"
        );
        assert_eq!(p.embeddings.take_inputs().len(), rows);

        // Recovery of paused embedding-only jobs does not wake LLM-needing jobs.
        let paused_heal = crate::models::new_id();
        db::create_job(
            &p.db,
            db::CreateJob::new(paused_heal.clone(), JobType::HealEmbeddings)
                .with_project(&p.project_id),
        )
        .await
        .unwrap();
        let paused_reindex = crate::models::new_id();
        db::create_job(
            &p.db,
            db::CreateJob::new(paused_reindex.clone(), JobType::ReindexRepo)
                .with_project(&p.project_id),
        )
        .await
        .unwrap();
        for id in [&paused_heal, &paused_reindex] {
            sqlx::query(
                "UPDATE jobs SET status = 'paused', blocked_reason = 'provider_unavailable'
                 WHERE id = ?",
            )
            .bind(id)
            .execute(&p.db)
            .await
            .unwrap();
        }

        assert_eq!(
            worker
                .resume_paused_embedding_only_jobs_if_recovered()
                .await
                .unwrap(),
            Some(1)
        );
        assert_eq!(
            db::get_job(&p.db, &paused_heal).await.unwrap().status,
            "pending"
        );
        assert_eq!(
            db::get_job(&p.db, &paused_reindex).await.unwrap().status,
            "paused",
            "LLM-needing reindex must stay paused while no LLM is configured"
        );

        // A provider-paused heal whose project is paused hands off to
        // project_paused instead of returning to pending (mirrors #88).
        let paused_proj_heal = crate::models::new_id();
        db::create_job(
            &p.db,
            db::CreateJob::new(paused_proj_heal.clone(), JobType::HealEmbeddings)
                .with_project(&p.project_id),
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE jobs SET status = 'paused', blocked_reason = 'provider_unavailable'
             WHERE id = ?",
        )
        .bind(&paused_proj_heal)
        .execute(&p.db)
        .await
        .unwrap();
        db::set_project_pause(&p.db, &p.project_id, None, None)
            .await
            .unwrap();
        assert_eq!(
            worker
                .resume_paused_embedding_only_jobs_if_recovered()
                .await
                .unwrap(),
            Some(0)
        );
        let handed = db::get_job(&p.db, &paused_proj_heal).await.unwrap();
        assert_eq!(handed.status, "paused");
        assert_eq!(handed.blocked_reason.as_deref(), Some("project_paused"));

        p.stop();
    }

    /// Canary mode caps spend when the 1-token probe passes while real calls
    /// fail: with 5 paused jobs, each recovery tick wakes at most one canary
    /// job (growing real calls by at most one job's worth and probes by 0),
    /// and once a real call succeeds the remaining paused jobs all resume.
    #[tokio::test]
    async fn probe_passing_call_failing_canary_caps_resumes_to_one_job_per_tick() {
        let (pool, dir) = project_in_tempdir("proj-canary").await;
        for i in 0..5 {
            std::fs::write(dir.path().join(format!("doc-{i}.md")), two_chunk_markdown()).unwrap();
        }

        let embed_stub = provider_stub(true).await;
        let llm_stub = configurable_llm_stub(LlmStubMode::ProbePassesCallsFail401).await;
        let (worker, _) = worker_with_stub_qdrant(
            pool.clone(),
            embed_stub.embeddings.clone(),
            llm_stub.llm.clone(),
        );

        // First job fails a real call while the 1-token probe passes -> arms
        // canary mode and pauses job 0.
        let mut job_ids = Vec::new();
        for i in 0..5 {
            let job_id = crate::models::new_id();
            db::create_job(
                &pool,
                db::CreateJob::new(job_id.clone(), JobType::IndexRepo)
                    .with_project("proj-canary")
                    .with_payload(serde_json::json!({"files": [format!("doc-{i}.md")]})),
            )
            .await
            .unwrap();
            job_ids.push(job_id);
        }

        // Run job 0 to arm canary mode; pause the other 4 as provider_unavailable.
        db::claim_job_by_id(&pool, &job_ids[0], worker.worker_id())
            .await
            .unwrap()
            .expect("job 0 claimable");
        let err = worker
            .process_job(&job_ids[0], "index_repo")
            .await
            .expect_err("job 0 pauses");
        assert!(is_paused_sentinel(&err), "{err:?}");
        for id in &job_ids[1..] {
            sqlx::query(
                "UPDATE jobs SET status = 'paused', blocked_reason = 'provider_unavailable'
                 WHERE id = ?",
            )
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        }
        assert!(
            worker
                .inner
                .guard
                .is_llm_canary_mode(&LlmRoute::ServerDefault)
                .await
        );

        let mut prev_real = llm_stub.real_hits.load(AtomicOrdering::SeqCst);
        let mut prev_probe = llm_stub.probe_hits.load(AtomicOrdering::SeqCst);

        // Two recovery ticks while real calls still fail: each tick wakes at
        // most 1 canary job, round-robins across distinct jobs (via
        // started_at ASC), and adds at most 1 job's worth of real hits.
        let mut woken_ids = Vec::new();
        for tick in 1..=2 {
            assert_eq!(
                worker.resume_paused_jobs_if_recovered().await.unwrap(),
                Some(1),
                "tick {tick} must wake only one canary job"
            );
            let claimed = db::claim_job(&pool, worker.worker_id())
                .await
                .unwrap()
                .expect("one canary job is pending");
            woken_ids.push(claimed.id.clone());
            assert!(
                db::claim_job(&pool, worker.worker_id())
                    .await
                    .unwrap()
                    .is_none(),
                "the other 4 paused jobs must stay paused on tick {tick}"
            );
            let err = worker
                .process_job(&claimed.id, "index_repo")
                .await
                .expect_err("canary pauses again while real calls fail");
            assert!(is_paused_sentinel(&err), "{err:?}");

            let now_real = llm_stub.real_hits.load(AtomicOrdering::SeqCst);
            let now_probe = llm_stub.probe_hits.load(AtomicOrdering::SeqCst);
            assert!(
                now_real - prev_real <= 1,
                "tick {tick}: real hits grew by {} (expected <= 1)",
                now_real - prev_real
            );
            assert_eq!(
                now_probe, prev_probe,
                "tick {tick}: canary mode must reuse cached probe inside TTL"
            );
            prev_real = now_real;
            prev_probe = now_probe;
        }
        assert_ne!(
            woken_ids[0], woken_ids[1],
            "two canary ticks must round-robin across different jobs, not repeat the same one"
        );

        // Model connects: next tick wakes 1 canary job which succeeds and
        // clears canary mode; the following tick wakes all 4 remaining jobs.
        llm_stub.set_mode(LlmStubMode::Healthy);
        assert_eq!(
            worker.resume_paused_jobs_if_recovered().await.unwrap(),
            Some(1)
        );
        let canary = db::claim_job(&pool, worker.worker_id())
            .await
            .unwrap()
            .expect("canary claimable");
        worker
            .process_job(&canary.id, "index_repo")
            .await
            .expect("canary succeeds once model connects");
        assert!(
            !worker
                .inner
                .guard
                .is_llm_canary_mode(&LlmRoute::ServerDefault)
                .await,
            "a real completion clears canary mode"
        );
        assert_eq!(
            worker.resume_paused_jobs_if_recovered().await.unwrap(),
            Some(4),
            "all remaining paused jobs resume once canary succeeds"
        );

        embed_stub.server.abort();
        llm_stub.server.abort();
    }

    /// Under a 401 LLM outage, a pass containing an LLM-needing file (`a.md`)
    /// before a raw single-chunk file (`z.md`) still indexes `z.md` on BOTH
    /// the push route (`index_repo`) and the walk route (`reindex_repo`),
    /// leaves no `index_failed` marker on `a.md`, preserves orphans on the
    /// walk, and pauses the job `provider_unavailable`.
    #[tokio::test]
    async fn mixed_pass_indexes_raw_file_after_llm_file_under_401() {
        let embed_stub = provider_stub(true).await;
        let llm_stub = configurable_llm_stub(LlmStubMode::Auth401).await;

        // 1) Push route (`index_repo`): a.md (2 chunks) then z.md (raw).
        let (push_pool, push_dir) = project_in_tempdir("proj-mix-push").await;
        std::fs::write(push_dir.path().join("a.md"), two_chunk_markdown()).unwrap();
        std::fs::write(
            push_dir.path().join("z.md"),
            "A single-line raw note after an LLM-needing file must still index under a 401.",
        )
        .unwrap();
        let (push_worker, push_memory) = worker_with_stub_qdrant(
            push_pool.clone(),
            embed_stub.embeddings.clone(),
            llm_stub.llm.clone(),
        );

        let push_job = crate::models::new_id();
        db::create_job(
            &push_pool,
            db::CreateJob::new(push_job.clone(), JobType::IndexRepo)
                .with_project("proj-mix-push")
                .with_payload(serde_json::json!({"files": ["a.md", "z.md"]})),
        )
        .await
        .unwrap();
        db::claim_job_by_id(&push_pool, &push_job, push_worker.worker_id())
            .await
            .unwrap()
            .expect("push job claimable");
        let err = push_worker
            .process_job(&push_job, "index_repo")
            .await
            .expect_err("push job pauses for a.md");
        assert!(is_paused_sentinel(&err), "{err:?}");

        let job = db::get_job(&push_pool, &push_job).await.unwrap();
        assert_eq!(job.status, "paused");
        assert_eq!(job.blocked_reason.as_deref(), Some("provider_unavailable"));
        assert_eq!(job.retry_count.unwrap_or(0), 0);

        let push_indexed = push_memory
            .list_indexed_file_paths("proj-mix-push")
            .await
            .unwrap();
        assert!(
            push_indexed.iter().any(|p| p == "z.md"),
            "z.md must be indexed on push route even after a.md hit 401: {push_indexed:?}"
        );
        let push_a_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM memories WHERE project_id = 'proj-mix-push' AND file_path = 'a.md'",
        )
        .fetch_one(&push_pool)
        .await
        .unwrap();
        assert_eq!(push_a_rows, 0, "no index_failed marker on a.md");

        // 2) Walk route (`reindex_repo`): a.md (2 chunks) + z.md (raw) + orphan gone.md.
        let (walk_pool, walk_dir) = project_in_tempdir("proj-mix-walk").await;
        std::fs::write(walk_dir.path().join("a.md"), two_chunk_markdown()).unwrap();
        std::fs::write(
            walk_dir.path().join("z.md"),
            "A single-line raw note in a project walk must still index under a 401.",
        )
        .unwrap();
        let (walk_worker, walk_memory) = worker_with_stub_qdrant(
            walk_pool.clone(),
            embed_stub.embeddings.clone(),
            llm_stub.llm.clone(),
        );
        walk_memory
            .add_index_skip_marker(
                "proj-mix-walk",
                "orphan-mix",
                "gone.md",
                std::collections::HashMap::new(),
            )
            .await
            .unwrap();

        let walk_job = crate::models::new_id();
        db::create_job(
            &walk_pool,
            db::CreateJob::new(walk_job.clone(), JobType::ReindexRepo)
                .with_project("proj-mix-walk"),
        )
        .await
        .unwrap();
        db::claim_job_by_id(&walk_pool, &walk_job, walk_worker.worker_id())
            .await
            .unwrap()
            .expect("walk job claimable");
        let err = walk_worker
            .process_job(&walk_job, "reindex_repo")
            .await
            .expect_err("walk job pauses for a.md");
        assert!(is_paused_sentinel(&err), "{err:?}");

        let wjob = db::get_job(&walk_pool, &walk_job).await.unwrap();
        assert_eq!(wjob.status, "paused");
        assert_eq!(wjob.blocked_reason.as_deref(), Some("provider_unavailable"));
        assert_eq!(wjob.retry_count.unwrap_or(0), 0);

        let walk_indexed = walk_memory
            .list_indexed_file_paths("proj-mix-walk")
            .await
            .unwrap();
        assert!(
            walk_indexed.iter().any(|p| p == "z.md"),
            "z.md must be indexed on walk route even after a.md hit 401: {walk_indexed:?}"
        );
        let walk_a_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM memories WHERE project_id = 'proj-mix-walk' AND file_path = 'a.md'",
        )
        .fetch_one(&walk_pool)
        .await
        .unwrap();
        assert_eq!(walk_a_rows, 0, "no index_failed marker on a.md");
        let orphan_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM memories WHERE project_id = 'proj-mix-walk' AND file_path = 'gone.md'",
        )
        .fetch_one(&walk_pool)
        .await
        .unwrap();
        assert_eq!(orphan_rows, 1, "incomplete walk must not prune orphans");

        embed_stub.server.abort();
        llm_stub.server.abort();
    }

    // ── A project's own LLM provider ────────────────────────────────

    /// A service with `house` as the server default and `own` serving only
    /// `project_id`, which names it.
    async fn house_and_own_llm(
        pool: &DbPool,
        house: &ConfigurableLlmStub,
        own: &ConfigurableLlmStub,
        project_id: &str,
    ) -> (Arc<LlmService>, String) {
        let mut ids = Vec::new();
        for (name, stub, projects_only) in [("house", house, false), ("own", own, true)] {
            let row = db::create_llm_provider(
                pool,
                db::CreateLlmProvider {
                    name: name.to_string(),
                    enabled: true,
                    priority: 1,
                    auth_type: "api_key".to_string(),
                    api_key: Some("unused".to_string()),
                    config: serde_json::json!({
                        "provider_type": "openai_compat",
                        "endpoint": stub.base_url,
                    }),
                    projects_only,
                },
            )
            .await
            .unwrap();
            ids.push(row.id);
        }
        let own_id = ids.pop().unwrap();
        db::set_project_llm_provider_id(pool, project_id, Some(&own_id))
            .await
            .unwrap();
        let llm = LlmService::new_with_timeout(
            pool.clone(),
            &crate::config::LlmConfig { providers: vec![] },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        (Arc::new(llm), own_id)
    }

    async fn claimed_push_job(pool: &DbPool, worker: &JobWorker, project_id: &str) -> String {
        let job_id = crate::models::new_id();
        db::create_job(
            pool,
            db::CreateJob::new(job_id.clone(), JobType::IndexRepo)
                .with_project(project_id)
                .with_payload(serde_json::json!({"files": ["guide.md"]})),
        )
        .await
        .unwrap();
        db::claim_job_by_id(pool, &job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("job claimable");
        job_id
    }

    #[tokio::test]
    async fn a_project_on_its_own_provider_indexes_while_the_default_is_down() {
        let (pool, dir) = project_in_tempdir("proj-own-up").await;
        std::fs::write(dir.path().join("guide.md"), two_chunk_markdown()).unwrap();
        let embed_stub = provider_stub(true).await;
        let house = configurable_llm_stub(LlmStubMode::Auth401).await;
        let own = configurable_llm_stub(LlmStubMode::Healthy).await;
        let (llm, own_id) = house_and_own_llm(&pool, &house, &own, "proj-own-up").await;
        let (worker, _memory) =
            worker_with_stub_qdrant(pool.clone(), embed_stub.embeddings.clone(), llm);

        // The server default is down, so the queue-wide flag is false.
        assert!(!worker.probe_providers_available().await);
        *worker.inner.providers_available.write().await = false;

        // A job this project paused earlier comes back without the default.
        let job_id = claimed_push_job(&pool, &worker, "proj-own-up").await;
        db::pause_job_owned(&pool, &job_id, worker.worker_id(), "an earlier blip")
            .await
            .unwrap()
            .expect("job paused");
        assert_eq!(
            worker.resume_paused_jobs_if_recovered().await.unwrap(),
            None
        );
        assert!(!worker
            .resume_paused_jobs_on_project_providers()
            .await
            .unwrap());
        db::claim_job_by_id(&pool, &job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("resumed job claimable");

        worker
            .process_job(&job_id, "index_repo")
            .await
            .expect("the project's own provider is up");
        assert_eq!(
            db::get_job(&pool, &job_id).await.unwrap().status,
            "completed"
        );
        assert!(own.real_hits.load(AtomicOrdering::SeqCst) > 0);
        assert_eq!(house.real_hits.load(AtomicOrdering::SeqCst), 0);
        let usage = db::list_llm_provider_token_usage(
            &pool,
            chrono::Utc::now() - chrono::Duration::hours(1),
        )
        .await
        .unwrap();
        assert!(!usage.is_empty());
        assert!(usage
            .iter()
            .all(|row| row.provider_id.as_deref() == Some(own_id.as_str())));

        embed_stub.server.abort();
        house.server.abort();
        own.server.abort();
    }

    #[tokio::test]
    async fn a_failing_project_provider_pauses_only_its_own_project() {
        let (pool, dir) = project_in_tempdir("proj-own-down").await;
        std::fs::write(dir.path().join("guide.md"), two_chunk_markdown()).unwrap();
        let embed_stub = provider_stub(true).await;
        let house = configurable_llm_stub(LlmStubMode::Healthy).await;
        let own = configurable_llm_stub(LlmStubMode::Auth401).await;
        let (llm, _own_id) = house_and_own_llm(&pool, &house, &own, "proj-own-down").await;
        let (worker, _memory) =
            worker_with_stub_qdrant(pool.clone(), embed_stub.embeddings.clone(), llm);

        let job_id = claimed_push_job(&pool, &worker, "proj-own-down").await;
        let err = worker
            .process_job(&job_id, "index_repo")
            .await
            .expect_err("the project's provider refuses, so its job pauses");
        assert!(is_paused_sentinel(&err), "{err:?}");
        assert!(
            *worker.inner.providers_available.read().await,
            "one project's provider must not mark the queue down"
        );
        assert_eq!(
            house.real_hits.load(AtomicOrdering::SeqCst),
            0,
            "a failing project provider never falls back to the default"
        );

        // The healthy default doesn't wake it into the same failure.
        assert_eq!(
            worker.resume_paused_jobs_if_recovered().await.unwrap(),
            Some(0)
        );
        assert!(worker
            .resume_paused_jobs_on_project_providers()
            .await
            .unwrap());
        assert_eq!(db::get_job(&pool, &job_id).await.unwrap().status, "paused");

        own.set_mode(LlmStubMode::Healthy);
        worker.inner.guard.expire_probe_cache().await;
        assert!(!worker
            .resume_paused_jobs_on_project_providers()
            .await
            .unwrap());
        db::claim_job_by_id(&pool, &job_id, worker.worker_id())
            .await
            .unwrap()
            .expect("resumed job claimable");
        worker
            .process_job(&job_id, "index_repo")
            .await
            .expect("resumed job completes");
        assert_eq!(house.real_hits.load(AtomicOrdering::SeqCst), 0);

        embed_stub.server.abort();
        house.server.abort();
        own.server.abort();
    }

    #[tokio::test]
    async fn timed_pauses_end_with_the_projects_own_provider() {
        let (pool, _dir) = project_in_tempdir("proj-own-timed").await;
        let embed_stub = provider_stub(true).await;
        let house = configurable_llm_stub(LlmStubMode::Auth401).await;
        let own = configurable_llm_stub(LlmStubMode::Healthy).await;
        let (llm, _own_id) = house_and_own_llm(&pool, &house, &own, "proj-own-timed").await;
        let worker = test_worker(pool.clone(), embed_stub.embeddings.clone(), llm);
        assert!(!worker.probe_providers_available().await);

        db::set_project_pause(&pool, "proj-own-timed", None, None)
            .await
            .unwrap();
        sqlx::query("UPDATE project_runtime_state SET paused_until = datetime('now', '-1 minute')")
            .execute(&pool)
            .await
            .unwrap();
        assert!(worker.sweep_due_project_resumes().await.unwrap().is_none());
        let resumed = worker
            .sweep_due_project_resumes_on_project_providers()
            .await
            .unwrap();
        assert_eq!(resumed.len(), 1);

        embed_stub.server.abort();
        house.server.abort();
        own.server.abort();
    }

    /// One account that accepts connections and never answers must cost the
    /// others nothing: not the claim loop, not another provider's recovery.
    #[tokio::test]
    async fn a_hanging_project_provider_holds_up_nobody_else() {
        let (pool, _dir) = project_in_tempdir("proj-healthy").await;
        sqlx::query(
            "INSERT INTO projects (id, slug, name, provider, root_path)
             VALUES ('proj-hanging', 'proj-hanging', 'proj-hanging', 'local', '/tmp/proj-hanging')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let embed_stub = provider_stub(true).await;
        let house = configurable_llm_stub(LlmStubMode::Healthy).await;
        let own = configurable_llm_stub(LlmStubMode::Healthy).await;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hanging_url = format!("http://{}", listener.local_addr().unwrap());
        let hanging_server = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                open.push(socket);
            }
        });
        let hanging = db::create_llm_provider(
            &pool,
            db::CreateLlmProvider {
                name: "hanging".to_string(),
                enabled: true,
                priority: 1,
                auth_type: "api_key".to_string(),
                api_key: Some("unused".to_string()),
                // Far beyond the test: only the probe's own bound can end it.
                config: serde_json::json!({
                    "provider_type": "openai_compat",
                    "endpoint": hanging_url,
                    "timeout_secs": 600,
                }),
                projects_only: true,
            },
        )
        .await
        .unwrap();
        db::set_project_llm_provider_id(&pool, "proj-hanging", Some(&hanging.id))
            .await
            .unwrap();
        let (llm, _own_id) = house_and_own_llm(&pool, &house, &own, "proj-healthy").await;
        let worker = test_worker(pool.clone(), embed_stub.embeddings.clone(), llm);

        // An earlier failed probe, now stale: the next check asks it again.
        let route = LlmRoute::Provider(hanging.id.clone());
        let asked = Instant::now();
        assert!(!worker.inner.guard.probe_llm_after_failure(&route).await);
        assert!(
            asked.elapsed() < Duration::from_secs(30),
            "probe is bounded"
        );
        worker.inner.guard.expire_probe_cache().await;

        for project in ["proj-healthy", "proj-hanging"] {
            db::set_project_pause(&pool, project, None, None)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE project_runtime_state SET paused_until = datetime('now', '-1 minute')")
            .execute(&pool)
            .await
            .unwrap();

        // The claim loop's own sweep never asks a project's provider.
        let swept = tokio::time::timeout(
            Duration::from_millis(1500),
            worker.sweep_due_project_resumes(),
        )
        .await
        .expect("the claim loop must not wait for a project's provider");
        assert!(swept.unwrap().is_some_and(|resumed| resumed.is_empty()));

        // The other provider's project comes back; the hanging one's stays.
        let resumed = tokio::time::timeout(
            Duration::from_secs(30),
            worker.sweep_due_project_resumes_on_project_providers(),
        )
        .await
        .expect("a hanging provider is bounded")
        .unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(
            db::list_due_project_llm_providers(&pool).await.unwrap(),
            vec![hanging.id]
        );

        hanging_server.abort();
        embed_stub.server.abort();
        house.server.abort();
        own.server.abort();
    }
}
