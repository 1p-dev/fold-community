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

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::Serialize;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, warn};

use super::{EmbeddingService, LlmService};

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
/// claim gate and every call site share one answer instead of each paying
/// its own provider call.
const PROBE_TTL: Duration = Duration::from_secs(30);

/// Which self-initiated path is asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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

/// A probe answer and when it was given.
struct CachedProbe {
    at: Instant,
    ok: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProviderKind {
    Embedding,
    Llm,
}

struct IndexGuardInner {
    llm: Arc<LlmService>,
    embeddings: Arc<EmbeddingService>,
    /// One slot per provider kind. The mutex is held across the probe, so
    /// concurrent callers single-flight rather than each issuing one.
    embedding_probe: Mutex<Option<CachedProbe>>,
    llm_probe: Mutex<Option<CachedProbe>>,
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
                llm_probe: Mutex::new(None),
                last_refusal: RwLock::new(None),
            }),
        }
    }

    /// Decide whether one pass may start.
    ///
    /// Call this ONCE per pass, before any work is queued or any row is
    /// read. See the module documentation on granularity.
    pub async fn check(&self, request: GuardRequest) -> GuardVerdict {
        let health = self.provider_health(request.needs).await;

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

        debug!(
            path = request.path.as_str(),
            project = request.project_slug.as_deref().unwrap_or("-"),
            "Index guard allowed a self-initiated pass"
        );
        GuardVerdict::Allow
    }

    /// Provider health for an operator path: the note to show, if any.
    /// Never refuses and never records a refusal.
    pub async fn advise(&self, needs: ProviderNeeds) -> Option<RefusalReason> {
        self.provider_health(needs).await
    }

    /// Whether the providers are answering right now (cached). The job
    /// worker's claim gate and recovery loop both go through here, so a
    /// dead provider is one probe per 30 s for the whole process, not one
    /// per caller.
    pub async fn providers_healthy(&self, needs: ProviderNeeds) -> bool {
        self.provider_health(needs).await.is_none()
    }

    /// The last refusal, for `GET /status`.
    pub async fn last_refusal(&self) -> Option<GuardRefusalStatus> {
        self.inner.last_refusal.read().await.clone()
    }

    /// Record and log a refusal, then return it.
    async fn refuse(&self, request: &GuardRequest, reason: RefusalReason) -> GuardVerdict {
        warn!(
            path = request.path.as_str(),
            project = request.project_slug.as_deref().unwrap_or("-"),
            code = reason.code.as_str(),
            "Index guard refused self-initiated indexing: {}",
            reason.detail
        );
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
    async fn provider_health(&self, needs: ProviderNeeds) -> Option<RefusalReason> {
        if let Some(reason) = self.embedding_health().await {
            return Some(reason);
        }
        if needs == ProviderNeeds::EmbeddingAndLlm {
            if let Some(reason) = self.llm_health().await {
                return Some(reason);
            }
        }
        None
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
        // 2. Breaker closed and the service reports itself usable: the
        //    healthy steady state, which must cost nothing at all.
        if !self.inner.embeddings.is_in_error_state().await
            && self.inner.embeddings.is_available().await
        {
            return None;
        }
        // 3. The breaker is open, or the optimism window has reopened it.
        //    Only a live answer settles it.
        if self.cached_probe(ProviderKind::Embedding).await {
            None
        } else {
            Some(RefusalReason::new(
                RefusalCode::EmbeddingProviderFailing,
                "the embedding provider did not answer a one-input probe",
            ))
        }
    }

    /// LLM health, same order.
    async fn llm_health(&self) -> Option<RefusalReason> {
        if !self.inner.llm.has_providers().await {
            return Some(RefusalReason::new(
                RefusalCode::LlmProviderFailing,
                "no LLM provider is configured",
            ));
        }
        if self.inner.llm.all_credentialed_providers_deferred().await {
            return Some(RefusalReason::new(
                RefusalCode::LlmProviderFailing,
                "every credentialed LLM provider is deferred by an upstream Retry-After",
            ));
        }
        if !self.inner.llm.is_in_error_state().await && self.inner.llm.is_available().await {
            return None;
        }
        if self.cached_probe(ProviderKind::Llm).await {
            None
        } else {
            Some(RefusalReason::new(
                RefusalCode::LlmProviderFailing,
                "the LLM provider did not answer a one-token probe",
            ))
        }
    }

    /// One probe per provider kind per [`PROBE_TTL`], however many callers
    /// ask. The TTL is re-checked inside the lock, so callers that queued
    /// behind a running probe take its answer instead of issuing their own.
    async fn cached_probe(&self, kind: ProviderKind) -> bool {
        let slot = match kind {
            ProviderKind::Embedding => &self.inner.embedding_probe,
            ProviderKind::Llm => &self.inner.llm_probe,
        };
        let mut cached = slot.lock().await;
        if let Some(previous) = cached.as_ref() {
            if previous.at.elapsed() < PROBE_TTL {
                return previous.ok;
            }
        }
        let ok = match kind {
            ProviderKind::Embedding => self.inner.embeddings.probe().await,
            ProviderKind::Llm => self.inner.llm.probe().await,
        };
        *cached = Some(CachedProbe {
            at: Instant::now(),
            ok,
        });
        ok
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
        assert!(llm.is_in_error_state().await);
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
                guard.providers_healthy(ProviderNeeds::Embedding).await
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
            let _ = guard.providers_healthy(ProviderNeeds::Embedding).await;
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
        assert!(IndexGuard::scope_verdict(ScopeEstimate::Rebuild {
            rebuild_files: 500
        })
        .is_none());
        assert_eq!(
            IndexGuard::scope_verdict(ScopeEstimate::Rebuild {
                rebuild_files: 501
            })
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
        assert!(guard.advise(ProviderNeeds::Embedding).await.is_some());
        stub.server.abort();
    }
}
