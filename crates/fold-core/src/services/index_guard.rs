//! One gate in front of every self-initiated indexing path (issue #54).
//!
//! # Why
//!
//! On one tenant a hand-added embedding provider had been failing since
//! June. A startup heal found every row vectorless, queued 81 reindex jobs
//! in 109 seconds, and fold spent the next weeks re-summarising a 9,206-file
//! project through the tenant's own gateway. A provider fault had widened a
//! repair into a fleet-scale rebuild. The operator ruling was blunt:
//! nothing should be able to cause that again.
//!
//! So every path that starts indexing work *by itself* — a startup heal, a
//! run-once migration, an index-format rebuild, breaker recovery, job and
//! deferred-work resume — asks this guard first, and does nothing when the
//! answer is [`GuardVerdict::Refuse`].
//!
//! # What a refusal is
//!
//! A refusal is a NORMAL OUTCOME, not an error. Inside a job it becomes a
//! `Warn` job log and `Ok(())`: returning `Err` would reach the retry path
//! and burn the job's bounded retries against a provider that is down.
//! Outside a job it is a `tracing::warn` and, for run-once work, a flag
//! left unset so a later boot tries again.
//!
//! # Granularity: one check per PASS, never per file
//!
//! The guard answers a question about a whole pass before it starts: "may
//! this work begin at all?". It is never consulted per file, per row or per
//! chunk. A per-file guard would turn one cheap question into thousands of
//! provider calls and would re-decide mid-pass what the pass already
//! settled. The 30-second probe cache makes a stray extra call harmless,
//! but the rule is the design: check once, at the top, then run.
//!
//! # The three questions
//!
//! 1. **Are the providers this work needs actually answering?** Not
//!    "configured" — answering. Configuration alone was true throughout the
//!    incident.
//! 2. **Is the work incremental?** Files already indexed are hash-skipped,
//!    never re-summarised or re-embedded. Incremental work always passes
//!    the size bound, because its safety comes from change detection, not
//!    from its size.
//! 3. **If it is not incremental, is it small enough to start unattended?**
//!    Above [`SELF_INITIATED_REEMBED_BOUND`] a rebuild needs a person to
//!    ask for it.
//!
//! An operator request ([`WorkOrigin::OperatorRequest`]) skips the bound
//! entirely and is never refused: somebody asked, and they can see the
//! result. It gets an advisory instead, via [`IndexGuard::advise`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::Serialize;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, warn};

use super::{EmbeddingService, LlmRoute, LlmService};

/// How many files or rows a self-initiated path may re-embed without an
/// operator asking for it.
///
/// Deliberately a plain constant, with no environment override: a bound an
/// operator can raise from a deployment variable is a bound that gets
/// raised during an incident, which is exactly when it is load-bearing.
/// Work above this needs an explicit API request (`POST /projects/:id/heal`
/// or `POST /projects/:id/reindex`), which is visible, attributable and
/// intentional.
pub const SELF_INITIATED_REEMBED_BOUND: u64 = 500;

/// A scope whose size is not known ahead of time. Treated as unbounded, so
/// a self-initiated rebuild declaring it is refused as not incremental.
pub const UNKNOWN_SCOPE: u64 = u64::MAX;

/// How long a probe result is trusted. Matches the job worker's
/// `PROVIDER_CHECK_INTERVAL_SECS`, so the 30-second recovery loop, the job
/// claim gate, `GET /health/ready`, and every call site share one answer
/// instead of each paying its own provider call.
const PROBE_TTL: Duration = Duration::from_secs(30);

/// Upper bound on a single embedding readiness probe.
const EMBEDDING_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Upper bound on a probe of a project's own LLM provider. Without it one that
/// accepts connections and never answers holds a probe for its whole request
/// timeout, minutes by default. Long enough for a local model to load.
#[cfg(not(test))]
const PROJECT_LLM_PROBE_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
const PROJECT_LLM_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Minimum interval between repeated refusal warnings for the same
/// `(IndexPath, RefusalCode)` while a refusal state persists.
const REFUSAL_LOG_INTERVAL: Duration = Duration::from_secs(30);

/// Which self-initiated path is asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexPath {
    /// The startup scan for memories whose vector never reached Qdrant.
    StartupHeal,
    /// A `heal_embeddings` job rebuilding vectors in place.
    HealJob,
    /// The reindex a heal queues for files it had to defer.
    HealDeferredReindex,
    /// A run-once maintenance migration.
    RunOnceMigration,
    /// A rebuild triggered by the stamped index format version.
    FormatVersionRebuild,
    /// An include/exclude or branch change.
    PatternChange,
    /// The provider-check loop resuming jobs paused on the breaker.
    BreakerRecovery,
    /// A paused or interrupted job continuing.
    JobResume,
    /// The sweep that makes deferred project work runnable again.
    DeferredWorkResume,
}

impl IndexPath {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StartupHeal => "startup_heal",
            Self::HealJob => "heal_job",
            Self::HealDeferredReindex => "heal_deferred_reindex",
            Self::RunOnceMigration => "run_once_migration",
            Self::FormatVersionRebuild => "format_version_rebuild",
            Self::PatternChange => "pattern_change",
            Self::BreakerRecovery => "breaker_recovery",
            Self::JobResume => "job_resume",
            Self::DeferredWorkResume => "deferred_work_resume",
        }
    }
}

impl std::fmt::Display for IndexPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How much work the caller is about to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeEstimate {
    /// Change-detected work: every file already indexed at its current
    /// content hash is skipped, so the real cost is what changed. Always
    /// passes the bound — its safety is the hash skip, not its size.
    Incremental { new_or_changed_hint: Option<u64> },
    /// Files that will be re-summarised and re-embedded whether or not
    /// they changed. [`UNKNOWN_SCOPE`] means "the whole project, count
    /// unknown".
    Rebuild { rebuild_files: u64 },
    /// Individual memory rows that will be re-embedded (no summariser).
    Rows { rows: u64 },
}

impl ScopeEstimate {
    /// Plain incremental work with no size hint.
    pub fn incremental() -> Self {
        Self::Incremental {
            new_or_changed_hint: None,
        }
    }
}

/// Which dependencies the work about to start actually uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderNeeds {
    /// Embeddings only — an in-place heal, for instance, never summarises.
    Embedding,
    /// A full index pass: chunk summaries and vectors.
    EmbeddingAndLlm,
}

/// Who started this work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkOrigin {
    /// Fold decided to do this on its own.
    SelfInitiated,
    /// A person asked through the API. Never refused.
    OperatorRequest,
}

/// Why the guard said no.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    EmbeddingProviderFailing,
    LlmProviderFailing,
    ScopeExceedsBound,
    NotIncremental,
}

impl RefusalCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EmbeddingProviderFailing => "embedding_provider_failing",
            Self::LlmProviderFailing => "llm_provider_failing",
            Self::ScopeExceedsBound => "scope_exceeds_bound",
            Self::NotIncremental => "not_incremental",
        }
    }
}

/// A refusal, in words safe to show anywhere.
///
/// `detail` is always written here, never copied from a provider response:
/// raw provider text may carry keys, account identifiers and prompt
/// fragments, and this text reaches job logs and `GET /status` (issue #47).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefusalReason {
    pub code: RefusalCode,
    pub detail: String,
}

impl RefusalReason {
    fn new(code: RefusalCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }

    /// Job-log wording, in the same register as the provider pause text:
    /// what did not happen, why, and what makes it happen later.
    pub fn job_log_message(&self, what: &str) -> String {
        format!(
            "Skipped: {} was not started because {}. Nothing was re-embedded; it is reconsidered on the next attempt.",
            what, self.detail
        )
    }
}

impl std::fmt::Display for RefusalReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

/// The guard's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardVerdict {
    Allow,
    Refuse(RefusalReason),
}

impl GuardVerdict {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow)
    }

    pub fn refusal(&self) -> Option<&RefusalReason> {
        match self {
            Self::Allow => None,
            Self::Refuse(reason) => Some(reason),
        }
    }

    /// Take the refusal out of the verdict.
    pub fn into_refusal(self) -> Option<RefusalReason> {
        match self {
            Self::Allow => None,
            Self::Refuse(reason) => Some(reason),
        }
    }
}

/// One path's question.
#[derive(Debug, Clone)]
pub struct GuardRequest {
    pub path: IndexPath,
    pub project_id: Option<String>,
    pub project_slug: Option<String>,
    pub scope: ScopeEstimate,
    pub needs: ProviderNeeds,
    pub origin: WorkOrigin,
    /// The LLM providers the work would pay. The server default unless set
    /// here; with [`GuardRequest::for_project`], always the project's own.
    pub llm_route: LlmRoute,
}

impl GuardRequest {
    /// Work fold started on its own. Refusable.
    pub fn self_initiated(path: IndexPath, scope: ScopeEstimate, needs: ProviderNeeds) -> Self {
        Self {
            path,
            project_id: None,
            project_slug: None,
            scope,
            needs,
            origin: WorkOrigin::SelfInitiated,
            llm_route: LlmRoute::ServerDefault,
        }
    }

    /// Work a person asked for. Advisory only, never refused.
    pub fn operator(path: IndexPath, scope: ScopeEstimate, needs: ProviderNeeds) -> Self {
        Self::self_initiated(path, scope, needs).with_origin(WorkOrigin::OperatorRequest)
    }

    pub fn with_origin(mut self, origin: WorkOrigin) -> Self {
        self.origin = origin;
        self
    }

    pub fn for_project(mut self, id: impl Into<String>, slug: impl Into<String>) -> Self {
        self.project_id = Some(id.into());
        self.project_slug = Some(slug.into());
        self
    }

    /// Ask about the LLM providers of `route`, for a pass that spans every
    /// project using them.
    pub fn on_llm_route(mut self, route: LlmRoute) -> Self {
        self.llm_route = route;
        self
    }
}

/// The last refusal, for `GET /status`. Carries no provider text.
#[derive(Debug, Clone, Serialize)]
pub struct GuardRefusalStatus {
    pub path: &'static str,
    pub code: RefusalCode,
    pub detail: String,
    pub project_slug: Option<String>,
    pub at: DateTime<Utc>,
}

/// Cached readiness state for the embedding dependency, shared between
/// `GET /health/ready` and the index guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbeddingReadiness {
    /// No embedding provider is configured.
    Unhealthy,
    /// A provider is configured, a probe is in flight, and no probe has
    /// finished yet.
    Unknown,
    /// The last cached one-input probe succeeded.
    Healthy { last_probe_at: DateTime<Utc> },
    /// A provider is configured, but the last cached one-input probe failed.
    Degraded {
        last_probe_at: DateTime<Utc>,
        error: String,
    },
}

/// Detailed record of the most recent completed embedding probe.
#[derive(Debug, Clone)]
struct EmbeddingProbeDetail {
    at: Instant,
    at_utc: DateTime<Utc>,
    ok: bool,
    error: Option<String>,
}

/// A probe answer and when it was given.
struct CachedProbe {
    at: Instant,
    ok: bool,
}

/// Probe and canary state for one [`LlmRoute`], so one account's outage says
/// nothing about another's.
#[derive(Default)]
struct LlmRouteState {
    /// Held across the probe, so concurrent callers single-flight.
    probe: Mutex<Option<CachedProbe>>,
    /// Armed with the route's `real_success_seq_on` when a real LLM call
    /// failed with `LlmUnavailable` yet the 1-token probe passed (e.g. a local
    /// router answering pings while real calls fail). While that count has not
    /// advanced, recovery ticks resume at most one canary job at a time
    /// instead of waking every paused job every 30 s.
    canary_armed_at_seq: RwLock<Option<u64>>,
    refusal_log_throttle: StdMutex<RefusalLogThrottle>,
}

struct RefusalLogState {
    last_logged_at: Instant,
    suppressed: u64,
}

/// Per-`(IndexPath, RefusalCode)` throttle for the refusal warning log, one
/// per [`LlmRoute`] so a healthy route's `Allow` can't reset a failing one's.
///
/// Logs once when a refusal state starts, then at most once per
/// [`REFUSAL_LOG_INTERVAL`] (30 s) while it continues. Clearing a path on a
/// self-initiated `Allow` ensures a new refusal episode logs immediately.
/// Key space is bounded to `IndexPath` x `RefusalCode` (at most 36 entries).
#[derive(Default)]
struct RefusalLogThrottle {
    entries: HashMap<(IndexPath, RefusalCode), RefusalLogState>,
}

impl RefusalLogThrottle {
    /// Record a refusal at `now`. Returns `Some(suppressed_count)` when a warn
    /// line should be emitted, or `None` when suppressed inside the interval.
    fn record_at(&mut self, path: IndexPath, code: RefusalCode, now: Instant) -> Option<u64> {
        match self.entries.get_mut(&(path, code)) {
            None => {
                self.entries.insert(
                    (path, code),
                    RefusalLogState {
                        last_logged_at: now,
                        suppressed: 0,
                    },
                );
                Some(0)
            }
            Some(state) => {
                if now.saturating_duration_since(state.last_logged_at) >= REFUSAL_LOG_INTERVAL {
                    let suppressed = state.suppressed;
                    state.last_logged_at = now;
                    state.suppressed = 0;
                    Some(suppressed)
                } else {
                    state.suppressed += 1;
                    None
                }
            }
        }
    }

    /// Clear provider-failure refusal throttle entries for `path` that this
    /// allowed check just proved healthy. An embeddings-only `Allow` does not
    /// clear `LlmProviderFailing`, so embeddings-only installs do not defeat
    /// the 30 s throttle on LLM refusals.
    fn clear_recovered(&mut self, path: IndexPath, needs: ProviderNeeds) {
        self.entries
            .remove(&(path, RefusalCode::EmbeddingProviderFailing));
        if needs == ProviderNeeds::EmbeddingAndLlm {
            self.entries
                .remove(&(path, RefusalCode::LlmProviderFailing));
        }
    }
}

struct IndexGuardInner {
    llm: Arc<LlmService>,
    embeddings: Arc<EmbeddingService>,
    /// The mutex is held across the probe, so concurrent callers
    /// single-flight rather than each issuing one.
    embedding_probe: Mutex<Option<CachedProbe>>,
    /// Timestamped outcome (and error message on failure) of the last
    /// completed embedding probe, readable without blocking on an in-flight
    /// probe so `GET /health/ready` can answer `unknown` while the first
    /// probe is still running.
    embedding_probe_detail: RwLock<Option<EmbeddingProbeDetail>>,
    /// True while a detached readiness probe task is already running, so
    /// concurrent or cancelled HTTP requests never launch a second probe.
    embedding_probe_in_flight: AtomicBool,
    /// Bumped on provider CRUD invalidation so an in-flight probe from an
    /// earlier provider config cannot write stale results over the cache.
    embedding_probe_generation: AtomicU64,
    /// Created on first use; bounded by the providers projects have named.
    llm_routes: StdMutex<HashMap<LlmRoute, Arc<LlmRouteState>>>,
    last_refusal: RwLock<Option<GuardRefusalStatus>>,
}

/// The shared guard. Cheap to clone; every clone shares one probe cache.
#[derive(Clone)]
pub struct IndexGuard {
    inner: Arc<IndexGuardInner>,
}

impl IndexGuard {
    pub fn new(llm: Arc<LlmService>, embeddings: Arc<EmbeddingService>) -> Self {
        Self {
            inner: Arc::new(IndexGuardInner {
                llm,
                embeddings,
                embedding_probe: Mutex::new(None),
                embedding_probe_detail: RwLock::new(None),
                embedding_probe_in_flight: AtomicBool::new(false),
                embedding_probe_generation: AtomicU64::new(0),
                llm_routes: StdMutex::default(),
                last_refusal: RwLock::new(None),
            }),
        }
    }

    fn llm_route_state(&self, route: &LlmRoute) -> Arc<LlmRouteState> {
        self.inner
            .llm_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(route.clone())
            .or_default()
            .clone()
    }

    /// Decide whether one pass may start.
    ///
    /// Call this ONCE per pass, before any work is queued or any row is
    /// read. See the module documentation on granularity.
    pub async fn check(&self, mut request: GuardRequest) -> GuardVerdict {
        if let Some(project_id) = &request.project_id {
            request.llm_route = self.inner.llm.route_for_project(project_id).await;
        }
        let health = self
            .provider_health(request.needs, &request.llm_route)
            .await;

        if request.origin == WorkOrigin::OperatorRequest {
            // A person asked. Tell them what we know and get out of the
            // way: the bound does not apply, and neither does a refusal.
            if let Some(reason) = health {
                warn!(
                    path = request.path.as_str(),
                    project = request.project_slug.as_deref().unwrap_or("-"),
                    code = reason.code.as_str(),
                    "Index guard advisory on an operator request: {}. Proceeding because it was asked for",
                    reason.detail
                );
            }
            return GuardVerdict::Allow;
        }

        if let Some(reason) = health {
            return self.refuse(&request, reason).await;
        }
        if let Some(reason) = Self::scope_verdict(request.scope) {
            return self.refuse(&request, reason).await;
        }

        // Provider-failure refusal states proven healthy by this check have
        // cleared; a future refusal episode should log immediately when it starts.
        self.llm_route_state(&request.llm_route)
            .refusal_log_throttle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear_recovered(request.path, request.needs);

        debug!(
            path = request.path.as_str(),
            project = request.project_slug.as_deref().unwrap_or("-"),
            "Index guard allowed a self-initiated pass"
        );
        GuardVerdict::Allow
    }

    /// Provider health for an operator path: the note to show, if any.
    /// Never refuses and never records a refusal.
    pub async fn advise(&self, needs: ProviderNeeds, route: &LlmRoute) -> Option<RefusalReason> {
        self.provider_health(needs, route).await
    }

    /// Cached one-input embedding probe for `GET /health/ready`, sharing the
    /// 30-second probe cache with the index guard and bounding each probe at
    /// 10 seconds.
    ///
    /// Probes run in a detached `tokio::spawn` task so a cancelled HTTP
    /// request (client timeout, k8s readiness probe timeout) never cancels the
    /// probe or breaks the 30 s single-flight cap:
    /// - No provider configured -> [`EmbeddingReadiness::Unhealthy`]
    /// - Fresh cached probe (< 30 s) -> [`EmbeddingReadiness::Healthy`] or
    ///   [`EmbeddingReadiness::Degraded`] with `last_probe_at`
    /// - Stale or no probe finished yet -> spawns at most one detached probe
    ///   and returns the last cached detail or [`EmbeddingReadiness::Unknown`]
    ///   immediately.
    pub async fn embedding_readiness(&self) -> EmbeddingReadiness {
        self.embedding_readiness_with_timeout(EMBEDDING_PROBE_TIMEOUT)
            .await
    }

    /// Testable variant of [`Self::embedding_readiness`] with an explicit probe timeout.
    pub async fn embedding_readiness_with_timeout(&self, timeout: Duration) -> EmbeddingReadiness {
        if !self.inner.embeddings.has_providers().await {
            return EmbeddingReadiness::Unhealthy;
        }

        let previous = self.inner.embedding_probe_detail.read().await.clone();
        if let Some(ref detail) = previous {
            if detail.at.elapsed() < PROBE_TTL {
                return Self::detail_to_readiness(detail.clone());
            }
        }

        // Launch at most one detached probe so a cancelled request cannot drop
        // the probe future and trigger repeated uncached provider calls.
        if self
            .inner
            .embedding_probe_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let guard = self.clone();
            tokio::spawn(async move {
                guard.run_detached_embedding_probe(timeout).await;
            });
        }

        match previous {
            Some(prev) => Self::detail_to_readiness(prev),
            None => EmbeddingReadiness::Unknown,
        }
    }

    async fn run_detached_embedding_probe(&self, timeout: Duration) {
        struct ClearFlag<'a>(&'a AtomicBool);
        impl Drop for ClearFlag<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _clear = ClearFlag(&self.inner.embedding_probe_in_flight);

        let generation = self
            .inner
            .embedding_probe_generation
            .load(Ordering::Acquire);
        let mut cached = self.inner.embedding_probe.lock().await;
        if let Some(detail) = self.inner.embedding_probe_detail.read().await.as_ref() {
            if detail.at.elapsed() < PROBE_TTL {
                return;
            }
        }
        let detail = self.execute_embedding_probe(timeout).await;
        if self
            .inner
            .embedding_probe_generation
            .load(Ordering::Acquire)
            == generation
        {
            *cached = Some(CachedProbe {
                at: detail.at,
                ok: detail.ok,
            });
            *self.inner.embedding_probe_detail.write().await = Some(detail);
        }
    }

    /// Clear cached embedding probe state (e.g. after embedding provider CRUD
    /// so the next readiness check probes the updated provider immediately).
    pub async fn invalidate_embedding_probe(&self) {
        self.inner
            .embedding_probe_generation
            .fetch_add(1, Ordering::AcqRel);
        *self.inner.embedding_probe_detail.write().await = None;
        if let Ok(mut cached) = self.inner.embedding_probe.try_lock() {
            *cached = None;
        }
    }

    fn detail_to_readiness(detail: EmbeddingProbeDetail) -> EmbeddingReadiness {
        if detail.ok {
            EmbeddingReadiness::Healthy {
                last_probe_at: detail.at_utc,
            }
        } else {
            EmbeddingReadiness::Degraded {
                last_probe_at: detail.at_utc,
                error: detail
                    .error
                    .unwrap_or_else(|| "Embedding provider probe failed".to_string()),
            }
        }
    }

    async fn execute_embedding_probe(&self, timeout: Duration) -> EmbeddingProbeDetail {
        let (ok, error) =
            match tokio::time::timeout(timeout, self.inner.embeddings.probe_detailed()).await {
                Ok(Ok(())) => (true, None),
                Ok(Err(err)) => (false, Some(err)),
                Err(_) => (
                    false,
                    Some(format!(
                        "Embedding provider probe timed out after {}s",
                        timeout.as_secs().max(1)
                    )),
                ),
            };
        EmbeddingProbeDetail {
            at: Instant::now(),
            at_utc: Utc::now(),
            ok,
            error,
        }
    }

    async fn run_and_cache_embedding_probe(
        &self,
        cached: &mut Option<CachedProbe>,
        timeout: Duration,
    ) -> EmbeddingProbeDetail {
        let generation = self
            .inner
            .embedding_probe_generation
            .load(Ordering::Acquire);
        let detail = self.execute_embedding_probe(timeout).await;
        if self
            .inner
            .embedding_probe_generation
            .load(Ordering::Acquire)
            == generation
        {
            *cached = Some(CachedProbe {
                at: detail.at,
                ok: detail.ok,
            });
            *self.inner.embedding_probe_detail.write().await = Some(detail.clone());
        }
        detail
    }

    /// Whether the providers are answering right now (cached). The job
    /// worker's claim gate and recovery loop both go through here, so a
    /// dead provider is one probe per 30 s for the whole process, not one
    /// per caller.
    pub async fn providers_healthy(&self, needs: ProviderNeeds, route: &LlmRoute) -> bool {
        self.provider_health(needs, route).await.is_none()
    }

    /// Whether `route`'s LLM provider alone is healthy right now (cached).
    /// Used by the indexer right before calling the summariser so files
    /// that need no LLM still index when only the LLM is down.
    pub async fn llm_healthy(&self, route: &LlmRoute) -> bool {
        self.llm_health(route).await.is_none()
    }

    /// Actively probe the server's own providers, bypassing the lazy
    /// "unprobed closed breaker = healthy" shortcut while sharing the
    /// process-wide probe cache. Used at worker startup so
    /// `providers_available` starts from a live probe rather than `true`.
    pub async fn probe_providers_live(&self, needs: ProviderNeeds) -> bool {
        if !self.inner.embeddings.has_providers().await {
            return false;
        }
        if !self.cached_embedding_probe().await {
            return false;
        }
        if needs == ProviderNeeds::EmbeddingAndLlm {
            let route = LlmRoute::ServerDefault;
            if !self.inner.llm.has_providers_on(&route).await
                || self.inner.llm.is_deferred_on(&route).await
            {
                return false;
            }
            if !self.cached_llm_probe(&route).await {
                return false;
            }
        }
        true
    }

    /// Live-probe `route`'s LLM provider after a real call returned
    /// `Error::LlmUnavailable`. Reuses a fresh failing cache entry within
    /// `PROBE_TTL` so concurrent failing jobs cost at most one probe, and
    /// reuses a fresh passing entry while canary mode is already armed (so a
    /// burst of probe-passes-calls-fail jobs does not each pay its own probe).
    /// When the live probe passes after a real failure, arms canary mode until
    /// a real completion succeeds so recovery ticks wake one canary job per
    /// tick instead of thundering every paused job every 30 s.
    pub async fn probe_llm_after_failure(&self, route: &LlmRoute) -> bool {
        let state = self.llm_route_state(route);
        if !self.inner.llm.has_providers_on(route).await
            || self.inner.llm.is_deferred_on(route).await
        {
            *state.canary_armed_at_seq.write().await = None;
            return false;
        }
        let mut cached = state.probe.lock().await;
        if let Some(previous) = cached.as_ref() {
            if previous.at.elapsed() < PROBE_TTL {
                if !previous.ok {
                    *state.canary_armed_at_seq.write().await = None;
                    return false;
                }
                if self.is_llm_canary_mode(route).await {
                    return true;
                }
            }
        }
        let ok = self.probe_llm(route).await;
        *cached = Some(CachedProbe {
            at: Instant::now(),
            ok,
        });
        *state.canary_armed_at_seq.write().await =
            ok.then(|| self.inner.llm.real_success_seq_on(route));
        ok
    }

    /// True while a recent real LLM call on `route` failed even though the
    /// 1-token probe passed, and no real LLM completion has succeeded since.
    pub async fn is_llm_canary_mode(&self, route: &LlmRoute) -> bool {
        let armed_at = *self.llm_route_state(route).canary_armed_at_seq.read().await;
        armed_at == Some(self.inner.llm.real_success_seq_on(route))
    }

    /// The last refusal, for `GET /status`.
    pub async fn last_refusal(&self) -> Option<GuardRefusalStatus> {
        self.inner.last_refusal.read().await.clone()
    }

    /// Record and log a refusal (rate-limited per path and reason), then return it.
    async fn refuse(&self, request: &GuardRequest, reason: RefusalReason) -> GuardVerdict {
        self.refuse_at(request, reason, Instant::now()).await
    }

    async fn refuse_at(
        &self,
        request: &GuardRequest,
        reason: RefusalReason,
        now: Instant,
    ) -> GuardVerdict {
        let emit = self
            .llm_route_state(&request.llm_route)
            .refusal_log_throttle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .record_at(request.path, reason.code, now);

        if let Some(suppressed) = emit {
            if suppressed > 0 {
                warn!(
                    path = request.path.as_str(),
                    project = request.project_slug.as_deref().unwrap_or("-"),
                    code = reason.code.as_str(),
                    suppressed,
                    "Index guard refused self-initiated indexing: {}",
                    reason.detail
                );
            } else {
                warn!(
                    path = request.path.as_str(),
                    project = request.project_slug.as_deref().unwrap_or("-"),
                    code = reason.code.as_str(),
                    "Index guard refused self-initiated indexing: {}",
                    reason.detail
                );
            }
        }
        {
            let mut slot = self.inner.last_refusal.write().await;
            *slot = Some(GuardRefusalStatus {
                path: request.path.as_str(),
                code: reason.code,
                detail: reason.detail.clone(),
                project_slug: request
                    .project_slug
                    .clone()
                    .or_else(|| request.project_id.clone()),
                at: Utc::now(),
            });
        }
        GuardVerdict::Refuse(reason)
    }

    /// The size question, asked only of self-initiated work.
    fn scope_verdict(scope: ScopeEstimate) -> Option<RefusalReason> {
        match scope {
            // Change detection is the safety here: already-indexed files
            // are hash-skipped, so the pass costs what changed, whatever
            // the project's size.
            ScopeEstimate::Incremental { .. } => None,
            ScopeEstimate::Rebuild {
                rebuild_files: UNKNOWN_SCOPE,
            } => Some(RefusalReason::new(
                RefusalCode::NotIncremental,
                "the work is a rebuild of unknown size, so it is neither incremental nor bounded; ask for it explicitly via the API",
            )),
            ScopeEstimate::Rebuild { rebuild_files } if rebuild_files
                > SELF_INITIATED_REEMBED_BOUND =>
            {
                Some(RefusalReason::new(
                    RefusalCode::ScopeExceedsBound,
                    format!(
                        "it would re-embed {} files unasked, above the self-initiated bound of {}; ask for it explicitly via the API",
                        rebuild_files, SELF_INITIATED_REEMBED_BOUND
                    ),
                ))
            }
            ScopeEstimate::Rows { rows } if rows > SELF_INITIATED_REEMBED_BOUND => {
                Some(RefusalReason::new(
                    RefusalCode::ScopeExceedsBound,
                    format!(
                        "it would re-embed {} rows unasked, above the self-initiated bound of {}; ask for it explicitly via the API",
                        rows, SELF_INITIATED_REEMBED_BOUND
                    ),
                ))
            }
            _ => None,
        }
    }

    /// Are the needed providers answering? `None` means yes.
    async fn provider_health(
        &self,
        needs: ProviderNeeds,
        route: &LlmRoute,
    ) -> Option<RefusalReason> {
        if let Some(reason) = self.embedding_health().await {
            return Some(reason);
        }
        if needs == ProviderNeeds::EmbeddingAndLlm {
            if let Some(reason) = self.llm_health(route).await {
                return Some(reason);
            }
        }
        None
    }

    /// True when the most recent live probe in `slot` failed. Because
    /// probes are asymmetric (a failing probe never arms the breaker),
    /// health checks must not fall back to the lazy "closed breaker = healthy"
    /// shortcut while the last probe was a failure.
    async fn last_probe_failed(slot: &Mutex<Option<CachedProbe>>) -> bool {
        matches!(slot.lock().await.as_ref(), Some(prev) if !prev.ok)
    }

    /// Embedding health, cheapest question first.
    async fn embedding_health(&self) -> Option<RefusalReason> {
        // 1. Nothing configured: no probe can change that. Placeholder
        //    hash embeddings would "succeed" while indexing nothing
        //    searchable, so this is a refusal, not health.
        if !self.inner.embeddings.has_providers().await {
            return Some(RefusalReason::new(
                RefusalCode::EmbeddingProviderFailing,
                "no embedding provider is configured",
            ));
        }
        // 2. Breaker closed, service usable, and no recent failed probe: the
        //    healthy steady state, which must cost nothing at all.
        if !self.inner.embeddings.is_in_error_state().await
            && self.inner.embeddings.is_available().await
            && !Self::last_probe_failed(&self.inner.embedding_probe).await
        {
            return None;
        }
        // 3. The breaker is open, the optimism window has reopened it, or
        //    the last probe failed. Only a live answer settles it.
        if self.cached_embedding_probe().await {
            None
        } else {
            Some(RefusalReason::new(
                RefusalCode::EmbeddingProviderFailing,
                "the embedding provider did not answer a one-input probe",
            ))
        }
    }

    /// LLM health on `route`, same order.
    async fn llm_health(&self, route: &LlmRoute) -> Option<RefusalReason> {
        let llm = &self.inner.llm;
        if !llm.has_providers_on(route).await {
            let detail = match route {
                LlmRoute::ServerDefault => "no LLM provider is configured",
                LlmRoute::Provider(_) => {
                    "the LLM provider chosen for the project is missing or disabled"
                }
                LlmRoute::Unresolved => "the project's LLM provider could not be read",
            };
            return Some(RefusalReason::new(RefusalCode::LlmProviderFailing, detail));
        }
        if llm.is_deferred_on(route).await {
            return Some(RefusalReason::new(
                RefusalCode::LlmProviderFailing,
                "every credentialed LLM provider is deferred by an upstream Retry-After",
            ));
        }
        if !llm.is_in_error_state_on(route).await
            && llm.is_available_on(route).await
            && !Self::last_probe_failed(&self.llm_route_state(route).probe).await
        {
            return None;
        }
        if self.cached_llm_probe(route).await {
            None
        } else {
            Some(RefusalReason::new(
                RefusalCode::LlmProviderFailing,
                "the LLM provider did not answer a one-token probe",
            ))
        }
    }

    /// One embedding probe per [`PROBE_TTL`], however many callers ask. The
    /// TTL is re-checked inside the lock, so callers that queued behind a
    /// running probe take its answer instead of issuing their own.
    async fn cached_embedding_probe(&self) -> bool {
        let mut cached = self.inner.embedding_probe.lock().await;
        if let Some(previous) = cached.as_ref() {
            if previous.at.elapsed() < PROBE_TTL {
                return previous.ok;
            }
        }
        let detail = self
            .run_and_cache_embedding_probe(&mut cached, EMBEDDING_PROBE_TIMEOUT)
            .await;
        detail.ok
    }

    /// One live LLM probe. The server default keeps its providers' own request
    /// timeouts; a project's provider gets [`PROJECT_LLM_PROBE_TIMEOUT`].
    async fn probe_llm(&self, route: &LlmRoute) -> bool {
        let probe = self.inner.llm.probe_on(route);
        match route {
            LlmRoute::ServerDefault => probe.await,
            LlmRoute::Provider(_) | LlmRoute::Unresolved => {
                tokio::time::timeout(PROJECT_LLM_PROBE_TIMEOUT, probe)
                    .await
                    .unwrap_or(false)
            }
        }
    }

    /// The same for the LLM: one probe per route per [`PROBE_TTL`].
    async fn cached_llm_probe(&self, route: &LlmRoute) -> bool {
        let state = self.llm_route_state(route);
        let mut cached = state.probe.lock().await;
        if let Some(previous) = cached.as_ref() {
            if previous.at.elapsed() < PROBE_TTL {
                return previous.ok;
            }
        }
        let ok = self.probe_llm(route).await;
        *cached = Some(CachedProbe {
            at: Instant::now(),
            ok,
        });
        ok
    }

    /// Expire cached probe timestamps (without discarding whether the last
    /// probe failed) so tests can exercise the 30 s recovery window without
    /// sleeping 30 seconds.
    #[cfg(test)]
    pub(crate) async fn expire_probe_cache(&self) {
        let expired = Instant::now() - PROBE_TTL - Duration::from_secs(1);
        if let Some(prev) = self.inner.embedding_probe.lock().await.as_mut() {
            prev.at = expired;
        }
        if let Some(prev) = self.inner.embedding_probe_detail.write().await.as_mut() {
            prev.at = expired;
        }
        let routes: Vec<Arc<LlmRouteState>> = self
            .inner
            .llm_routes
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for route in routes {
            if let Some(prev) = route.probe.lock().await.as_mut() {
                prev.at = expired;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{EmbeddingConfig, EmbeddingProvider, LlmConfig, LlmProvider};
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// An embedding endpoint that counts requests and can be switched
    /// between answering and failing.
    struct Stub {
        address: SocketAddr,
        hits: Arc<AtomicUsize>,
        server: tokio::task::JoinHandle<()>,
    }

    async fn embedding_stub(healthy: bool) -> Stub {
        use axum::{extract::State, http::StatusCode, routing::post, Json, Router};
        use serde_json::json;

        let hits = Arc::new(AtomicUsize::new(0));
        let healthy = Arc::new(AtomicBool::new(healthy));
        let state = (hits.clone(), healthy.clone());
        let app = Router::new()
            .route(
                "/embeddings",
                post(
                    |State((hits, healthy)): State<(Arc<AtomicUsize>, Arc<AtomicBool>)>| async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        if healthy.load(Ordering::SeqCst) {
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
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Stub {
            address,
            hits,
            server,
        }
    }

    fn embeddings_for(address: SocketAddr) -> Arc<EmbeddingService> {
        Arc::new(
            EmbeddingService::from_config(&EmbeddingConfig {
                providers: vec![EmbeddingProvider {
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
        )
    }

    /// An LLM endpoint that refuses every completion with a 400 (not
    /// retryable, so each call costs one request).
    async fn failing_llm_stub() -> (Arc<LlmService>, tokio::task::JoinHandle<()>) {
        use axum::{http::StatusCode, routing::post, Json, Router};
        use serde_json::json;

        let app = Router::new().route(
            "/chat/completions",
            post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": {"message": "no"}})),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let llm = Arc::new(LlmService::from_config(&LlmConfig {
            providers: vec![LlmProvider {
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

    fn no_llm() -> Arc<LlmService> {
        Arc::new(LlmService::from_config(&LlmConfig { providers: vec![] }))
    }

    /// Drive the embedding breaker open the way real work does, then
    /// forget the requests it took.
    async fn arm_breaker(embeddings: &EmbeddingService, hits: &AtomicUsize) {
        for _ in 0..3 {
            let _ = embeddings.embed_single("real work").await;
        }
        assert!(embeddings.is_in_error_state().await);
        hits.store(0, Ordering::SeqCst);
    }

    // ── Embedding readiness probe ───────────────────────────────────

    #[tokio::test]
    async fn embedding_readiness_unhealthy_when_unconfigured() {
        let empty_embeddings = Arc::new(
            EmbeddingService::from_config(&EmbeddingConfig {
                providers: vec![],
                dimension: 768,
            })
            .unwrap(),
        );
        let guard = IndexGuard::new(no_llm(), empty_embeddings);
        assert_eq!(
            guard.embedding_readiness().await,
            EmbeddingReadiness::Unhealthy
        );
    }

    async fn wait_for_readiness(guard: &IndexGuard, timeout: Duration) -> EmbeddingReadiness {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = guard.embedding_readiness_with_timeout(timeout).await;
            if state != EmbeddingReadiness::Unknown || Instant::now() >= deadline {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    #[tokio::test]
    async fn embedding_readiness_probes_once_and_shares_30s_cache_with_guard() {
        let stub = embedding_stub(true).await;
        let guard = IndexGuard::new(no_llm(), embeddings_for(stub.address));

        // First call returns Unknown immediately and launches one detached probe.
        assert_eq!(
            guard.embedding_readiness().await,
            EmbeddingReadiness::Unknown
        );
        let first = wait_for_readiness(&guard, EMBEDDING_PROBE_TIMEOUT).await;
        let first_ts = match first {
            EmbeddingReadiness::Healthy { last_probe_at } => last_probe_at,
            other => panic!("expected Healthy, got {other:?}"),
        };
        assert_eq!(stub.hits.load(Ordering::SeqCst), 1);

        // Second readiness call within 30 s reuses the cached probe.
        let second = guard.embedding_readiness().await;
        assert_eq!(
            second,
            EmbeddingReadiness::Healthy {
                last_probe_at: first_ts
            }
        );
        assert_eq!(stub.hits.load(Ordering::SeqCst), 1);

        // IndexGuard::cached_probe shares the exact same cache slot.
        assert!(guard.cached_embedding_probe().await);
        assert_eq!(stub.hits.load(Ordering::SeqCst), 1);

        // Invalidating the probe forces a fresh probe on the next check.
        guard.invalidate_embedding_probe().await;
        assert_eq!(
            guard.embedding_readiness().await,
            EmbeddingReadiness::Unknown
        );
        let third = wait_for_readiness(&guard, EMBEDDING_PROBE_TIMEOUT).await;
        assert!(matches!(third, EmbeddingReadiness::Healthy { .. }));
        assert_eq!(stub.hits.load(Ordering::SeqCst), 2);

        stub.server.abort();
    }

    #[tokio::test]
    async fn embedding_readiness_reports_degraded_with_error_on_unreachable_provider() {
        // Bind and drop a listener so the port refuses connections immediately.
        let closed_addr = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap()
        };
        let guard = IndexGuard::new(no_llm(), embeddings_for(closed_addr));

        assert_eq!(
            guard.embedding_readiness().await,
            EmbeddingReadiness::Unknown
        );
        let readiness = wait_for_readiness(&guard, EMBEDDING_PROBE_TIMEOUT).await;
        match readiness {
            EmbeddingReadiness::Degraded {
                last_probe_at: _,
                error,
            } => {
                assert!(
                    !error.is_empty(),
                    "degraded readiness must carry the probe error"
                );
            }
            other => panic!("expected Degraded on unreachable provider, got {other:?}"),
        }

        // Probe asymmetry: a failing readiness probe must NOT arm the breaker.
        assert!(!guard.inner.embeddings.is_in_error_state().await);
    }

    #[tokio::test]
    async fn embedding_readiness_dropped_caller_still_caches_single_probe_and_times_out_to_degraded(
    ) {
        use axum::{routing::post, Json, Router};
        use serde_json::json;

        // 1. Detached probe survives a dropped/cancelled caller future and caches 1 stub hit.
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let hits = Arc::new(AtomicUsize::new(0));
        let s_started = started.clone();
        let s_release = release.clone();
        let s_hits = hits.clone();
        let app = Router::new().route(
            "/embeddings",
            post(move || {
                let s_started = s_started.clone();
                let s_release = s_release.clone();
                let s_hits = s_hits.clone();
                async move {
                    s_hits.fetch_add(1, Ordering::SeqCst);
                    s_started.notify_one();
                    s_release.notified().await;
                    Json(json!({"data": [{"embedding": vec![0.01_f32; 768], "index": 0}]}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let guard = IndexGuard::new(no_llm(), embeddings_for(addr));

        // Caller wraps first readiness call in a short client-side timeout and drops it.
        let first = tokio::time::timeout(Duration::from_millis(50), guard.embedding_readiness())
            .await
            .expect("readiness returns immediately without blocking on the stub");
        assert_eq!(first, EmbeddingReadiness::Unknown);
        drop(first);

        // Wait until the detached probe hits the stub server.
        started.notified().await;

        // A second poll while the probe is still running gets Unknown and spawns no extra probe.
        assert_eq!(
            guard.embedding_readiness().await,
            EmbeddingReadiness::Unknown
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Release the stub so the detached probe finishes and populates the 30 s cache.
        release.notify_waiters();
        let settled = wait_for_readiness(&guard, EMBEDDING_PROBE_TIMEOUT).await;
        assert!(matches!(settled, EmbeddingReadiness::Healthy { .. }));
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "dropped first caller plus follow-up poll must cost exactly 1 probe"
        );

        // 2. When a detached probe exceeds its timeout, cache records Degraded with timeout message.
        guard.invalidate_embedding_probe().await;
        assert_eq!(
            guard
                .embedding_readiness_with_timeout(Duration::from_millis(200))
                .await,
            EmbeddingReadiness::Unknown
        );
        let timed_out = wait_for_readiness(&guard, Duration::from_millis(200)).await;
        match timed_out {
            EmbeddingReadiness::Degraded { error, .. } => {
                assert!(
                    error.contains("timed out"),
                    "expected timeout message, got: {error}"
                );
            }
            other => panic!("expected Degraded after timeout, got {other:?}"),
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        release.notify_waiters();
        server.abort();
    }

    // ── Provider health ─────────────────────────────────────────────

    /// The healthy steady state costs nothing: a closed breaker is taken
    /// at its word, so a fleet of healthy tenants never pays for the guard.
    #[tokio::test]
    async fn a_closed_breaker_is_allowed_without_probing() {
        let stub = embedding_stub(true).await;
        let guard = IndexGuard::new(no_llm(), embeddings_for(stub.address));

        let verdict = guard
            .check(GuardRequest::self_initiated(
                IndexPath::HealJob,
                ScopeEstimate::Rows { rows: 10 },
                ProviderNeeds::Embedding,
            ))
            .await;

        assert_eq!(verdict, GuardVerdict::Allow);
        assert_eq!(
            stub.hits.load(Ordering::SeqCst),
            0,
            "the healthy steady state must not probe"
        );
        stub.server.abort();
    }

    /// A failing provider whose breaker is open refuses, on one probe.
    #[tokio::test]
    async fn an_open_breaker_probes_once_and_refuses() {
        let stub = embedding_stub(false).await;
        let embeddings = embeddings_for(stub.address);
        arm_breaker(&embeddings, &stub.hits).await;
        let guard = IndexGuard::new(no_llm(), embeddings);

        let verdict = guard
            .check(GuardRequest::self_initiated(
                IndexPath::StartupHeal,
                ScopeEstimate::Rows { rows: 10 },
                ProviderNeeds::Embedding,
            ))
            .await;

        assert_eq!(
            verdict.refusal().map(|r| r.code),
            Some(RefusalCode::EmbeddingProviderFailing)
        );
        assert_eq!(stub.hits.load(Ordering::SeqCst), 1, "exactly one probe");
        // No provider text reaches the recorded refusal (issue #47).
        let recorded = guard.last_refusal().await.unwrap();
        assert_eq!(recorded.path, "startup_heal");
        assert!(!recorded.detail.contains("upstream is down"));
        stub.server.abort();
    }

    /// A configuration with no embedding provider is refused outright:
    /// hash placeholders are not health.
    #[tokio::test]
    async fn no_configured_provider_refuses_without_probing() {
        let embeddings = Arc::new(
            EmbeddingService::from_config(&EmbeddingConfig {
                providers: vec![],
                dimension: 768,
            })
            .unwrap(),
        );
        let guard = IndexGuard::new(no_llm(), embeddings);

        let verdict = guard
            .check(GuardRequest::self_initiated(
                IndexPath::StartupHeal,
                ScopeEstimate::incremental(),
                ProviderNeeds::Embedding,
            ))
            .await;

        assert_eq!(
            verdict.refusal().map(|r| r.code),
            Some(RefusalCode::EmbeddingProviderFailing)
        );
    }

    /// Work that needs the summariser is refused when the LLM is the
    /// broken half, with its own code. As for embeddings, a closed
    /// breaker is taken at its word: the refusal starts once the LLM has
    /// actually failed, which is when there is something to refuse.
    #[tokio::test]
    async fn a_dead_llm_refuses_work_that_needs_it() {
        let stub = embedding_stub(true).await;
        let (llm, llm_server) = failing_llm_stub().await;
        for _ in 0..3 {
            assert!(llm.complete("real work", 16).await.is_err());
        }
        assert!(llm.is_in_error_state_on(&LlmRoute::ServerDefault).await);
        let guard = IndexGuard::new(llm, embeddings_for(stub.address));

        // Embeddings-only work is unaffected.
        assert_eq!(
            guard
                .check(GuardRequest::self_initiated(
                    IndexPath::HealJob,
                    ScopeEstimate::Rows { rows: 1 },
                    ProviderNeeds::Embedding,
                ))
                .await,
            GuardVerdict::Allow
        );

        // A full pass is not: the LLM breaker is open, so it is probed,
        // and the answer is still no.
        let verdict = guard
            .check(GuardRequest::self_initiated(
                IndexPath::HealDeferredReindex,
                ScopeEstimate::incremental(),
                ProviderNeeds::EmbeddingAndLlm,
            ))
            .await;
        assert_eq!(
            verdict.refusal().map(|r| r.code),
            Some(RefusalCode::LlmProviderFailing)
        );
        stub.server.abort();
        llm_server.abort();
    }

    // ── Single flight and pass-level granularity ────────────────────

    /// Ten concurrent callers inside the TTL share one probe. Without
    /// this, the claim gate, the recovery loop and every call site would
    /// each hammer a provider that is already struggling.
    #[tokio::test]
    async fn concurrent_callers_share_one_probe() {
        let stub = embedding_stub(false).await;
        let embeddings = embeddings_for(stub.address);
        arm_breaker(&embeddings, &stub.hits).await;
        let guard = IndexGuard::new(no_llm(), embeddings);

        let mut handles = Vec::new();
        for _ in 0..10 {
            let guard = guard.clone();
            handles.push(tokio::spawn(async move {
                guard
                    .providers_healthy(ProviderNeeds::Embedding, &LlmRoute::ServerDefault)
                    .await
            }));
        }
        for handle in handles {
            assert!(!handle.await.unwrap());
        }

        assert_eq!(
            stub.hits.load(Ordering::SeqCst),
            1,
            "ten concurrent checks, one provider call"
        );
        stub.server.abort();
    }

    /// The guard is a pass-level question. Even a caller that mistakenly
    /// asked once per file in a fifty-file pass would still cost one
    /// provider call, but the contract is one check per pass.
    #[tokio::test]
    async fn guard_probes_once_per_pass_never_once_per_file() {
        let stub = embedding_stub(false).await;
        let embeddings = embeddings_for(stub.address);
        arm_breaker(&embeddings, &stub.hits).await;
        let guard = IndexGuard::new(no_llm(), embeddings);

        // One pass over a fifty-file fixture: one check, one probe.
        let verdict = guard
            .check(GuardRequest::self_initiated(
                IndexPath::PatternChange,
                ScopeEstimate::Rebuild { rebuild_files: 50 },
                ProviderNeeds::Embedding,
            ))
            .await;
        assert!(!verdict.is_allowed());
        assert_eq!(stub.hits.load(Ordering::SeqCst), 1);

        for _ in 0..50 {
            let _ = guard
                .providers_healthy(ProviderNeeds::Embedding, &LlmRoute::ServerDefault)
                .await;
        }
        assert_eq!(
            stub.hits.load(Ordering::SeqCst),
            1,
            "the cache bounds even a per-file mistake to one call"
        );
        stub.server.abort();
    }

    // ── The bound ───────────────────────────────────────────────────

    /// Incremental work always passes the bound, whatever its hint says:
    /// its safety is the hash skip, not its size.
    #[test]
    fn incremental_work_always_passes_the_bound() {
        assert!(IndexGuard::scope_verdict(ScopeEstimate::incremental()).is_none());
        assert!(IndexGuard::scope_verdict(ScopeEstimate::Incremental {
            new_or_changed_hint: Some(9_206),
        })
        .is_none());
    }

    /// The bound's edges, exactly where the design put them.
    #[test]
    fn the_bound_bites_above_five_hundred_only() {
        assert!(IndexGuard::scope_verdict(ScopeEstimate::Rows { rows: 500 }).is_none());
        assert_eq!(
            IndexGuard::scope_verdict(ScopeEstimate::Rows { rows: 501 }).map(|r| r.code),
            Some(RefusalCode::ScopeExceedsBound)
        );
        assert!(IndexGuard::scope_verdict(ScopeEstimate::Rebuild { rebuild_files: 500 }).is_none());
        assert_eq!(
            IndexGuard::scope_verdict(ScopeEstimate::Rebuild { rebuild_files: 501 })
                .map(|r| r.code),
            Some(RefusalCode::ScopeExceedsBound)
        );
        // A rebuild of unknown size cannot be bounded, so it is not
        // something fold may start by itself.
        assert_eq!(
            IndexGuard::scope_verdict(ScopeEstimate::Rebuild {
                rebuild_files: UNKNOWN_SCOPE
            })
            .map(|r| r.code),
            Some(RefusalCode::NotIncremental)
        );
    }

    /// An operator request is never refused: not by the bound, not by a
    /// dead provider. Somebody asked, and they will see the outcome.
    #[tokio::test]
    async fn an_operator_request_is_never_refused() {
        let stub = embedding_stub(false).await;
        let embeddings = embeddings_for(stub.address);
        arm_breaker(&embeddings, &stub.hits).await;
        let guard = IndexGuard::new(no_llm(), embeddings);

        let verdict = guard
            .check(GuardRequest::operator(
                IndexPath::PatternChange,
                ScopeEstimate::Rebuild {
                    rebuild_files: 9_206,
                },
                ProviderNeeds::EmbeddingAndLlm,
            ))
            .await;

        assert_eq!(verdict, GuardVerdict::Allow);
        assert!(
            guard.last_refusal().await.is_none(),
            "an advisory is not a refusal and must not be recorded as one"
        );
        // The advisory itself is still available to the handler.
        assert!(guard
            .advise(ProviderNeeds::Embedding, &LlmRoute::ServerDefault)
            .await
            .is_some());
        stub.server.abort();
    }

    /// A failed startup live probe must keep the guard refusing LLM work
    /// even though probe asymmetry leaves the breaker closed (`error_count == 0`).
    /// Embeddings-only work stays allowed, and repeated checks inside the TTL
    /// reuse the single cached probe.
    #[tokio::test]
    async fn startup_probe_failure_is_honoured_even_when_breaker_is_closed() {
        use axum::{extract::State, http::StatusCode, routing::post, Json, Router};
        use serde_json::json;

        let stub = embedding_stub(true).await;
        let llm_hits = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/chat/completions",
                post(|State(hits): State<Arc<AtomicUsize>>| async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error": {"message": "No model to run on"}})),
                    )
                }),
            )
            .with_state(llm_hits.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let llm_server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let llm = Arc::new(LlmService::from_config(&LlmConfig {
            providers: vec![LlmProvider {
                name: "test".to_string(),
                provider_type: Some("openai_compat".to_string()),
                base_url: format!("http://{address}"),
                model: "test".to_string(),
                api_key: "unused".to_string(),
                priority: 1,
                extra_headers: None,
            }],
        }));
        let guard = IndexGuard::new(llm.clone(), embeddings_for(stub.address));

        assert!(
            !guard
                .probe_providers_live(ProviderNeeds::EmbeddingAndLlm)
                .await
        );
        assert_eq!(llm_hits.load(Ordering::SeqCst), 1, "one startup probe");
        assert!(
            !llm.is_in_error_state_on(&LlmRoute::ServerDefault).await,
            "probe asymmetry: failing probe must not arm the breaker"
        );

        // Inside the TTL, LLM health stays false with zero extra probes.
        assert!(!guard.llm_healthy(&LlmRoute::ServerDefault).await);
        assert!(
            !guard
                .providers_healthy(ProviderNeeds::EmbeddingAndLlm, &LlmRoute::ServerDefault)
                .await
        );
        assert_eq!(llm_hits.load(Ordering::SeqCst), 1);

        // Embeddings-only work is unaffected.
        assert!(
            guard
                .providers_healthy(ProviderNeeds::Embedding, &LlmRoute::ServerDefault)
                .await
        );

        stub.server.abort();
        llm_server.abort();
    }

    /// Concurrent `probe_llm_after_failure` callers during a 401 burst
    /// single-flight into exactly one probe call.
    #[tokio::test]
    async fn probe_llm_after_failure_is_single_flight_during_a_401_burst() {
        use axum::{extract::State, http::StatusCode, routing::post, Json, Router};
        use serde_json::json;

        let stub = embedding_stub(true).await;
        let llm_hits = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/chat/completions",
                post(|State(hits): State<Arc<AtomicUsize>>| async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error": {"message": "No model to run on"}})),
                    )
                }),
            )
            .with_state(llm_hits.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let llm_server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let llm = Arc::new(LlmService::from_config(&LlmConfig {
            providers: vec![LlmProvider {
                name: "test".to_string(),
                provider_type: Some("openai_compat".to_string()),
                base_url: format!("http://{address}"),
                model: "test".to_string(),
                api_key: "unused".to_string(),
                priority: 1,
                extra_headers: None,
            }],
        }));
        let guard = IndexGuard::new(llm, embeddings_for(stub.address));

        let mut handles = Vec::new();
        for _ in 0..10 {
            let g = guard.clone();
            handles.push(tokio::spawn(async move {
                g.probe_llm_after_failure(&LlmRoute::ServerDefault).await
            }));
        }
        for handle in handles {
            assert!(!handle.await.unwrap());
        }
        assert!(
            !guard
                .probe_llm_after_failure(&LlmRoute::ServerDefault)
                .await
        );
        assert_eq!(
            llm_hits.load(Ordering::SeqCst),
            1,
            "burst of failure probes must cost one provider call"
        );

        stub.server.abort();
        llm_server.abort();
    }

    // ── Refusal warning throttle ────────────────────────────────────

    #[test]
    fn refusal_log_throttle_logs_on_start_then_at_most_once_per_30s_per_path_and_reason() {
        let mut throttle = RefusalLogThrottle::default();
        let t0 = Instant::now();

        // First refusal logs immediately.
        assert_eq!(
            throttle.record_at(IndexPath::JobResume, RefusalCode::LlmProviderFailing, t0),
            Some(0)
        );

        // Repeats every 2 s inside the 30 s window are suppressed.
        for secs in (2..30).step_by(2) {
            assert_eq!(
                throttle.record_at(
                    IndexPath::JobResume,
                    RefusalCode::LlmProviderFailing,
                    t0 + Duration::from_secs(secs),
                ),
                None,
                "repeat at +{secs}s must be suppressed"
            );
        }

        // Different path logs immediately even inside the 30 s window.
        assert_eq!(
            throttle.record_at(
                IndexPath::StartupHeal,
                RefusalCode::LlmProviderFailing,
                t0 + Duration::from_secs(4),
            ),
            Some(0)
        );

        // Different reason on the same path also logs immediately.
        assert_eq!(
            throttle.record_at(
                IndexPath::JobResume,
                RefusalCode::EmbeddingProviderFailing,
                t0 + Duration::from_secs(6),
            ),
            Some(0)
        );

        // At +30 s, the original (path, reason) logs once with the 14 suppressed repeats.
        assert_eq!(
            throttle.record_at(
                IndexPath::JobResume,
                RefusalCode::LlmProviderFailing,
                t0 + Duration::from_secs(30),
            ),
            Some(14)
        );
        // Immediate repeat after +30 s is suppressed again.
        assert_eq!(
            throttle.record_at(
                IndexPath::JobResume,
                RefusalCode::LlmProviderFailing,
                t0 + Duration::from_secs(32),
            ),
            None
        );

        // An embeddings-only Allow must NOT clear an active LLM refusal on the same path.
        throttle.clear_recovered(IndexPath::JobResume, ProviderNeeds::Embedding);
        assert_eq!(
            throttle.record_at(
                IndexPath::JobResume,
                RefusalCode::LlmProviderFailing,
                t0 + Duration::from_secs(34),
            ),
            None
        );

        // Clearing with EmbeddingAndLlm recovery means a fresh refusal state logs immediately.
        throttle.clear_recovered(IndexPath::JobResume, ProviderNeeds::EmbeddingAndLlm);
        assert_eq!(
            throttle.record_at(
                IndexPath::JobResume,
                RefusalCode::LlmProviderFailing,
                t0 + Duration::from_secs(36),
            ),
            Some(0)
        );
    }

    #[tokio::test]
    async fn refuse_throttles_warn_logs_while_updating_last_refusal_for_status() {
        use tracing::instrument::WithSubscriber;

        #[derive(Clone)]
        struct Buf(Arc<StdMutex<Vec<u8>>>);
        struct BufWriter(Arc<StdMutex<Vec<u8>>>);
        impl std::io::Write for BufWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
            type Writer = BufWriter;
            fn make_writer(&'a self) -> Self::Writer {
                BufWriter(self.0.clone())
            }
        }

        let log_buf = Arc::new(StdMutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(Buf(log_buf.clone()))
            .finish();

        async {
            let stub = embedding_stub(true).await;
            let guard = IndexGuard::new(no_llm(), embeddings_for(stub.address));
            let req_a = GuardRequest::self_initiated(
                IndexPath::JobResume,
                ScopeEstimate::incremental(),
                ProviderNeeds::EmbeddingAndLlm,
            )
            .for_project("p1", "proj-a");
            let req_b = GuardRequest::self_initiated(
                IndexPath::JobResume,
                ScopeEstimate::incremental(),
                ProviderNeeds::EmbeddingAndLlm,
            )
            .for_project("p2", "proj-b");
            let reason = RefusalReason::new(
                RefusalCode::LlmProviderFailing,
                "no LLM provider is configured",
            );

            let t0 = Instant::now();
            // 15 refusals spaced 2 s apart (t=0..28s): only 1 warn emitted,
            // while last_refusal still reflects the latest refusal for /status.
            for i in 0..15 {
                let req = if i == 14 { &req_b } else { &req_a };
                let verdict = guard
                    .refuse_at(req, reason.clone(), t0 + Duration::from_secs(i * 2))
                    .await;
                assert!(!verdict.is_allowed());
            }

            let log = String::from_utf8_lossy(&log_buf.lock().unwrap()).into_owned();
            assert_eq!(
                log.matches("Index guard refused self-initiated indexing").count(),
                1,
                "expected 1 warn across 28 s of 2 s polls, got: {log}"
            );
            let status = guard.last_refusal().await.expect("last_refusal set");
            assert_eq!(status.path, "job_resume");
            assert_eq!(status.code, RefusalCode::LlmProviderFailing);
            assert_eq!(status.project_slug.as_deref(), Some("proj-b"));

            // At t=30s, next refusal emits a second warn (with suppressed=14).
            let _ = guard
                .refuse_at(&req_b, reason.clone(), t0 + Duration::from_secs(30))
                .await;
            let log = String::from_utf8_lossy(&log_buf.lock().unwrap()).into_owned();
            assert_eq!(
                log.matches("Index guard refused self-initiated indexing").count(),
                2,
                "expected second warn at +30 s, got: {log}"
            );
            assert!(log.contains("suppressed=14"), "expected suppressed=14: {log}");

            // An embeddings-only Allow on the same path must NOT reset the LLM refusal throttle.
            let allow_embed = guard
                .check(GuardRequest::self_initiated(
                    IndexPath::JobResume,
                    ScopeEstimate::incremental(),
                    ProviderNeeds::Embedding,
                ))
                .await;
            assert!(allow_embed.is_allowed());

            let _ = guard
                .refuse_at(&req_a, reason.clone(), t0 + Duration::from_secs(32))
                .await;
            let log = String::from_utf8_lossy(&log_buf.lock().unwrap()).into_owned();
            assert_eq!(
                log.matches("Index guard refused self-initiated indexing")
                    .count(),
                2,
                "embeddings-only Allow must not reset LLM refusal throttle: {log}"
            );

            // Once EmbeddingAndLlm recovers, a subsequent LLM refusal logs immediately.
            guard
                .llm_route_state(&LlmRoute::ServerDefault)
                .refusal_log_throttle
                .lock()
                .unwrap()
                .clear_recovered(IndexPath::JobResume, ProviderNeeds::EmbeddingAndLlm);
            let _ = guard
                .refuse_at(&req_a, reason, t0 + Duration::from_secs(34))
                .await;
            let log = String::from_utf8_lossy(&log_buf.lock().unwrap()).into_owned();
            assert_eq!(
                log.matches("Index guard refused self-initiated indexing")
                    .count(),
                3,
                "expected immediate warn after LLM state recovered and refused again: {log}"
            );

            stub.server.abort();
        }
        .with_subscriber(subscriber)
        .await;
    }
}
