//! LLM service with multi-provider fallback.
//!
//! Supports Gemini, Anthropic (Claude), OpenRouter, OpenAI, and any OpenAI-compatible
//! v1 endpoint (CLI Proxy API, LiteLLM, LocalAI, vLLM, etc.) with automatic fallback
//! when rate limits are hit or providers fail.
//!
//! Providers are loaded from the database with fallback to environment variables
//! for initial seeding.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::sync::RwLock;
use tokio::time::sleep;
use tracing::{debug, info, warn};

use super::token_usage::{estimate_tokens, normalize_token_usage, ReportedTokenUsage};
use super::ClaudeCodeService;
use crate::config::LlmConfig;
use crate::db::{
    list_enabled_llm_providers, reconcile_llm_provider_keys_from_env, record_llm_provider_usage,
    seed_claudecode_provider_at_startup, seed_llm_providers_from_env, DbPool, LlmProviderRow,
    NewProjectTokenUsage, ProjectTokenUsageKind, ProjectTokenUsageOperation,
};
use crate::error::{Error, Result};
use crate::models::{CodeSummary, CommitInfo, Memory, SuggestedLink};

/// Maximum attempts per provider before fallback. Six attempts with
/// doubling backoff (0.5s start) rides out provider 5xx bursts of up to
/// ~15s without failing the file.
const MAX_RETRIES: u32 = 6;

/// Safe floor char boundary (stable alternative to str::floor_char_boundary)
fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        s.len()
    } else {
        let mut i = index;
        while i > 0 && !s.is_char_boundary(i) {
            i -= 1;
        }
        i
    }
}

/// Delay between retries (doubles each time)
const RETRY_DELAY_MS: u64 = 500;

/// Attempts for a connection-level transport failure (issue #50): the
/// request never reached a model, so a retry costs latency only. Three
/// attempts with the RETRY_DELAY_MS backoff wait at most 1.5 s per call.
/// The budget is deliberately separate from MAX_RETRIES, which covers
/// provider-side 429/5xx answers and their Retry-After schedule (#38).
const TRANSPORT_ATTEMPTS: u32 = 3;

/// Message prefixes written at the two transport sites in call_provider.
/// The transport classifier matches these and nothing else, so no provider
/// text is ever interpreted.
const SEND_FAILED_PREFIX: &str = "Request failed: ";
const READ_FAILED_PREFIX: &str = "Failed to read response: ";

/// A 429 Retry-After at or below this many seconds is waited out inline in
/// the retry loop. Anything longer defers the provider until the advertised
/// time and fails over immediately: a day-scale Retry-After is a real signal
/// (provider account usage windows), not a transient throttle (issue #38).
const RETRY_AFTER_INLINE_MAX_SECS: u64 = 30;

/// Cap on honouring Retry-After: defer a provider for at most 30 minutes,
/// however large the advertised value (e.g. a day-scale Retry-After from a
/// gateway). Deferrals live in memory only and clear on server restart or
/// any LLM provider update through the API.
const RETRY_AFTER_CAP_SECS: u64 = 30 * 60;

/// Minimum interval between health checks (to avoid costs)
const HEALTH_CHECK_INTERVAL_SECS: u64 = 60;

/// Number of consecutive errors before marking unavailable
const ERROR_THRESHOLD: u32 = 3;

/// The one prompt [`LlmService::probe`] sends: as short and as cheap as a
/// completion can be, so a health check costs a single token (issue #54).
const PROBE_PROMPT: &str = "ping";

/// Header naming the Fold project a call is made for, sent only to providers
/// that opt in (`send_project_header`). A gateway in front of several payers
/// can use it to bill each project's calls to that project.
pub const PROJECT_HEADER: &str = "X-Fold-Project";

/// Default output token ceiling for single-item file and chunk summaries.
/// Replaces the old hardcoded 650-token limit that frequently truncated
/// JSON summaries behind routers with longer system prompts.
pub const DEFAULT_SUMMARY_MAX_TOKENS: u32 = 1500;

/// Upper bound on `max_tokens` when retrying a truncated summary once.
const MAX_SUMMARY_RETRY_TOKENS: u32 = 16_384;

/// Appended to a summary prompt on the one-shot retry after output truncation.
const TRUNCATION_RETRY_INSTRUCTION: &str = "\n\nYour previous reply was cut off at the output token limit. Be brief (1-2 concise sentences per summary) and return ONLY valid, complete JSON.";

/// Runtime provider configuration (loaded from database)
#[derive(Debug, Clone)]
pub struct RuntimeLlmProvider {
    pub id: String,
    /// Unique name/label for this provider instance (e.g. "anthropic", "fast-proxy", "local-llama")
    pub name: String,
    /// Provider type controls API format dispatch (e.g. "anthropic", "gemini", "openai_compat").
    /// Falls back to `name` when not explicitly set in config.
    pub provider_type: String,
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub oauth_access_token: Option<String>,
    pub priority: i32,
    pub extra_headers: Option<HashMap<String, String>>,
    /// Send [`PROJECT_HEADER`] with the project's ID on every call made for
    /// a project. Off unless the provider's config sets `send_project_header`,
    /// so a provider that never asked for it never sees project IDs.
    pub send_project_header: bool,
    /// Optional per-provider HTTP request timeout override in seconds.
    /// When `None`, falls back to the service default (`LLM_REQUEST_TIMEOUT_SECS`,
    /// default 120).
    pub timeout_secs: Option<u64>,
    /// Opt out of router-injected prompt caching on OpenAI-compatible
    /// `/chat/completions` requests by adding
    /// `"prompt_cache_options": {"mode": "explicit"}` to the request body.
    /// Off by default.
    pub disable_prompt_caching: bool,
    /// Optional per-provider output token ceiling for summary calls.
    /// When `None`, summary calls use [`DEFAULT_SUMMARY_MAX_TOKENS`] (1500)
    /// or the scaled batch default.
    pub summary_max_tokens: Option<u32>,
    /// Serve only the projects that name this provider. It is left out of the
    /// server's default list, so no other project's calls ever reach it.
    pub projects_only: bool,
}

impl RuntimeLlmProvider {
    /// Get the authentication token (prefers OAuth, falls back to API key)
    pub fn auth_token(&self) -> Option<&str> {
        self.oauth_access_token
            .as_deref()
            .or(self.api_key.as_deref())
    }

    /// Check if provider has valid credentials.
    /// Ollama and openai_compat don't require authentication.
    pub fn has_credentials(&self) -> bool {
        self.provider_type == "ollama"
            || self.provider_type == "openai_compat"
            || self.api_key.is_some()
            || self.oauth_access_token.is_some()
    }
}

impl From<LlmProviderRow> for RuntimeLlmProvider {
    fn from(row: LlmProviderRow) -> Self {
        let config = row.config_json().unwrap_or(json!({}));

        // provider_type from config, falling back to name for backwards compatibility
        let provider_type = config
            .get("provider_type")
            .and_then(|t| t.as_str())
            .map(String::from)
            .unwrap_or_else(|| row.name.clone());

        Self {
            id: row.id,
            name: row.name.clone(),
            provider_type: provider_type.clone(),
            base_url: config
                .get("endpoint")
                .and_then(|e| e.as_str())
                .map(String::from)
                .unwrap_or_else(|| default_endpoint(&provider_type)),
            model: config
                .get("model")
                .and_then(|m| m.as_str())
                .map(String::from)
                .unwrap_or_else(|| default_model(&provider_type)),
            api_key: row.api_key,
            oauth_access_token: row.oauth_access_token,
            priority: row.priority,
            extra_headers: config
                .get("extra_headers")
                .and_then(|v| serde_json::from_value::<HashMap<String, String>>(v.clone()).ok()),
            send_project_header: config
                .get("send_project_header")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            timeout_secs: config
                .get("timeout_secs")
                .and_then(|v| v.as_u64())
                .filter(|&secs| secs > 0),
            disable_prompt_caching: config
                .get("disable_prompt_caching")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            summary_max_tokens: config
                .get("summary_max_tokens")
                .and_then(|v| v.as_u64())
                .filter(|&n| n > 0)
                .map(|n| n.min(u32::MAX as u64) as u32),
            projects_only: row.projects_only != 0,
        }
    }
}

/// Which providers may serve a call, and so whose account pays for it.
///
/// Health, breaker and probe state are kept per route, so an outage on one
/// project's provider never pauses projects that pay another one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LlmRoute {
    /// The server's own providers in priority order, falling back from one to
    /// the next. Providers marked `projects_only` are never part of it.
    ServerDefault,
    /// Exactly the provider the project names, by provider ID. When it is
    /// missing, disabled or failing the call fails: falling back would charge
    /// an account the project's owner didn't choose.
    Provider(String),
    /// The project's choice could not be read. Nothing is called, for the same
    /// reason: a guess could charge the wrong account.
    Unresolved,
}

impl LlmRoute {
    /// The provider ID a project names, `None` for the server default.
    pub fn from_provider_id(provider_id: Option<String>) -> Self {
        provider_id.map_or(Self::ServerDefault, Self::Provider)
    }

    fn serves(&self, provider: &RuntimeLlmProvider) -> bool {
        match self {
            Self::ServerDefault => !provider.projects_only,
            Self::Provider(id) => provider.id == *id,
            Self::Unresolved => false,
        }
    }

    /// Why no provider serves this route, in words for the project's members.
    fn no_provider_message(&self) -> &'static str {
        match self {
            Self::ServerDefault => "No LLM providers configured",
            Self::Provider(_) => "The LLM provider chosen for this project is missing or disabled",
            Self::Unresolved => "Could not read which LLM provider this project uses",
        }
    }
}

/// Get default endpoint for a provider
fn default_endpoint(name: &str) -> String {
    match name {
        "gemini" => "https://generativelanguage.googleapis.com/v1beta".to_string(),
        "anthropic" | "claudecode" => "https://api.anthropic.com/v1".to_string(),
        "openrouter" => "https://openrouter.ai/api/v1".to_string(),
        "openai" => "https://api.openai.com/v1".to_string(),
        "ollama" => "http://localhost:11434/v1".to_string(),
        "openai_compat" => "http://localhost:8080/v1".to_string(),
        _ => "https://api.openai.com/v1".to_string(),
    }
}

/// Get default model for a provider
fn default_model(name: &str) -> String {
    match name {
        "gemini" => "gemini-1.5-flash".to_string(),
        "anthropic" | "claudecode" => "claude-3-5-haiku-20241022".to_string(),
        "openrouter" => "meta-llama/llama-3-8b-instruct:free".to_string(),
        "openai" => "gpt-4o-mini".to_string(),
        // Empty means the model field is omitted from requests entirely:
        // gateways (e.g. an agent router) decide the model themselves.
        "openai_compat" => String::new(),
        _ => "gpt-4o-mini".to_string(),
    }
}

/// Key for per-provider state maps. Config-only providers have no id.
fn provider_key(provider: &RuntimeLlmProvider) -> &str {
    if provider.id.is_empty() {
        &provider.name
    } else {
        &provider.id
    }
}

/// Parse a Retry-After header: delta-seconds or an HTTP-date (RFC 7231).
fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();

    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }

    let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    let secs = (date.with_timezone(&Utc) - Utc::now()).num_seconds();
    Some(Duration::from_secs(secs.max(0) as u64))
}

/// Service for LLM operations with multi-provider fallback.
///
/// Tries the server's default providers in priority order, automatically
/// falling back on rate limits or failures. A project that names its own
/// provider uses that one alone (see [`LlmRoute`]). Providers are loaded from
/// the database.
#[derive(Clone)]
pub struct LlmService {
    inner: Arc<LlmServiceInner>,
}

/// Active rate-limit deferral details for `GET /projects/:id/health`.
/// Deferrals are held in memory only: restarting Fold or updating an LLM
/// provider through the API clears them immediately.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmDeferralInfo {
    pub provider: String,
    pub until: chrono::DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct RateLimitDeferral {
    until: Instant,
    until_utc: chrono::DateTime<Utc>,
    provider_name: String,
}

/// Breaker state for one [`LlmRoute`].
#[derive(Default)]
struct RouteHealth {
    /// Last error message from an LLM call
    last_error: RwLock<Option<String>>,
    /// Consecutive error count
    error_count: AtomicU32,
    /// Monotonic counter incremented only on a real completion success
    /// (never on a 1-token probe). Lets `IndexGuard` clear canary resume mode
    /// once a real call succeeds.
    real_success_seq: AtomicU64,
    /// When we last checked health
    last_health_check: RwLock<Option<Instant>>,
}

struct LlmServiceInner {
    db: Option<DbPool>,
    /// Every enabled provider, `projects_only` ones included; pick a route's
    /// own with [`LlmService::providers_on`].
    providers: RwLock<Vec<RuntimeLlmProvider>>,
    /// True when at least one enabled provider is loaded and every enabled
    /// provider matches [`crate::config::is_local_llm_provider`].
    all_providers_local: AtomicBool,
    client: Client,
    /// Default per-request HTTP timeout when a provider has no `timeout_secs`.
    default_timeout: Duration,
    /// Breaker state per route, created on first use. Bounded by the number
    /// of providers that projects have named.
    health: StdMutex<HashMap<LlmRoute, Arc<RouteHealth>>>,
    /// Providers deferred by an upstream 429 Retry-After, keyed by provider
    /// id (name when the id is empty), mapped to when they may be retried.
    /// In-memory only: cleared on restart or provider config refresh.
    rate_limit_deferrals: RwLock<HashMap<String, RateLimitDeferral>>,
    /// Keeps the independent token-usage retention task alive for this service.
    _token_usage_retention_shutdown: Option<watch::Sender<()>>,
}

/// Response from LLM API
#[derive(Debug, Deserialize)]
struct LlmResponse {
    choices: Option<Vec<Choice>>,
    candidates: Option<Vec<Candidate>>,     // Gemini format
    content: Option<Vec<AnthropicContent>>, // Anthropic format
    error: Option<LlmError>,
    /// Anthropic: "max_tokens" when the output hit the token ceiling
    stop_reason: Option<String>,
    #[serde(default, alias = "usageMetadata")]
    usage: Option<LlmUsage>,
}

#[derive(Debug, Deserialize)]
struct LlmUsage {
    #[serde(default, alias = "prompt_tokens", alias = "promptTokenCount")]
    input_tokens: Option<i64>,
    #[serde(default, alias = "completion_tokens", alias = "candidatesTokenCount")]
    output_tokens: Option<i64>,
    #[serde(default, alias = "totalTokenCount")]
    total_tokens: Option<i64>,
}

impl From<LlmUsage> for ReportedTokenUsage {
    fn from(value: LlmUsage) -> Self {
        Self {
            input_tokens: value.input_tokens,
            output_tokens: value.output_tokens,
            total_tokens: value.total_tokens,
        }
    }
}

#[derive(Debug)]
struct LlmProviderResponse {
    content: String,
    usage: ReportedTokenUsage,
    /// True when the provider stopped at `max_tokens` (`finish_reason == "length"`,
    /// `stop_reason == "max_tokens"`, or `finishReason == "MAX_TOKENS"`).
    truncated: bool,
}

#[derive(Debug)]
struct CompletionOutcome {
    content: String,
    truncated: bool,
}

#[derive(Debug, Clone, Copy)]
enum TokenLimit {
    /// Exact token ceiling for non-summary prompts.
    Fixed(u32),
    /// Summary prompt ceiling, scaled cleanly for both single summaries and
    /// multi-section batches using `provider.summary_max_tokens.unwrap_or(DEFAULT_SUMMARY_MAX_TOKENS)`:
    /// - Single-item (`sections == 1`, `!include_file_summary`): uses `single_limit`.
    /// - Batches (`sections > 1` or `include_file_summary`): scales proportionally
    ///   (`sections * (single_limit / 3) + headroom`, floored at `single_limit`
    ///   and capped at [`MAX_SUMMARY_RETRY_TOKENS`]).
    /// - On truncation retry (`multiplier == 2`): doubles the base ceiling,
    ///   capped at [`MAX_SUMMARY_RETRY_TOKENS`].
    Summary {
        sections: usize,
        include_file_summary: bool,
        multiplier: u32,
    },
}

impl TokenLimit {
    fn single(multiplier: u32) -> Self {
        Self::Summary {
            sections: 1,
            include_file_summary: false,
            multiplier,
        }
    }

    fn batch(sections: usize, include_file_summary: bool, multiplier: u32) -> Self {
        Self::Summary {
            sections: sections.max(1),
            include_file_summary,
            multiplier,
        }
    }

    fn for_provider(self, provider: &RuntimeLlmProvider) -> u32 {
        match self {
            Self::Fixed(n) => n,
            Self::Summary {
                sections,
                include_file_summary,
                multiplier,
            } => {
                let single_limit = provider
                    .summary_max_tokens
                    .unwrap_or(DEFAULT_SUMMARY_MAX_TOKENS)
                    .max(1);
                let base = if sections <= 1 && !include_file_summary {
                    single_limit
                } else {
                    let per_section = (single_limit / 3).max(1);
                    let headroom = if include_file_summary {
                        (single_limit / 2).max(1)
                    } else {
                        per_section
                    };
                    (sections as u32)
                        .saturating_mul(per_section)
                        .saturating_add(headroom)
                        .max(single_limit)
                        .min(MAX_SUMMARY_RETRY_TOKENS)
                        .max(single_limit)
                };
                if multiplier <= 1 {
                    base
                } else {
                    base.saturating_mul(multiplier)
                        .min(MAX_SUMMARY_RETRY_TOKENS)
                        .max(base)
                }
            }
        }
    }
}

enum BatchSummaryOutcome<T> {
    Parsed(T),
    /// Reply completed normally (`truncated == false`) but could not be parsed
    /// or was missing sections.
    Unparseable,
    /// Reply was cut off at the output token ceiling even after the one-shot
    /// retry with a higher limit and brevity instruction.
    Truncated,
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: Option<Message>,
    text: Option<String>,
    /// OpenAI: "length" when the output hit the token ceiling
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Message {
    content: String,
}

#[derive(Debug, Deserialize)]
struct Candidate {
    content: CandidateContent,
    /// Gemini: "MAX_TOKENS" when the output hit the token ceiling
    #[serde(rename = "finishReason")]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CandidateContent {
    parts: Vec<Part>,
}

#[derive(Debug, Deserialize)]
struct Part {
    text: String,
}

#[derive(Debug, Deserialize)]
struct AnthropicContent {
    #[serde(rename = "type")]
    #[allow(dead_code)]
    content_type: String,
    text: String,
}

#[derive(Debug, Deserialize)]
struct LlmError {
    message: String,
    #[serde(rename = "type")]
    #[allow(dead_code)]
    error_type: Option<String>,
    #[allow(dead_code)]
    code: Option<String>,
}

impl LlmService {
    fn compute_all_local(providers: &[RuntimeLlmProvider]) -> bool {
        !providers.is_empty()
            && providers
                .iter()
                .all(|p| crate::config::is_local_llm_provider(&p.provider_type, &p.base_url))
    }

    /// Create a new LLM service with database-backed providers.
    ///
    /// On first run, seeds providers from environment variables.
    pub async fn new(db: DbPool, config: &LlmConfig) -> Result<Self> {
        let default_timeout = Duration::from_secs(crate::config::config().llm_request_timeout_secs);
        Self::new_with_timeout(db, config, default_timeout).await
    }

    /// Create a new LLM service with an explicit default per-request timeout.
    pub async fn new_with_timeout(
        db: DbPool,
        config: &LlmConfig,
        default_timeout: Duration,
    ) -> Result<Self> {
        let client = Client::builder()
            // Per-request timeout is applied on each call so per-provider
            // `timeout_secs` overrides can exceed or shrink the default.
            // Identify Fold traffic to proxies and upstream providers.
            .user_agent(concat!("fold/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("Failed to create HTTP client");

        // Reconcile stored API keys with the environment on every startup —
        // seeding only runs on an empty table, so a rotated env secret never
        // reaches an existing row otherwise (issue #40). Credential only;
        // API-set enabled/priority/config are preserved.
        match reconcile_llm_provider_keys_from_env(&db, &config.providers).await {
            Ok(0) => {}
            Ok(n) => info!(
                reconciled = n,
                "LLM provider API keys updated from environment"
            ),
            Err(e) => warn!(error = %e, "Failed to reconcile LLM provider keys from env"),
        }

        // Try to load providers from database
        let db_providers = list_enabled_llm_providers(&db).await?;

        let providers: Vec<RuntimeLlmProvider> = if db_providers.is_empty() {
            // Seed from environment variables on first run
            if !config.providers.is_empty() {
                info!("Seeding LLM providers from environment variables");
                seed_llm_providers_from_env(&db, &config.providers).await?;
            }

            // Also check for Claude Code credentials
            let claudecode_service = ClaudeCodeService::new();
            if claudecode_service.is_available() {
                match claudecode_service.read_credentials() {
                    Ok(creds) => {
                        if let Some(token) = creds.access_token() {
                            info!(
                                subscription = ?creds.subscription_type(),
                                "Seeding Claude Code provider from local credentials"
                            );
                            if let Err(e) = seed_claudecode_provider_at_startup(
                                &db,
                                token,
                                creds.subscription_type(),
                            )
                            .await
                            {
                                warn!(error = %e, "Failed to seed Claude Code provider");
                            }
                        }
                    }
                    Err(e) => {
                        debug!(error = %e, "Could not read Claude Code credentials");
                    }
                }
            }

            let seeded = list_enabled_llm_providers(&db).await?;
            seeded.into_iter().map(RuntimeLlmProvider::from).collect()
        } else {
            // Check if claudecode provider exists but needs token refresh
            let has_claudecode = db_providers.iter().any(|p| p.name == "claudecode");
            if has_claudecode {
                let claudecode_service = ClaudeCodeService::new();
                if let Ok(creds) = claudecode_service.read_credentials() {
                    if let Some(token) = creds.access_token() {
                        // Refresh the token in case it was updated
                        let _ = seed_claudecode_provider_at_startup(
                            &db,
                            token,
                            creds.subscription_type(),
                        )
                        .await;
                    }
                }
            }

            db_providers
                .into_iter()
                .map(RuntimeLlmProvider::from)
                .collect()
        };

        info!(
            providers = ?providers.iter().map(|p| &p.name).collect::<Vec<_>>(),
            "LLM service initialized from database"
        );

        if let Err(error) = crate::db::purge_expired_project_token_usage(&db, Utc::now()).await {
            warn!(%error, "Failed to apply project token usage retention at startup");
        }
        let token_usage_retention_shutdown =
            crate::db::start_project_token_usage_retention_task(db.clone());

        let all_local = Self::compute_all_local(&providers);

        Ok(Self {
            inner: Arc::new(LlmServiceInner {
                db: Some(db),
                providers: RwLock::new(providers),
                all_providers_local: AtomicBool::new(all_local),
                client,
                default_timeout,
                health: StdMutex::default(),
                rate_limit_deferrals: RwLock::new(HashMap::new()),
                _token_usage_retention_shutdown: Some(token_usage_retention_shutdown),
            }),
        })
    }

    /// Create LLM service from config only (for backwards compatibility)
    pub fn from_config(config: &LlmConfig) -> Self {
        Self::from_config_with_timeout(
            config,
            Duration::from_secs(crate::config::DEFAULT_LLM_REQUEST_TIMEOUT_SECS),
        )
    }

    /// Create LLM service from config only with an explicit default timeout.
    pub fn from_config_with_timeout(config: &LlmConfig, default_timeout: Duration) -> Self {
        let client = Client::builder()
            // Per-request timeout is applied on each call so per-provider
            // `timeout_secs` overrides can exceed or shrink the default.
            // Identify Fold traffic to proxies and upstream providers.
            .user_agent(concat!("fold/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("Failed to create HTTP client");

        let providers: Vec<RuntimeLlmProvider> = config
            .providers
            .iter()
            .map(|p| RuntimeLlmProvider {
                id: String::new(),
                name: p.name.clone(),
                provider_type: p.provider_type.clone().unwrap_or_else(|| p.name.clone()),
                base_url: p.base_url.clone(),
                model: p.model.clone(),
                api_key: if p.api_key.is_empty() {
                    None
                } else {
                    Some(p.api_key.clone())
                },
                oauth_access_token: None,
                priority: p.priority as i32,
                extra_headers: p.extra_headers.clone(),
                send_project_header: false,
                timeout_secs: None,
                disable_prompt_caching: false,
                summary_max_tokens: None,
                projects_only: false,
            })
            .collect();

        let all_local = Self::compute_all_local(&providers);

        info!(
            providers = ?providers.iter().map(|p| &p.name).collect::<Vec<_>>(),
            "LLM service initialized from config"
        );

        Self {
            inner: Arc::new(LlmServiceInner {
                db: None, // Not used in config-only mode
                providers: RwLock::new(providers),
                all_providers_local: AtomicBool::new(all_local),
                client,
                default_timeout,
                health: StdMutex::default(),
                rate_limit_deferrals: RwLock::new(HashMap::new()),
                _token_usage_retention_shutdown: None,
            }),
        }
    }

    /// True when at least one enabled LLM provider is loaded and every enabled
    /// provider is local (see [`crate::config::is_local_llm_provider`]).
    pub fn all_providers_local(&self) -> bool {
        self.inner.all_providers_local.load(Ordering::Relaxed)
    }

    /// Reload providers from the database.
    pub async fn refresh_providers(&self) -> Result<()> {
        let Some(ref db) = self.inner.db else {
            // No database configured - config-only mode, nothing to refresh
            return Ok(());
        };

        // Held across the read, so of two refreshes the later one also read
        // later and an older list can't overwrite a newer one.
        let mut guard = self.inner.providers.write().await;
        let db_providers = list_enabled_llm_providers(db).await?;
        let providers: Vec<RuntimeLlmProvider> = db_providers
            .into_iter()
            .map(RuntimeLlmProvider::from)
            .collect();

        info!(
            providers = ?providers.iter().map(|p| &p.name).collect::<Vec<_>>(),
            "Refreshed LLM providers from database"
        );

        let all_local = Self::compute_all_local(&providers);
        *guard = providers;
        self.inner
            .all_providers_local
            .store(all_local, Ordering::Relaxed);
        drop(guard);

        // A config edit is human intervention: give every provider a fresh
        // chance rather than holding a stale day-scale Retry-After deferral.
        let mut deferrals = self.inner.rate_limit_deferrals.write().await;
        deferrals.clear();

        Ok(())
    }

    /// The route a project's calls take. Read from the project row on every
    /// call, so a changed choice applies to the next call and no cached copy
    /// can keep charging the previous account.
    ///
    /// Fails closed: a project that can't be read is [`LlmRoute::Unresolved`],
    /// never the server default.
    pub async fn route_for_project(&self, project_id: &str) -> LlmRoute {
        let Some(ref db) = self.inner.db else {
            // Config-only mode has no projects to read a choice from.
            return LlmRoute::ServerDefault;
        };
        match crate::db::get_project_llm_provider_id(db, project_id).await {
            Ok(provider_id) => LlmRoute::from_provider_id(provider_id),
            Err(error) => {
                warn!(%error, project_id, "Failed to read the project's LLM provider");
                LlmRoute::Unresolved
            }
        }
    }

    /// The enabled providers that may serve `route`, in priority order.
    async fn providers_on(&self, route: &LlmRoute) -> Vec<RuntimeLlmProvider> {
        self.inner
            .providers
            .read()
            .await
            .iter()
            .filter(|provider| route.serves(provider))
            .cloned()
            .collect()
    }

    fn health_on(&self, route: &LlmRoute) -> Arc<RouteHealth> {
        self.inner
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(route.clone())
            .or_default()
            .clone()
    }

    /// True when at least one enabled provider serves `route`.
    pub async fn has_providers_on(&self, route: &LlmRoute) -> bool {
        !self.providers_on(route).await.is_empty()
    }

    /// True when every provider serving `route` is local (see
    /// [`crate::config::is_local_llm_provider`]).
    pub async fn is_local_on(&self, route: &LlmRoute) -> bool {
        Self::compute_all_local(&self.providers_on(route).await)
    }

    /// Monotonic count of real completion successes on `route` (excludes
    /// 1-token probes).
    pub fn real_success_seq_on(&self, route: &LlmRoute) -> u64 {
        self.health_on(route)
            .real_success_seq
            .load(Ordering::Relaxed)
    }

    /// True while recent calls on `route` have all failed (breaker open),
    /// regardless of the optimism window. Mirrors the embedding service so the
    /// index guard can treat both dependencies the same way (issue #54).
    pub async fn is_in_error_state_on(&self, route: &LlmRoute) -> bool {
        self.has_providers_on(route).await
            && self.health_on(route).error_count.load(Ordering::Relaxed) >= ERROR_THRESHOLD
    }

    /// True when every credentialed provider on `route` is deferred by an
    /// upstream Retry-After, so no call can succeed (issue #38). False when no
    /// provider carries credentials at all: that is a configuration
    /// problem, not a deferral.
    pub async fn is_deferred_on(&self, route: &LlmRoute) -> bool {
        self.active_deferral_on(route).await.is_some()
    }

    /// When every credentialed provider on `route` is deferred by an upstream
    /// 429 Retry-After, return the provider whose deferral expires soonest and
    /// its UTC resume time. Returns `None` if any credentialed provider is
    /// usable or if no credentialed provider is configured.
    ///
    /// Deferrals belong to the provider, not the route: a rate limit counts
    /// for everyone paying with that account. They are in memory only and
    /// clear on server restart or on any LLM provider update via the admin API.
    pub async fn active_deferral_on(&self, route: &LlmRoute) -> Option<LlmDeferralInfo> {
        let providers = self.providers_on(route).await;
        let deferrals = self.inner.rate_limit_deferrals.read().await;
        let now = Instant::now();
        let mut earliest: Option<(Instant, LlmDeferralInfo)> = None;
        let mut has_credentialed = false;
        for provider in &providers {
            if !provider.has_credentials() {
                continue;
            }
            has_credentialed = true;
            let entry = deferrals.get(provider_key(provider))?;
            if entry.until.saturating_duration_since(now).as_secs() <= RETRY_AFTER_INLINE_MAX_SECS {
                return None;
            }
            let replace = earliest
                .as_ref()
                .is_none_or(|(best_until, _)| entry.until < *best_until);
            if replace {
                earliest = Some((
                    entry.until,
                    LlmDeferralInfo {
                        provider: entry.provider_name.clone(),
                        until: entry.until_utc,
                    },
                ));
            }
        }
        if has_credentialed {
            earliest.map(|(_, info)| info)
        } else {
            None
        }
    }

    /// Issue one tiny completion to test the health of `route`'s providers.
    ///
    /// Asymmetric by design, exactly like the embedding probe (issue #54):
    /// a SUCCESS clears the breaker through the normal success path, a
    /// FAILURE records nothing — no `record_error`, no `last_error`, no
    /// breaker arming, no Retry-After deferral. A health check must not
    /// make the health it reports on any worse. One request per
    /// credentialed, non-deferred provider, first success wins, no
    /// retries. Never call it on a hot path.
    pub async fn probe_on(&self, route: &LlmRoute) -> bool {
        let providers = self.providers_on(route).await;
        for provider in providers.iter().filter(|p| p.has_credentials()) {
            if let Some(remaining) = self.deferral_remaining(provider).await {
                if remaining.as_secs() > RETRY_AFTER_INLINE_MAX_SECS {
                    continue;
                }
            }
            if self
                .call_provider(provider, None, PROBE_PROMPT, 1)
                .await
                .is_ok()
            {
                self.clear_error(route).await;
                return true;
            }
        }
        false
    }

    /// Check if the server's default providers are available. For work on a
    /// project ask [`Self::is_available_for_project`] instead: the project may
    /// use a provider of its own.
    pub async fn is_available(&self) -> bool {
        self.is_available_on(&LlmRoute::ServerDefault).await
    }

    /// Check if the provider this project uses is available.
    pub async fn is_available_for_project(&self, project_id: &str) -> bool {
        let route = self.route_for_project(project_id).await;
        self.is_available_on(&route).await
    }

    /// Returns false if no provider serves `route` OR it is in error state.
    /// Rate-limits health checks to avoid costs (max once per 60s).
    pub async fn is_available_on(&self, route: &LlmRoute) -> bool {
        if !self.has_providers_on(route).await {
            return false;
        }

        // When every credentialed provider is deferred by an upstream
        // Retry-After, no call can succeed: report unavailable so the
        // indexer and job worker defer LLM work instead of queueing
        // requests that are doomed to 429 (issue #38).
        if self.is_deferred_on(route).await {
            return false;
        }

        // Check if we're in error state
        let health = self.health_on(route);
        let error_count = health.error_count.load(Ordering::Relaxed);
        if error_count >= ERROR_THRESHOLD {
            // Check if enough time has passed for a health check
            let last_check = health.last_health_check.read().await;
            if let Some(last) = *last_check {
                if last.elapsed().as_secs() < HEALTH_CHECK_INTERVAL_SECS {
                    // Too soon to re-check, still unavailable
                    return false;
                }
            }
            // Don't reset here - let the next successful call reset it
        }

        true
    }

    /// Get the server default's error info for the status endpoint
    pub async fn get_error_info(&self) -> Option<(String, u32)> {
        let health = self.health_on(&LlmRoute::ServerDefault);
        let error = health.last_error.read().await;
        if let Some(ref msg) = *error {
            let count = health.error_count.load(Ordering::Relaxed);
            Some((msg.clone(), count))
        } else {
            None
        }
    }

    /// Record an error from an LLM call on `route`
    async fn record_error(&self, route: &LlmRoute, error: &str) {
        let health = self.health_on(route);
        *health.last_error.write().await = Some(error.to_string());
        health.error_count.fetch_add(1, Ordering::Relaxed);
        *health.last_health_check.write().await = Some(Instant::now());
    }

    /// Clear `route`'s error state after a successful call
    async fn clear_error(&self, route: &LlmRoute) {
        let health = self.health_on(route);
        *health.last_error.write().await = None;
        health.error_count.store(0, Ordering::Relaxed);
    }

    /// How long the provider's Retry-After deferral still has to run.
    async fn deferral_remaining(&self, provider: &RuntimeLlmProvider) -> Option<Duration> {
        let deferrals = self.inner.rate_limit_deferrals.read().await;
        let entry = deferrals.get(provider_key(provider))?;
        entry.until.checked_duration_since(Instant::now())
    }

    /// Defer a provider for the upstream's advertised Retry-After, capped at
    /// [`RETRY_AFTER_CAP_SECS`] (30 minutes).
    async fn defer_provider(&self, provider: &RuntimeLlmProvider, retry_after: Duration) {
        let capped = retry_after.min(Duration::from_secs(RETRY_AFTER_CAP_SECS));
        let until = Instant::now() + capped;
        let until_utc = Utc::now()
            + chrono::Duration::from_std(capped)
                .unwrap_or_else(|_| chrono::Duration::seconds(RETRY_AFTER_CAP_SECS as i64));
        let mut deferrals = self.inner.rate_limit_deferrals.write().await;
        deferrals.insert(
            provider_key(provider).to_string(),
            RateLimitDeferral {
                until,
                until_utc,
                provider_name: provider.name.clone(),
            },
        );
        if capped.as_secs() > RETRY_AFTER_INLINE_MAX_SECS {
            warn!(
                provider = %provider.name,
                retry_after_secs = retry_after.as_secs(),
                deferred_secs = capped.as_secs(),
                until = %until_utc.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                "Provider rate-limited with long Retry-After; deferring instead of retrying"
            );
        }
    }

    /// Forget a provider's deferral (successful call, or config change).
    async fn clear_deferral(&self, provider: &RuntimeLlmProvider) {
        let mut deferrals = self.inner.rate_limit_deferrals.write().await;
        deferrals.remove(provider_key(provider));
    }

    /// Get provider names in priority order
    pub async fn providers(&self) -> Vec<String> {
        let guard = self.inner.providers.read().await;
        guard.iter().map(|p| p.name.clone()).collect()
    }

    /// Complete a prompt that belongs to no project, on the server's default
    /// providers. Anything done for a project must name it, or the wrong
    /// account may pay: use [`Self::complete_for_project`].
    pub async fn complete(&self, prompt: &str, max_tokens: u32) -> Result<String> {
        self.complete_with_project(
            None,
            None,
            ProjectTokenUsageOperation::Other,
            prompt,
            TokenLimit::Fixed(max_tokens),
        )
        .await
        .map(|o| o.content)
    }

    /// Complete a prompt on the provider this project uses, and attribute the
    /// successful call to its canonical project ID.
    pub async fn complete_for_project(
        &self,
        project_id: &str,
        prompt: &str,
        max_tokens: u32,
    ) -> Result<String> {
        if project_id.trim().is_empty() {
            return Err(Error::InvalidInput(
                "A canonical project ID is required for token accounting".to_string(),
            ));
        }
        self.complete_with_project(
            Some(project_id),
            None,
            ProjectTokenUsageOperation::Other,
            prompt,
            TokenLimit::Fixed(max_tokens),
        )
        .await
        .map(|o| o.content)
    }

    /// Complete an indexing prompt and add its usage to the durable job total.
    pub async fn complete_for_indexing_job(
        &self,
        project_id: &str,
        job_id: &str,
        prompt: &str,
        max_tokens: u32,
    ) -> Result<String> {
        if project_id.trim().is_empty() || job_id.trim().is_empty() {
            return Err(Error::InvalidInput(
                "Canonical project and job IDs are required for indexing token accounting"
                    .to_string(),
            ));
        }
        self.complete_with_project(
            Some(project_id),
            Some(job_id),
            ProjectTokenUsageOperation::Indexing,
            prompt,
            TokenLimit::Fixed(max_tokens),
        )
        .await
        .map(|o| o.content)
    }

    async fn complete_summary_for_indexing_job(
        &self,
        project_id: &str,
        job_id: &str,
        prompt: &str,
        limit: TokenLimit,
    ) -> Result<CompletionOutcome> {
        if project_id.trim().is_empty() || job_id.trim().is_empty() {
            return Err(Error::InvalidInput(
                "Canonical project and job IDs are required for indexing token accounting"
                    .to_string(),
            ));
        }
        self.complete_with_project(
            Some(project_id),
            Some(job_id),
            ProjectTokenUsageOperation::Indexing,
            prompt,
            limit,
        )
        .await
    }

    /// The one place a completion picks its providers. A project's calls go to
    /// the provider it names and to no other; without one, and for calls that
    /// belong to no project, the server's default providers are tried in order.
    async fn complete_with_project(
        &self,
        project_id: Option<&str>,
        job_id: Option<&str>,
        operation: ProjectTokenUsageOperation,
        prompt: &str,
        max_tokens: TokenLimit,
    ) -> Result<CompletionOutcome> {
        let route = match project_id {
            Some(project_id) => self.route_for_project(project_id).await,
            None => LlmRoute::ServerDefault,
        };
        let providers = self.providers_on(&route).await;

        if providers.is_empty() {
            return Err(Error::LlmUnavailable(
                route.no_provider_message().to_string(),
            ));
        }

        let mut last_error: Option<Error> = None;
        let mut tried_any = false;
        let mut saw_deterministic_error = false;

        for provider in &providers {
            if !provider.has_credentials() {
                debug!(provider = %provider.name, "Skipping provider without credentials");
                continue;
            }
            tried_any = true;

            let call_start = Instant::now();
            let effective_max_tokens = max_tokens.for_provider(provider);
            match self
                .try_provider(provider, project_id, prompt, effective_max_tokens)
                .await
            {
                Ok(response) => {
                    debug!(
                        provider = %provider.name,
                        model = %provider.model,
                        latency_ms = call_start.elapsed().as_millis() as u64,
                        prompt_chars = prompt.len(),
                        response_chars = response.content.len(),
                        max_tokens = effective_max_tokens,
                        truncated = response.truncated,
                        "LLM completion succeeded"
                    );
                    let usage = normalize_token_usage(
                        estimate_tokens(prompt),
                        estimate_tokens(&response.content),
                        response.usage,
                    );
                    let provider_id = (!provider.id.is_empty()).then_some(provider.id.as_str());
                    // The provider's running totals count every call it paid
                    // for, including the ones that belong to no project.
                    if let (Some(provider_id), Some(db)) = (provider_id, self.inner.db.as_ref()) {
                        if let Err(error) =
                            record_llm_provider_usage(db, provider_id, usage.total_tokens).await
                        {
                            warn!(%error, provider = %provider.name, "Failed to record LLM provider usage");
                        }
                    }
                    if let (Some(project_id), Some(db)) = (project_id, self.inner.db.as_ref()) {
                        if let Err(error) = crate::db::record_project_token_usage(
                            db,
                            NewProjectTokenUsage {
                                project_id,
                                kind: ProjectTokenUsageKind::Llm,
                                operation,
                                job_id,
                                llm_provider_id: provider_id,
                                input_tokens: usage.input_tokens,
                                output_tokens: usage.output_tokens,
                                total_tokens: usage.total_tokens,
                                estimated: usage.estimated,
                                recorded_at: Utc::now(),
                            },
                        )
                        .await
                        {
                            warn!(%error, project_id, "Failed to record project LLM token usage");
                        }
                    }
                    // Clear error state on success and record a real completion.
                    self.health_on(&route)
                        .real_success_seq
                        .fetch_add(1, Ordering::Relaxed);
                    let outcome = CompletionOutcome {
                        content: response.content,
                        truncated: response.truncated,
                    };
                    self.clear_error(&route).await;
                    return Ok(outcome);
                }
                Err(e) => {
                    if !Self::is_provider_unavailable_error(&e) {
                        saw_deterministic_error = true;
                    }
                    warn!(
                        provider = %provider.name,
                        error = %e,
                        "Provider failed, trying next"
                    );
                    last_error = Some(e);
                }
            }
        }

        // Record error when all providers fail
        let error_msg = match &last_error {
            Some(Error::Llm(msg) | Error::LlmUnavailable(msg)) => msg.clone(),
            Some(other) => other.to_string(),
            None if !tried_any => "No credentialed LLM providers available".to_string(),
            None => "All providers failed".to_string(),
        };
        self.record_error(&route, &error_msg).await;

        if !tried_any || !saw_deterministic_error {
            return Err(Error::LlmUnavailable(error_msg));
        }

        Err(last_error.unwrap_or_else(|| Error::Llm("All providers failed".to_string())))
    }

    /// Try a specific provider with retries.
    ///
    /// A connection-level transport failure (issue #50) is retried within
    /// TRANSPORT_ATTEMPTS with the plain backoff, judged before the
    /// provider-answer classes so it never touches the 429 deferral path.
    /// The attempt counter is shared across classes, so a mixed run of
    /// failures never exceeds the larger budget.
    ///
    /// A 429 whose Retry-After exceeds the inline threshold defers the
    /// provider (capped at 24h) and returns immediately so fallback moves
    /// on; the internal backoff schedule never overrides that signal.
    async fn try_provider(
        &self,
        provider: &RuntimeLlmProvider,
        project_id: Option<&str>,
        prompt: &str,
        max_tokens: u32,
    ) -> Result<LlmProviderResponse> {
        // Honour a deferral left by an earlier call before sending anything.
        if let Some(remaining) = self.deferral_remaining(provider).await {
            if remaining.as_secs() > RETRY_AFTER_INLINE_MAX_SECS {
                return Err(Error::Llm(format!(
                    "Provider {} deferred by upstream Retry-After for {}s more",
                    provider.name,
                    remaining.as_secs()
                )));
            }
            sleep(remaining).await;
        }

        let mut delay = Duration::from_millis(RETRY_DELAY_MS);
        let mut attempt: u32 = 0;

        loop {
            match self
                .call_provider(provider, project_id, prompt, max_tokens)
                .await
            {
                Ok(response) => {
                    self.clear_deferral(provider).await;
                    return Ok(response);
                }
                Err(e) => {
                    attempt += 1;
                    // Issue #50: a connection-level failure (the request never
                    // reached a model) gets its own small budget. Without it a
                    // single reset or a momentarily busy gateway failed the
                    // file on the spot and left a recall gap until the next
                    // pass. Judged first, so it never reaches the 429 path.
                    if Self::is_transport_error(&e) {
                        if attempt >= TRANSPORT_ATTEMPTS {
                            warn!(
                                provider = %provider.name,
                                attempts = attempt,
                                error = %e,
                                "Provider unreachable after transport retries"
                            );
                            return Err(e);
                        }
                        debug!(
                            provider = %provider.name,
                            attempt,
                            delay_ms = delay.as_millis(),
                            "Retrying after transport error"
                        );
                        sleep(delay).await;
                        delay *= 2;
                        continue;
                    }
                    if !Self::is_retryable(&e) || attempt >= MAX_RETRIES {
                        return Err(e);
                    }
                    // A 429 with Retry-After has just recorded a deferral:
                    // that schedule wins over the internal one.
                    if let Some(remaining) = self.deferral_remaining(provider).await {
                        if remaining.as_secs() > RETRY_AFTER_INLINE_MAX_SECS {
                            return Err(e);
                        }
                        debug!(
                            provider = %provider.name,
                            attempt,
                            delay_ms = remaining.as_millis(),
                            "Retrying after upstream Retry-After"
                        );
                        sleep(remaining).await;
                        continue;
                    }
                    debug!(
                        provider = %provider.name,
                        attempt,
                        delay_ms = delay.as_millis(),
                        "Retrying after error"
                    );
                    sleep(delay).await;
                    delay *= 2;
                }
            }
        }
    }

    /// True when a provider failure means the LLM dependency cannot serve
    /// requests (auth/model unavailable 401/403, missing endpoint/model 404,
    /// timeout 408, rate limit/deferral 429, server 5xx, transport outage, or
    /// missing credentials), as opposed to a deterministic per-input rejection
    /// (400/413/422) or an unusable 200 response.
    fn is_provider_unavailable_error(error: &Error) -> bool {
        if matches!(error, Error::RateLimitExceeded | Error::LlmUnavailable(_)) {
            return true;
        }
        if Self::is_transport_error(error) {
            return true;
        }
        match error {
            Error::Llm(msg) => {
                msg.contains("deferred by upstream Retry-After")
                    || msg.starts_with("No credentials for provider ")
                    || msg.starts_with("Provider returned 401")
                    || msg.starts_with("Provider returned 403")
                    || msg.starts_with("Provider returned 404")
                    || msg.starts_with("Provider returned 408")
                    || msg.starts_with("Provider returned 429")
                    || msg.starts_with("Provider returned 5")
                    // Gemini reports bad or expired API keys as HTTP 400 rather
                    // than 401/403.
                    || (msg.starts_with("Provider returned 400")
                        && (msg.contains("API_KEY_INVALID")
                            || msg.contains("API key not valid")
                            || msg.contains("API key expired")))
            }
            _ => false,
        }
    }

    /// A failure at the transport level (issue #50): the request could not
    /// be sent, or the response body could not be read. Only the two
    /// messages call_provider writes at those sites match; an HTTP status
    /// from the provider, a rate limit and a deferral are all something
    /// else and keep their own handling.
    fn is_transport_error(error: &Error) -> bool {
        matches!(error, Error::Llm(msg)
            if msg.starts_with(SEND_FAILED_PREFIX) || msg.starts_with(READ_FAILED_PREFIX))
    }

    /// Check if an error is retryable
    fn is_retryable(error: &Error) -> bool {
        let msg = error.to_string();
        matches!(error, Error::RateLimitExceeded)
            || msg.contains("rate limit")
            || msg.contains("429")
            || msg.contains("503")
            || msg.contains("timeout")
            // Any provider 5xx (500/502/504...): transient server-side
            // failures. Observed in production as intermittent 500
            // "internal error" from the passthrough proxy under load —
            // without retry each one permanently failed its file for the
            // whole indexing pass (7,603 errors in one reindex).
            || msg.contains("Provider returned 5")
    }

    /// Make the actual API call to a provider.
    async fn call_provider(
        &self,
        provider: &RuntimeLlmProvider,
        project_id: Option<&str>,
        prompt: &str,
        max_tokens: u32,
    ) -> Result<LlmProviderResponse> {
        let auth_token = provider.auth_token();

        // Providers that require auth must have a token
        if !provider.has_credentials() && auth_token.is_none() {
            return Err(Error::Llm(format!(
                "No credentials for provider {}",
                provider.name
            )));
        }

        debug!(
            provider = %provider.name,
            provider_type = %provider.provider_type,
            model = %provider.model,
            "Calling LLM provider"
        );

        let (url, body) = match provider.provider_type.as_str() {
            "gemini" => self.build_gemini_request(provider, prompt, max_tokens),
            "anthropic" | "claudecode" => {
                self.build_anthropic_request(provider, prompt, max_tokens)
            }
            _ => self.build_openai_request(provider, prompt, max_tokens),
        };

        let timeout = provider
            .timeout_secs
            .filter(|&secs| secs > 0)
            .map(Duration::from_secs)
            .unwrap_or(self.inner.default_timeout);

        let mut request = self
            .inner
            .client
            .post(&url)
            .timeout(timeout)
            .header("Content-Type", "application/json");

        // Add authentication header based on provider type
        request = match provider.provider_type.as_str() {
            "anthropic" => {
                let token = auth_token.unwrap();
                // Check if using OAuth token (requires beta header)
                if provider.oauth_access_token.is_some() {
                    request
                        .header("Authorization", format!("Bearer {}", token))
                        .header("anthropic-version", "2023-06-01")
                        .header(
                            "anthropic-beta",
                            "oauth-2025-04-20, claude-code-20250219, interleaved-thinking-2025-05-14",
                        )
                } else {
                    request
                        .header("x-api-key", token)
                        .header("anthropic-version", "2023-06-01")
                }
            }
            "claudecode" => {
                let token = auth_token.unwrap();
                // Claude Code always uses OAuth tokens from ~/.claude
                request
                    .header("Authorization", format!("Bearer {}", token))
                    .header("anthropic-version", "2023-06-01")
                    .header(
                        "anthropic-beta",
                        "oauth-2025-04-20, claude-code-20250219, interleaved-thinking-2025-05-14",
                    )
            }
            "gemini" => {
                if let Some(token) = auth_token {
                    request.header("x-goog-api-key", token)
                } else {
                    request
                }
            }
            _ => {
                // Add Bearer token if available, skip for no-auth providers
                if let Some(token) = auth_token {
                    request.header("Authorization", format!("Bearer {}", token))
                } else {
                    request
                }
            }
        };

        // Merge extra headers from provider config (e.g. gateway routing headers).
        // Authorization and Content-Type must not be overridden.
        if let Some(ref headers) = provider.extra_headers {
            for (key, value) in headers {
                let lower = key.to_lowercase();
                if lower == "authorization" || lower == "content-type" || lower == "x-goog-api-key"
                {
                    continue;
                }
                // The project header is the call's own; a static entry can't name another project.
                if provider.send_project_header && lower == PROJECT_HEADER.to_lowercase() {
                    continue;
                }
                request = request.header(key.as_str(), value.as_str());
            }
        }

        if provider.send_project_header {
            if let Some(project_id) = project_id.map(str::trim).filter(|id| !id.is_empty()) {
                request = request.header(PROJECT_HEADER, project_id);
            }
        }

        let response = request
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::Llm(format!("{SEND_FAILED_PREFIX}{}", e.without_url())))?;

        let status = response.status();
        let retry_after = parse_retry_after(response.headers());

        // Guard against enormous responses that could OOM the process.
        // LLM responses should never exceed a few KB; 10 MB is generous.
        const MAX_RESPONSE_BYTES: u64 = 10 * 1024 * 1024;
        if let Some(len) = response.content_length() {
            if len > MAX_RESPONSE_BYTES {
                return Err(Error::Llm(format!(
                    "Response too large ({} bytes, limit {})",
                    len, MAX_RESPONSE_BYTES
                )));
            }
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| Error::Llm(format!("{READ_FAILED_PREFIX}{}", e.without_url())))?;
        if bytes.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(Error::Llm(format!(
                "Response body too large ({} bytes, limit {})",
                bytes.len(),
                MAX_RESPONSE_BYTES
            )));
        }
        let text = String::from_utf8(bytes.to_vec())
            .map_err(|e| Error::Llm(format!("Response is not valid UTF-8: {}", e)))?;

        if status.as_u16() == 429 {
            if let Some(retry_after) = retry_after {
                if !retry_after.is_zero() {
                    self.defer_provider(provider, retry_after).await;
                }
            }
            return Err(Error::RateLimitExceeded);
        }

        if !status.is_success() {
            return Err(Error::Llm(format!(
                "Provider returned {}: {}",
                status, text
            )));
        }

        self.parse_response(&provider.name, &text)
    }

    /// Build request for Gemini API
    fn build_gemini_request(
        &self,
        provider: &RuntimeLlmProvider,
        prompt: &str,
        max_tokens: u32,
    ) -> (String, Value) {
        let url = format!(
            "{}/models/{}:generateContent",
            provider.base_url.trim_end_matches('/'),
            provider.model
        );

        let body = json!({
            "contents": [{
                "parts": [{"text": prompt}]
            }],
            "generationConfig": {
                "maxOutputTokens": max_tokens,
                "temperature": 0.3
            }
        });

        (url, body)
    }

    /// Build request for OpenAI-compatible APIs (OpenAI, OpenRouter)
    fn build_openai_request(
        &self,
        provider: &RuntimeLlmProvider,
        prompt: &str,
        max_tokens: u32,
    ) -> (String, Value) {
        let url = format!("{}/chat/completions", provider.base_url);

        let mut body = json!({
            "messages": [
                {"role": "user", "content": prompt}
            ],
            "max_tokens": max_tokens,
            "temperature": 0.3
        });

        // A blank model means the gateway decides: the field is omitted so
        // nothing downstream mistakes a placeholder for a model choice.
        if !provider.model.is_empty() {
            body["model"] = json!(provider.model);
        }

        // Add OpenRouter-specific headers
        if provider.name == "openrouter" {
            body["http_referer"] = json!("https://fold.dev");
            body["x_title"] = json!("Fold Memory System");
        }

        // Opt out of router-injected prompt caching when explicitly configured
        // on this provider (off by default; harmless for routers that strip it).
        if provider.disable_prompt_caching {
            body["prompt_cache_options"] = json!({"mode": "explicit"});
        }

        (url, body)
    }

    /// Build request for Anthropic Claude API
    fn build_anthropic_request(
        &self,
        provider: &RuntimeLlmProvider,
        prompt: &str,
        max_tokens: u32,
    ) -> (String, Value) {
        let url = format!("{}/messages", provider.base_url);

        let body = json!({
            "model": provider.model,
            "messages": [
                {"role": "user", "content": prompt}
            ],
            "max_tokens": max_tokens,
            "temperature": 0.3
        });

        (url, body)
    }

    /// Parse response from different API formats
    fn parse_response(&self, provider: &str, text: &str) -> Result<LlmProviderResponse> {
        let response: LlmResponse = serde_json::from_str(text)
            .map_err(|e| Error::Llm(format!("Failed to parse response: {}", e)))?;

        if let Some(error) = response.error {
            return Err(Error::Llm(error.message));
        }

        let usage = response.usage.map(Into::into).unwrap_or_default();

        // Truncation is silent otherwise: a JSON-returning prompt cut off by
        // max_tokens produces unparseable output and an empty-summary fallback
        // downstream, with no signal as to why. Surface it loudly here.
        let warn_truncated = |reason: &str| {
            warn!(
                provider,
                finish_reason = reason,
                "LLM output truncated by max_tokens; downstream JSON parsing may fail"
            );
        };

        // Try Anthropic format first
        if let Some(content) = response.content {
            if let Some(content_block) = content.first() {
                let truncated = response.stop_reason.as_deref() == Some("max_tokens");
                if truncated {
                    warn_truncated("max_tokens");
                }
                return Ok(LlmProviderResponse {
                    content: content_block.text.clone(),
                    usage,
                    truncated,
                });
            }
        }

        // Try Gemini format
        if let Some(candidates) = response.candidates {
            if let Some(candidate) = candidates.first() {
                if let Some(part) = candidate.content.parts.first() {
                    let truncated = candidate.finish_reason.as_deref() == Some("MAX_TOKENS");
                    if truncated {
                        warn_truncated("MAX_TOKENS");
                    }
                    return Ok(LlmProviderResponse {
                        content: part.text.clone(),
                        usage,
                        truncated,
                    });
                }
            }
        }

        // Try OpenAI format
        if let Some(choices) = response.choices {
            if let Some(choice) = choices.first() {
                let truncated = choice.finish_reason.as_deref() == Some("length");
                if truncated {
                    warn_truncated("length");
                }
                if let Some(message) = &choice.message {
                    return Ok(LlmProviderResponse {
                        content: message.content.clone(),
                        usage,
                        truncated,
                    });
                }
                if let Some(text) = &choice.text {
                    return Ok(LlmProviderResponse {
                        content: text.clone(),
                        usage,
                        truncated,
                    });
                }
            }
        }

        Err(Error::Llm(format!("No content in {} response", provider)))
    }

    /// Extract JSON from LLM response text
    fn extract_json(&self, text: &str) -> Option<Value> {
        // Try to find JSON in code blocks
        if let Some(start) = text.find("```json") {
            let start = start + 7;
            if let Some(end) = text[start..].find("```") {
                if let Ok(json) = serde_json::from_str(&text[start..start + end]) {
                    return Some(json);
                }
            }
        }

        // Try to find JSON in generic code blocks
        if let Some(start) = text.find("```") {
            let start = start + 3;
            // Skip language identifier if present
            let start = text[start..]
                .find('\n')
                .map(|i| start + i + 1)
                .unwrap_or(start);
            if let Some(end) = text[start..].find("```") {
                if let Ok(json) = serde_json::from_str(&text[start..start + end]) {
                    return Some(json);
                }
            }
        }

        // Try raw JSON: object or array, whichever starts first (an array of
        // objects must be matched as an array, not its first element).
        let obj_start = text.find('{');
        let arr_start = text.find('[');
        let candidates: Vec<(usize, char, char)> = match (obj_start, arr_start) {
            (Some(o), Some(a)) if a < o => vec![(a, '[', ']'), (o, '{', '}')],
            (Some(o), Some(a)) => vec![(o, '{', '}'), (a, '[', ']')],
            (Some(o), None) => vec![(o, '{', '}')],
            (None, Some(a)) => vec![(a, '[', ']')],
            (None, None) => vec![],
        };
        for (start, open, close) in candidates {
            let mut depth = 0;
            let mut end = start;
            for (i, c) in text[start..].char_indices() {
                if c == open {
                    depth += 1;
                } else if c == close {
                    depth -= 1;
                    if depth == 0 {
                        end = start + i + 1;
                        break;
                    }
                }
            }
            if end > start {
                if let Ok(json) = serde_json::from_str(&text[start..end]) {
                    return Some(json);
                }
            }
        }

        None
    }

    /// Summarize a file and extract detailed metadata.
    /// Works with any file type: source code, documentation, configuration, data, etc.
    pub async fn summarize_code(
        &self,
        content: &str,
        path: &str,
        language: &str,
    ) -> Result<CodeSummary> {
        let prompt = format!(
            r#"Summarise this file. Be brief, specific. Only describe what's present, never what's missing.

File: {path}
Type: {language}

```
{content}
```

Return JSON:
- "title": What this file contains or does (max 80 chars)
- "summary": 1-3 sentences describing the content. State what it says/does. Keep the specifics a reader would search for: exact figures, dates, identifiers, URLs, names and short quoted phrases that appear in the file, verbatim; a summary that drops them sends the reader back to the source for every fact.
- "keywords": Key terms or identifiers from the file (max 10), empty array if none
- "tags": Relevant categories (max 5), empty array if none obvious - never use vague tags like "unclear" or "insufficient-information"
- "created_date": Earliest date found (YYYY-MM-DD) or null

ONLY valid JSON."#,
            path = path,
            language = if language.is_empty() {
                "unknown"
            } else {
                language
            },
            content = &content[..floor_char_boundary(content, content.len().min(4000))]
        );

        let outcome = self
            .complete_with_project(
                None,
                None,
                ProjectTokenUsageOperation::Other,
                &prompt,
                TokenLimit::single(1),
            )
            .await?;

        let json = match self
            .extract_json(&outcome.content)
            .filter(|v| v.is_object())
        {
            Some(v) => v,
            None if outcome.truncated => {
                warn!(
                    file = %path,
                    "File summary cut off at max_tokens; retrying once with a higher limit and brevity instruction"
                );
                let retry_prompt = format!("{prompt}{TRUNCATION_RETRY_INSTRUCTION}");
                let retry = self
                    .complete_with_project(
                        None,
                        None,
                        ProjectTokenUsageOperation::Other,
                        &retry_prompt,
                        TokenLimit::single(2),
                    )
                    .await?;
                self.extract_json(&retry.content)
                    .filter(|v| v.is_object())
                    .unwrap_or_else(|| json!({}))
            }
            None => json!({}),
        };

        Ok(CodeSummary {
            title: json["title"].as_str().unwrap_or("").to_string(),
            summary: json["summary"].as_str().unwrap_or("").to_string(),
            keywords: json["keywords"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
            tags: json["tags"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
            language: if language.is_empty() {
                None
            } else {
                Some(language.to_string())
            },
            created_date: json["created_date"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from),
        })
    }

    /// Summarise a single chunk of a large file.
    ///
    /// Returns (title, summary) for the chunk. Used in the large-file indexing
    /// path where each chunk is summarised individually before building an
    /// overall file summary.
    pub async fn summarize_chunk(
        &self,
        project_id: &str,
        job_id: &str,
        chunk_content: &str,
        chunk_index: usize,
        total_chunks: usize,
        file_path: &str,
    ) -> Result<(String, String)> {
        let truncated =
            &chunk_content[..floor_char_boundary(chunk_content, chunk_content.len().min(16000))];

        let prompt = format!(
            r#"Summarise this section of a larger file for a search index.

File: {file_path}
Section {chunk_index} of {total_chunks}

```
{content}
```

Return JSON:
- "title": A short title for this section (max 80 chars)
- "summary": 2-5 sentences covering the section's overall purpose and responsibilities. Summarise the whole section at a high level; do not narrate the code step by step. Keep the specifics a reader would search for: exact figures, dates, identifiers, URLs, names and short quoted phrases that appear in the section, verbatim; a summary that drops them sends the reader back to the source for every fact.

ONLY valid JSON."#,
            file_path = file_path,
            chunk_index = chunk_index + 1,
            total_chunks = total_chunks,
            content = truncated,
        );

        let outcome = self
            .complete_summary_for_indexing_job(
                project_id,
                job_id,
                &prompt,
                TokenLimit::single(1),
            )
            .await?;
        let json = match self
            .extract_json(&outcome.content)
            .filter(|v| v.is_object())
        {
            Some(v) => v,
            None if outcome.truncated => {
                warn!(
                    file = %file_path,
                    chunk_index = chunk_index + 1,
                    "Chunk summary cut off at max_tokens; retrying once with a higher limit and brevity instruction"
                );
                let retry_prompt = format!("{prompt}{TRUNCATION_RETRY_INSTRUCTION}");
                let retry = self
                    .complete_summary_for_indexing_job(
                        project_id,
                        job_id,
                        &retry_prompt,
                        TokenLimit::single(2),
                    )
                    .await?;
                self.extract_json(&retry.content)
                    .filter(|v| v.is_object())
                    .unwrap_or_else(|| json!({}))
            }
            None => json!({}),
        };

        let title = json["title"]
            .as_str()
            .unwrap_or("Untitled section")
            .to_string();
        let summary = json["summary"].as_str().unwrap_or("").to_string();

        Ok((title, summary))
    }

    /// Summarise several chunks of the same file in one LLM call.
    ///
    /// Sections are numbered 1..n in the prompt and the model returns a JSON
    /// array with matching ids. One call per batch instead of one per chunk
    /// cuts round-trips roughly by the batch size — the dominant indexing
    /// cost on serialised providers.
    ///
    /// When a batch reply is malformed or incomplete (the model got
    /// confused), the batch is resent as two halves, recursively, bottoming
    /// out at single-chunk calls — so one bad reply never fails a file and
    /// costs at most a few extra round-trips.
    pub fn summarize_chunks_batch<'a>(
        &'a self,
        project_id: &'a str,
        job_id: &'a str,
        chunk_contents: &'a [&'a str],
        first_index: usize,
        total_chunks: usize,
        file_path: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<Vec<(String, String)>>> {
        Box::pin(async move {
            if chunk_contents.is_empty() {
                return Ok(Vec::new());
            }
            if chunk_contents.len() == 1 {
                let pair = self
                    .summarize_chunk(
                        project_id,
                        job_id,
                        chunk_contents[0],
                        first_index,
                        total_chunks,
                        file_path,
                    )
                    .await?;
                return Ok(vec![pair]);
            }

            // Provider errors propagate (they already went through retry).
            // Truncation is retried once inside try_summarize_batch and never
            // split into ever-smaller batches.
            match self
                .try_summarize_batch(
                    project_id,
                    job_id,
                    chunk_contents,
                    first_index,
                    total_chunks,
                    file_path,
                )
                .await?
            {
                BatchSummaryOutcome::Parsed(parsed) => return Ok(parsed),
                BatchSummaryOutcome::Truncated => {
                    return Err(Error::Llm(format!(
                        "Batch summary for {} ({} sections) was cut off at the output token limit even after retry",
                        file_path,
                        chunk_contents.len()
                    )));
                }
                BatchSummaryOutcome::Unparseable => {}
            }

            // Model confusion: resend in smaller batches.
            let mid = chunk_contents.len() / 2;
            warn!(
                file = %file_path,
                sections = chunk_contents.len(),
                "CHUNK_FAIL: batch reply unusable, resending as two smaller batches"
            );
            let mut left = self
                .summarize_chunks_batch(
                    project_id,
                    job_id,
                    &chunk_contents[..mid],
                    first_index,
                    total_chunks,
                    file_path,
                )
                .await?;
            let right = self
                .summarize_chunks_batch(
                    project_id,
                    job_id,
                    &chunk_contents[mid..],
                    first_index + mid,
                    total_chunks,
                    file_path,
                )
                .await?;
            left.extend(right);
            Ok(left)
        })
    }

    /// Summarise a whole file — every section plus the file-level summary —
    /// in a single LLM call. Used when all chunks fit in one batch, which
    /// removes the separate summarize_large_file round-trip (most files).
    ///
    /// `Ok(None)` = reply unusable; the caller falls back to the separate
    /// batch + file-summary calls.
    pub async fn try_summarize_file_single_batch(
        &self,
        project_id: &str,
        job_id: &str,
        chunk_contents: &[&str],
        file_path: &str,
        language: &str,
        total_size: usize,
    ) -> Result<Option<(Vec<(String, String)>, CodeSummary)>> {
        let mut sections = String::new();
        for (i, content) in chunk_contents.iter().enumerate() {
            let truncated = &content[..floor_char_boundary(content, content.len().min(16000))];
            sections.push_str(&format!(
                "### Section {}\n```\n{}\n```\n\n",
                i + 1,
                truncated
            ));
        }

        let prompt = format!(
            r#"Summarise each numbered section of this file for a search index, then the file as a whole.

File: {file_path}
Type: {language}
Size: {total_size} bytes, {n} sections (the entire file is shown)

{sections}Return ONLY valid JSON in this shape:
{{
  "sections": [
    {{"id": 1, "title": "short title (max 80 chars)", "summary": "2-5 sentences covering the section's overall purpose and responsibilities. High level; do not narrate the code step by step. Keep the specifics a reader would search for: exact figures, dates, identifiers, URLs, names and short quoted phrases that appear in the section, verbatim; a summary that drops them sends the reader back to the source for every fact."}}
  ],
  "file": {{
    "title": "what this file contains or is about (max 80 chars)",
    "summary": "2-3 sentences describing the overall content",
    "keywords": ["key terms and topics (max 15)"],
    "tags": ["relevant categories (max 5)"],
    "created_date": "earliest date found or null"
  }}
}}
One sections object per section, in order."#,
            file_path = file_path,
            language = if language.is_empty() {
                "text"
            } else {
                language
            },
            total_size = total_size,
            n = chunk_contents.len(),
            sections = sections,
        );

        // Scale ceiling with section count (from provider.summary_max_tokens or default 1500).
        let outcome = self
            .complete_summary_for_indexing_job(
                project_id,
                job_id,
                &prompt,
                TokenLimit::batch(chunk_contents.len(), true, 1),
            )
            .await?;

        let parse_combined = |text: &str| -> Option<(Vec<(String, String)>, CodeSummary)> {
            let json = self.extract_json(text).filter(|v| v.is_object())?;
            let items = json["sections"].as_array()?;
            let mut out: Vec<Option<(String, String)>> = vec![None; chunk_contents.len()];
            for (pos, item) in items.iter().enumerate() {
                let idx = item["id"]
                    .as_u64()
                    .map(|id| id as usize)
                    .filter(|id| (1..=chunk_contents.len()).contains(id))
                    .map(|id| id - 1)
                    .unwrap_or(pos);
                if idx < out.len() && out[idx].is_none() {
                    let title = item["title"]
                        .as_str()
                        .unwrap_or("Untitled section")
                        .to_string();
                    let summary = item["summary"].as_str().unwrap_or("").to_string();
                    out[idx] = Some((title, summary));
                }
            }
            if !out.iter().all(|o| o.is_some()) {
                return None;
            }
            let file_obj = &json["file"];
            let summary = file_obj["summary"].as_str().unwrap_or("").to_string();
            if summary.trim().is_empty() {
                return None;
            }
            let code_summary = CodeSummary {
                title: file_obj["title"].as_str().unwrap_or("").to_string(),
                summary,
                keywords: file_obj["keywords"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
                tags: file_obj["tags"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
                language: if language.is_empty() {
                    None
                } else {
                    Some(language.to_string())
                },
                created_date: file_obj["created_date"]
                    .as_str()
                    .filter(|s| !s.is_empty() && *s != "null")
                    .map(String::from),
            };
            Some((out.into_iter().flatten().collect(), code_summary))
        };

        if let Some(result) = parse_combined(&outcome.content) {
            debug!(
                file = %file_path,
                sections = chunk_contents.len(),
                "Combined file and section summaries in one call"
            );
            return Ok(Some(result));
        }

        if outcome.truncated {
            warn!(
                file = %file_path,
                sections = chunk_contents.len(),
                "Combined file summary cut off at max_tokens; retrying once with a higher limit and brevity instruction"
            );
            let retry_prompt = format!("{prompt}{TRUNCATION_RETRY_INSTRUCTION}");
            let retry = self
                .complete_summary_for_indexing_job(
                    project_id,
                    job_id,
                    &retry_prompt,
                    TokenLimit::batch(chunk_contents.len(), true, 2),
                )
                .await?;
            if let Some(result) = parse_combined(&retry.content) {
                return Ok(Some(result));
            }
            if !retry.truncated {
                warn!(
                    file = %file_path,
                    "CHUNK_FAIL: combined file summary retry was not truncated but remained unusable"
                );
                return Ok(None);
            }
            return Err(Error::Llm(format!(
                "Combined summary for {} was cut off at the output token limit even after retry",
                file_path
            )));
        }

        warn!(file = %file_path, "CHUNK_FAIL: combined file summary reply unusable");
        Ok(None)
    }

    /// One attempt at a batched summary (plus a single retry with a higher
    /// limit and brevity instruction if cut off at `max_tokens`).
    async fn try_summarize_batch(
        &self,
        project_id: &str,
        job_id: &str,
        chunk_contents: &[&str],
        first_index: usize,
        total_chunks: usize,
        file_path: &str,
    ) -> Result<BatchSummaryOutcome<Vec<(String, String)>>> {
        // Per-section truncation matches summarize_chunk's input cap.
        let mut sections = String::new();
        for (i, content) in chunk_contents.iter().enumerate() {
            let truncated = &content[..floor_char_boundary(content, content.len().min(16000))];
            sections.push_str(&format!(
                "### Section {}\n```\n{}\n```\n\n",
                i + 1,
                truncated
            ));
        }

        let prompt = format!(
            r#"Summarise each numbered section of this file for a search index.

File: {file_path}
This batch covers sections {from}-{to} of {total} (numbered 1-{n} below).

{sections}Return a JSON array with exactly one object per section, in order:
[
  {{"id": 1, "title": "short title (max 80 chars)", "summary": "2-5 sentences covering the section's overall purpose and responsibilities. High level; do not narrate the code step by step. Keep the specifics a reader would search for: exact figures, dates, identifiers, URLs, names and short quoted phrases that appear in the section, verbatim; a summary that drops them sends the reader back to the source for every fact."}},
  ...
]

ONLY valid JSON."#,
            file_path = file_path,
            from = first_index + 1,
            to = first_index + chunk_contents.len(),
            total = total_chunks,
            n = chunk_contents.len(),
            sections = sections,
        );

        let outcome = self
            .complete_summary_for_indexing_job(
                project_id,
                job_id,
                &prompt,
                TokenLimit::batch(chunk_contents.len(), false, 1),
            )
            .await?;

        let parse_batch = |text: &str| -> Option<Vec<(String, String)>> {
            let parsed = self.extract_json(text).filter(|v| v.is_array())?;
            let items = parsed.as_array()?;
            let mut out: Vec<Option<(String, String)>> = vec![None; chunk_contents.len()];
            for (pos, item) in items.iter().enumerate() {
                let idx = item["id"]
                    .as_u64()
                    .map(|id| id as usize)
                    .filter(|id| (1..=chunk_contents.len()).contains(id))
                    .map(|id| id - 1)
                    .unwrap_or(pos);
                if idx < out.len() && out[idx].is_none() {
                    let title = item["title"]
                        .as_str()
                        .unwrap_or("Untitled section")
                        .to_string();
                    let summary = item["summary"].as_str().unwrap_or("").to_string();
                    out[idx] = Some((title, summary));
                }
            }
            if out.iter().all(|o| o.is_some()) {
                Some(out.into_iter().flatten().collect())
            } else {
                None
            }
        };

        if let Some(parsed) = parse_batch(&outcome.content) {
            debug!(
                file = %file_path,
                sections = chunk_contents.len(),
                "Batch summarised sections"
            );
            return Ok(BatchSummaryOutcome::Parsed(parsed));
        }

        if outcome.truncated {
            warn!(
                file = %file_path,
                sections = chunk_contents.len(),
                "Batch summary cut off at max_tokens; retrying once with a higher limit and brevity instruction"
            );
            let retry_prompt = format!("{prompt}{TRUNCATION_RETRY_INSTRUCTION}");
            let retry = self
                .complete_summary_for_indexing_job(
                    project_id,
                    job_id,
                    &retry_prompt,
                    TokenLimit::batch(chunk_contents.len(), false, 2),
                )
                .await?;
            if let Some(parsed) = parse_batch(&retry.content) {
                return Ok(BatchSummaryOutcome::Parsed(parsed));
            }
            if !retry.truncated {
                warn!(
                    file = %file_path,
                    expected = chunk_contents.len(),
                    "CHUNK_FAIL: batch summary retry was not truncated but remained unusable"
                );
                return Ok(BatchSummaryOutcome::Unparseable);
            }
            return Ok(BatchSummaryOutcome::Truncated);
        }

        warn!(
            file = %file_path,
            expected = chunk_contents.len(),
            "CHUNK_FAIL: batch summary response unusable"
        );
        Ok(BatchSummaryOutcome::Unparseable)
    }

    /// Produce an overall file summary from per-chunk summaries.
    ///
    /// Used for large files where the raw content is too big for a single LLM
    /// call. Instead, we pass the chunk titles and summaries and ask the LLM
    /// to synthesise an overall summary.
    pub async fn summarize_large_file(
        &self,
        project_id: &str,
        job_id: &str,
        path: &str,
        language: &str,
        chunk_summaries: &[(String, String)], // (title, summary) per chunk
        total_size: usize,
        section_count: usize,
    ) -> Result<CodeSummary> {
        // Build a compact outline from the chunk summaries
        let outline: String = chunk_summaries
            .iter()
            .enumerate()
            .map(|(i, (title, summary))| format!("{}. {}: {}", i + 1, title, summary))
            .collect::<Vec<_>>()
            .join("\n");

        // Truncate the outline if it gets too long
        let outline_truncated = &outline[..floor_char_boundary(&outline, outline.len().min(6000))];

        let prompt = format!(
            r#"Summarise this document based on its section outlines. Be brief, specific. Only describe what's present.

File: {path}
Type: {language}
Size: {total_size} bytes, {section_count} sections

Section outline:
{outline}

Return JSON:
- "title": What this document contains or is about (max 80 chars)
- "summary": 2-3 sentences describing the overall content
- "keywords": Key terms and topics from across the document (max 15)
- "tags": Relevant categories (max 5)
- "created_date": Earliest date found or null

ONLY valid JSON."#,
            path = path,
            language = if language.is_empty() {
                "text"
            } else {
                language
            },
            total_size = total_size,
            section_count = section_count,
            outline = outline_truncated,
        );

        let outcome = self
            .complete_summary_for_indexing_job(
                project_id,
                job_id,
                &prompt,
                TokenLimit::single(1),
            )
            .await?;
        let json = match self
            .extract_json(&outcome.content)
            .filter(|v| v.is_object())
        {
            Some(v) => v,
            None if outcome.truncated => {
                warn!(
                    file = %path,
                    "Large-file summary cut off at max_tokens; retrying once with a higher limit and brevity instruction"
                );
                let retry_prompt = format!("{prompt}{TRUNCATION_RETRY_INSTRUCTION}");
                let retry = self
                    .complete_summary_for_indexing_job(
                        project_id,
                        job_id,
                        &retry_prompt,
                        TokenLimit::single(2),
                    )
                    .await?;
                self.extract_json(&retry.content)
                    .filter(|v| v.is_object())
                    .unwrap_or_else(|| json!({}))
            }
            None => json!({}),
        };

        Ok(CodeSummary {
            title: json["title"].as_str().unwrap_or("").to_string(),
            summary: json["summary"].as_str().unwrap_or("").to_string(),
            keywords: json["keywords"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
            tags: json["tags"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
            language: if language.is_empty() {
                None
            } else {
                Some(language.to_string())
            },
            created_date: json["created_date"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(String::from),
        })
    }

    /// Summarize a git commit with detailed analysis.
    pub async fn summarize_commit(&self, commit: &CommitInfo) -> Result<String> {
        let files_summary = commit
            .files
            .iter()
            .take(30)
            .map(|f| format!("  - {} ({})", f.path, f.status))
            .collect::<Vec<_>>()
            .join("\n");

        let prompt = format!(
            r#"Provide a comprehensive technical summary of this git commit for a development team.

Commit: {sha}
Author: {author}
Message: {message}

Statistics: +{insertions} lines, -{deletions} lines
Files changed: {file_count}

Detailed file changes:
{files}

Generate a detailed summary with the following sections:

## Overview
Brief description of what this commit accomplishes (2-3 sentences).

## Changes Made
Detailed breakdown of specific changes:
- List key modifications by file or functional area
- Include technical details about what was added, removed, or modified
- Note any important algorithmic or architectural changes

## Impact Analysis
- Which parts of the system are affected?
- Are there any breaking changes or API modifications?
- What functionality is newly enabled or deprecated?

## Context
- Why were these changes made? (based on commit message and file patterns)
- Any notable patterns in the changes?
- Relationship to broader features or refactoring efforts

Provide detailed, technical analysis suitable for code review and project history. Use plain text without markdown formatting."#,
            sha = &commit.sha[..7.min(commit.sha.len())],
            author = commit.author.as_deref().unwrap_or("unknown"),
            message = commit.message,
            insertions = commit.insertions,
            deletions = commit.deletions,
            file_count = commit.files.len(),
            files = files_summary
        );

        self.complete(&prompt, 800).await
    }

    /// Summarize a development session from notes.
    pub async fn summarize_session(&self, notes: &str) -> Result<String> {
        let prompt = format!(
            r#"Summarize this development session based on the notes recorded during the session.

## Session Notes
{notes}

## Instructions
Create a concise summary that captures:
1. What was accomplished during the session
2. Key decisions made
3. Problems encountered and solutions found
4. Next steps or remaining work

Write in past tense, 2-3 paragraphs. Be specific about technical details."#,
            notes = notes
        );

        self.complete(&prompt, 400).await
    }

    /// Summarize a PR file diff for impact analysis.
    ///
    /// Used for hybrid diff indexing - only called on top impactful files.
    pub async fn summarize_pr_diff(
        &self,
        project_id: &str,
        pr_title: &str,
        file_path: &str,
        status: &str,
        additions: i32,
        deletions: i32,
        patch: Option<&str>,
    ) -> Result<String> {
        self.summarize_pr_diff_with_indexing_job(
            project_id, None, pr_title, file_path, status, additions, deletions, patch,
        )
        .await
    }

    /// Summarize a PR file diff while attributing token usage to a background job.
    #[allow(clippy::too_many_arguments)]
    pub async fn summarize_pr_diff_for_indexing_job(
        &self,
        project_id: &str,
        job_id: &str,
        pr_title: &str,
        file_path: &str,
        status: &str,
        additions: i32,
        deletions: i32,
        patch: Option<&str>,
    ) -> Result<String> {
        self.summarize_pr_diff_with_indexing_job(
            project_id,
            Some(job_id),
            pr_title,
            file_path,
            status,
            additions,
            deletions,
            patch,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn summarize_pr_diff_with_indexing_job(
        &self,
        project_id: &str,
        indexing_job_id: Option<&str>,
        pr_title: &str,
        file_path: &str,
        status: &str,
        additions: i32,
        deletions: i32,
        patch: Option<&str>,
    ) -> Result<String> {
        let patch_preview = patch
            .map(|p| p.chars().take(2000).collect::<String>())
            .unwrap_or_else(|| "(patch not available)".to_string());

        let prompt = format!(
            r#"Analyze this file change from a pull request.

PR: {pr_title}
File: {file_path}
Status: {status}
Changes: +{additions} -{deletions} lines

Diff:
```
{patch}
```

Provide a concise technical analysis (3-5 sentences):
1. What was changed in this file?
2. Why might this change have been made? (infer from context)
3. What areas of the codebase might be affected?

Focus on actionable insights for developers reviewing or searching this change later."#,
            pr_title = pr_title,
            file_path = file_path,
            status = status,
            additions = additions,
            deletions = deletions,
            patch = patch_preview
        );

        match indexing_job_id {
            Some(job_id) => {
                self.complete_for_indexing_job(project_id, job_id, &prompt, 300)
                    .await
            }
            None => self.complete_for_project(project_id, &prompt, 300).await,
        }
    }

    /// Suggest links between a memory and candidate memories.
    pub async fn suggest_links(
        &self,
        memory: &Memory,
        candidates: &[Memory],
    ) -> Result<Vec<SuggestedLink>> {
        self.suggest_links_with_indexing_job(memory, candidates, None)
            .await
    }

    /// Suggest links while adding the completion usage to an indexing job.
    pub async fn suggest_links_for_indexing_job(
        &self,
        memory: &Memory,
        candidates: &[Memory],
        job_id: &str,
    ) -> Result<Vec<SuggestedLink>> {
        self.suggest_links_with_indexing_job(memory, candidates, Some(job_id))
            .await
    }

    async fn suggest_links_with_indexing_job(
        &self,
        memory: &Memory,
        candidates: &[Memory],
        indexing_job_id: Option<&str>,
    ) -> Result<Vec<SuggestedLink>> {
        if candidates.is_empty() {
            return Ok(Vec::new());
        }

        let candidates_text = candidates
            .iter()
            .take(10)
            .enumerate()
            .map(|(i, m)| {
                format!(
                    "{}. [{}] {}: {}",
                    i,
                    m.id,
                    m.title.as_deref().unwrap_or("Untitled"),
                    m.content
                        .as_deref()
                        .unwrap_or("")
                        .chars()
                        .take(200)
                        .collect::<String>()
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");

        let prompt = format!(
            r#"Analyze relationships between a source memory and candidate memories.

Source Memory:
ID: {source_id}
Type: {source_type}
Title: {source_title}
Content: {source_content}

Candidate Memories:
{candidates}

For each related candidate, suggest a link with:
- "target_id": The candidate's ID
- "link_type": One of "references", "implements", "extends", "relates_to", "depends_on", "deprecates"
- "confidence": 0.0-1.0 how confident the relationship exists
- "reason": Brief explanation of the relationship

Respond with a JSON array of suggested links. Only include links with confidence > 0.75.
Example: [{{"target_id": "abc123", "link_type": "references", "confidence": 0.8, "reason": "Both discuss user authentication"}}]"#,
            source_id = memory.id,
            source_type = memory.memory_type,
            source_title = memory.title.as_deref().unwrap_or("Untitled"),
            source_content = memory
                .content
                .as_deref()
                .unwrap_or("")
                .chars()
                .take(500)
                .collect::<String>(),
            candidates = candidates_text
        );

        let response = match indexing_job_id {
            Some(job_id) => {
                self.complete_for_indexing_job(&memory.project_id, job_id, &prompt, 800)
                    .await?
            }
            None => {
                self.complete_for_project(&memory.project_id, &prompt, 800)
                    .await?
            }
        };

        let json = self.extract_json(&response);

        let links = json
            .and_then(|v| {
                v.as_array().map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            Some(SuggestedLink {
                                source_id: memory.id.clone(),
                                target_id: item["target_id"].as_str()?.to_string(),
                                link_type: item["link_type"]
                                    .as_str()
                                    .unwrap_or("relates_to")
                                    .to_string(),
                                confidence: item["confidence"].as_f64().unwrap_or(0.5) as f32,
                                reason: item["reason"].as_str().unwrap_or("").to_string(),
                            })
                        })
                        .filter(|link| link.confidence > 0.75)
                        .collect()
                })
            })
            .unwrap_or_default();

        Ok(links)
    }

    /// Generate metadata for a memory.
    pub async fn generate_metadata(
        &self,
        content: &str,
        memory_type: &str,
    ) -> Result<GeneratedMetadata> {
        let prompt = format!(
            r#"Analyze this content and generate metadata for a knowledge base.

Content type: {memory_type}
Content: {content}

Generate a JSON object with:
- "title": A short descriptive title (max 100 chars)
- "keywords": Array of 3-7 key terms/concepts
- "tags": Array of 2-4 broad category tags
- "context": A one-sentence description of the broader context

Respond with ONLY a valid JSON object, no markdown or explanation."#,
            memory_type = memory_type,
            content = &content[..floor_char_boundary(content, content.len().min(2000))]
        );

        let response = self.complete(&prompt, 500).await?;

        let json = self.extract_json(&response).unwrap_or_else(|| json!({}));

        Ok(GeneratedMetadata {
            title: json["title"].as_str().unwrap_or("").to_string(),
            keywords: json["keywords"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
            tags: json["tags"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
            context: json["context"].as_str().unwrap_or("").to_string(),
        })
    }
}

/// Metadata generated by LLM
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneratedMetadata {
    pub title: String,
    pub keywords: Vec<String>,
    pub tags: Vec<String>,
    pub context: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LlmConfig;
    use axum::{routing::post, Json, Router};

    #[test]
    fn test_extract_json() {
        let service = LlmService::from_config(&LlmConfig { providers: vec![] });

        // Test JSON in code block
        let text = r#"Here's the result:
```json
{"title": "Test", "value": 42}
```"#;
        let json = service.extract_json(text);
        assert!(json.is_some());
        assert_eq!(json.unwrap()["title"], "Test");

        // Test raw JSON
        let text = r#"The result is {"title": "Raw", "count": 5} and more text"#;
        let json = service.extract_json(text);
        assert!(json.is_some());
        assert_eq!(json.unwrap()["title"], "Raw");
    }

    #[test]
    fn test_default_endpoints() {
        assert_eq!(
            default_endpoint("gemini"),
            "https://generativelanguage.googleapis.com/v1beta"
        );
        assert_eq!(
            default_endpoint("anthropic"),
            "https://api.anthropic.com/v1"
        );
        assert_eq!(default_endpoint("openai"), "https://api.openai.com/v1");
    }

    #[test]
    fn test_default_models() {
        assert_eq!(default_model("gemini"), "gemini-1.5-flash");
        assert_eq!(default_model("anthropic"), "claude-3-5-haiku-20241022");
        assert_eq!(default_model("openai"), "gpt-4o-mini");
    }

    #[test]
    fn parses_reported_usage_from_supported_response_shapes() {
        let service = LlmService::from_config(&LlmConfig { providers: vec![] });
        let cases = [
            (
                r#"{
                    "choices": [{"message": {"content": "openai"}}],
                    "usage": {"prompt_tokens": 11, "completion_tokens": 3, "total_tokens": 14}
                }"#,
                "openai",
                ReportedTokenUsage {
                    input_tokens: Some(11),
                    output_tokens: Some(3),
                    total_tokens: Some(14),
                },
            ),
            (
                r#"{
                    "content": [{"type": "text", "text": "anthropic"}],
                    "usage": {"input_tokens": 12, "output_tokens": 4}
                }"#,
                "anthropic",
                ReportedTokenUsage {
                    input_tokens: Some(12),
                    output_tokens: Some(4),
                    total_tokens: None,
                },
            ),
            (
                r#"{
                    "candidates": [{"content": {"parts": [{"text": "gemini"}]}}],
                    "usageMetadata": {
                        "promptTokenCount": 13,
                        "candidatesTokenCount": 5,
                        "totalTokenCount": 18
                    }
                }"#,
                "gemini",
                ReportedTokenUsage {
                    input_tokens: Some(13),
                    output_tokens: Some(5),
                    total_tokens: Some(18),
                },
            ),
        ];

        for (json, expected_content, expected_usage) in cases {
            let parsed = service.parse_response("test", json).unwrap();
            assert_eq!(parsed.content, expected_content);
            assert_eq!(parsed.usage, expected_usage);
        }
    }

    #[tokio::test]
    async fn scoped_completion_requires_a_project_id_before_work_starts() {
        let service = LlmService::from_config(&LlmConfig { providers: vec![] });
        let error = service
            .complete_for_project("", "must not be sent", 10)
            .await
            .unwrap_err();

        assert!(matches!(error, Error::InvalidInput(_)));
    }

    #[tokio::test]
    async fn scoped_completion_records_once_and_unscoped_completion_does_not() {
        let db = crate::db::init_pool(":memory:").await.unwrap();
        crate::db::migrate(&db).await.unwrap();
        sqlx::query(
            "INSERT INTO projects (id, slug, name, provider, root_path) VALUES ('project-a', 'project-a', 'Project A', 'local', '/tmp/project-a')",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO jobs (id, type, status, project_id) VALUES ('job-a', 'reindex_repo', 'running', 'project-a')",
        )
        .execute(&db)
        .await
        .unwrap();

        let app = Router::new().route(
            "/chat/completions",
            post(|| async {
                Json(json!({
                    "choices": [{"message": {"content": "done"}}],
                    "usage": {
                        "prompt_tokens": 11,
                        "completion_tokens": 3,
                        "total_tokens": 14
                    }
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let service = LlmService {
            inner: Arc::new(LlmServiceInner {
                db: Some(db.clone()),
                providers: RwLock::new(vec![RuntimeLlmProvider {
                    id: String::new(),
                    name: "test".to_string(),
                    provider_type: "openai_compat".to_string(),
                    base_url: format!("http://{address}"),
                    model: "test".to_string(),
                    api_key: None,
                    oauth_access_token: None,
                    priority: 1,
                    extra_headers: None,
                    send_project_header: false,
                    timeout_secs: None,
                    disable_prompt_caching: false,
                    summary_max_tokens: None,
                    projects_only: false,
                }]),
                all_providers_local: AtomicBool::new(true),
                client: Client::new(),
                default_timeout: Duration::from_secs(
                    crate::config::DEFAULT_LLM_REQUEST_TIMEOUT_SECS,
                ),
                health: StdMutex::default(),
                rate_limit_deferrals: RwLock::new(HashMap::new()),
                _token_usage_retention_shutdown: None,
            }),
        };

        assert_eq!(
            service
                .complete_for_project("project-a", "scoped", 20)
                .await
                .unwrap(),
            "done"
        );
        assert_eq!(
            service
                .complete_for_indexing_job("project-a", "job-a", "indexing", 20)
                .await
                .unwrap(),
            "done"
        );
        assert_eq!(service.complete("global", 20).await.unwrap(), "done");

        let now = Utc::now();
        let usage = crate::db::get_project_token_usage_daily(
            &db,
            "project-a",
            now - chrono::Duration::minutes(1),
            now + chrono::Duration::minutes(1),
        )
        .await
        .unwrap();
        assert_eq!(usage.totals.requests, 2);
        assert_eq!(usage.totals.input_tokens, 22);
        assert_eq!(usage.totals.output_tokens, 6);
        assert_eq!(usage.totals.total_tokens, 28);
        assert_eq!(usage.totals.indexing_tokens, 14);
        assert_eq!(usage.totals.other_tokens, 14);
        assert_eq!(usage.totals.estimated_requests, 0);

        let job_usage = crate::db::get_job_token_usage(&db, "project-a", "job-a")
            .await
            .unwrap();
        assert_eq!(job_usage.totals.total_tokens, 14);
        assert_eq!(job_usage.accuracy, crate::db::TokenUsageAccuracy::Measured);

        server.abort();
    }

    /// Serve completions and keep the project header of every request.
    async fn serve_recording_project_header() -> (
        std::net::SocketAddr,
        Arc<std::sync::Mutex<Vec<Vec<String>>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let seen: Arc<std::sync::Mutex<Vec<Vec<String>>>> = Arc::default();
        let recorder = seen.clone();
        let app = Router::new().route(
            "/chat/completions",
            post(move |headers: axum::http::HeaderMap| {
                let recorder = recorder.clone();
                async move {
                    let values = headers
                        .get_all(PROJECT_HEADER)
                        .iter()
                        .map(|v| v.to_str().unwrap().to_string())
                        .collect();
                    recorder.lock().unwrap().push(values);
                    Json(json!({"choices": [{"message": {"content": "done"}}]}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (address, seen, server)
    }

    async fn set_project_header_options(
        service: &LlmService,
        send_project_header: bool,
        extra_headers: Option<HashMap<String, String>>,
    ) {
        let mut providers = service.inner.providers.write().await;
        providers[0].send_project_header = send_project_header;
        providers[0].extra_headers = extra_headers;
    }

    #[tokio::test]
    async fn project_header_names_the_project_only_for_providers_that_opt_in() {
        let (address, seen, server) = serve_recording_project_header().await;
        let service = service_for(address);

        // Off by default: no project ID leaves Fold.
        service
            .complete_for_project("project-a", "scoped", 10)
            .await
            .unwrap();

        set_project_header_options(&service, true, None).await;
        service
            .complete_for_project("project-a", "scoped", 10)
            .await
            .unwrap();
        service
            .complete_for_indexing_job("project-b", "job-b", "indexing", 10)
            .await
            .unwrap();
        // A call for no project carries no header.
        service.complete("global", 10).await.unwrap();

        // A static header of the same name never replaces or joins the call's own.
        let mut extra = HashMap::new();
        extra.insert("x-fold-project".to_string(), "someone-else".to_string());
        set_project_header_options(&service, true, Some(extra)).await;
        service
            .complete_for_project("project-a", "scoped", 10)
            .await
            .unwrap();

        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                Vec::<String>::new(),
                vec!["project-a".to_string()],
                vec!["project-b".to_string()],
                Vec::new(),
                vec!["project-a".to_string()],
            ]
        );
        server.abort();
    }

    #[test]
    fn send_project_header_is_read_from_the_provider_config() {
        let row = |config: &str| LlmProviderRow {
            id: "p".to_string(),
            name: "gateway".to_string(),
            enabled: 1,
            priority: 1,
            auth_type: "api_key".to_string(),
            api_key: None,
            oauth_client_id: None,
            oauth_client_secret: None,
            oauth_access_token: None,
            oauth_refresh_token: None,
            oauth_token_expires_at: None,
            oauth_scopes: None,
            config: config.to_string(),
            projects_only: 0,
            request_count: 0,
            token_count: 0,
            error_count: 0,
            last_error: None,
            last_error_at: None,
            created_at: String::new(),
            updated_at: String::new(),
            last_used_at: None,
        };
        assert!(
            !RuntimeLlmProvider::from(row(r#"{"provider_type":"openai_compat"}"#))
                .send_project_header
        );
        assert!(
            RuntimeLlmProvider::from(row(r#"{"send_project_header":true}"#)).send_project_header
        );
        assert!(
            !RuntimeLlmProvider::from(row(r#"{"send_project_header":"yes"}"#)).send_project_header
        );
    }

    #[test]
    fn timeout_secs_is_parsed_from_provider_config_and_ignores_non_positive() {
        let row = |config: &str| LlmProviderRow {
            id: "prov-1".to_string(),
            name: "local".to_string(),
            enabled: 1,
            priority: 1,
            auth_type: "api_key".to_string(),
            api_key: None,
            oauth_client_id: None,
            oauth_client_secret: None,
            oauth_access_token: None,
            oauth_refresh_token: None,
            oauth_token_expires_at: None,
            oauth_scopes: None,
            config: config.to_string(),
            projects_only: 0,
            request_count: 0,
            token_count: 0,
            error_count: 0,
            last_error: None,
            last_error_at: None,
            created_at: String::new(),
            updated_at: String::new(),
            last_used_at: None,
        };
        assert_eq!(RuntimeLlmProvider::from(row(r#"{}"#)).timeout_secs, None);
        assert_eq!(
            RuntimeLlmProvider::from(row(r#"{"timeout_secs":0}"#)).timeout_secs,
            None
        );
        assert_eq!(
            RuntimeLlmProvider::from(row(r#"{"timeout_secs":300}"#)).timeout_secs,
            Some(300)
        );
    }

    #[tokio::test]
    async fn per_provider_timeout_secs_overrides_service_default_timeout() {
        let app = Router::new().route(
            "/chat/completions",
            post(|| async {
                tokio::time::sleep(Duration::from_millis(1200)).await;
                Json(json!({"choices": [{"message": {"content": "slow-ok"}}]}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // Service default timeout of 1s times out a 1.2s response (single call_provider).
        let short_default = LlmService {
            inner: Arc::new(LlmServiceInner {
                db: None,
                providers: RwLock::new(vec![RuntimeLlmProvider {
                    id: String::new(),
                    name: "slow".to_string(),
                    provider_type: "openai_compat".to_string(),
                    base_url: format!("http://{address}"),
                    model: "test".to_string(),
                    api_key: None,
                    oauth_access_token: None,
                    priority: 1,
                    extra_headers: None,
                    send_project_header: false,
                    timeout_secs: None,
                    disable_prompt_caching: false,
                    summary_max_tokens: None,
                    projects_only: false,
                }]),
                all_providers_local: AtomicBool::new(true),
                client: Client::new(),
                default_timeout: Duration::from_millis(300),
                health: StdMutex::default(),
                rate_limit_deferrals: RwLock::new(HashMap::new()),
                _token_usage_retention_shutdown: None,
            }),
        };
        let provider_default = short_default.inner.providers.read().await[0].clone();
        assert!(short_default
            .call_provider(&provider_default, None, "hi", 10)
            .await
            .is_err());

        // Per-provider timeout_secs=5 overrides the 300ms default so the 1.2s call succeeds.
        let mut provider_override = provider_default;
        provider_override.timeout_secs = Some(5);
        let reply = short_default
            .call_provider(&provider_override, None, "hi", 10)
            .await
            .unwrap();
        assert_eq!(reply.content, "slow-ok");

        server.abort();
    }

    #[tokio::test]
    async fn disable_prompt_caching_sends_explicit_mode_only_when_opted_in() {
        use std::sync::Mutex;

        let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = captured.clone();
        let app = Router::new().route(
            "/chat/completions",
            post(move |Json(body): Json<Value>| {
                let seen = seen.clone();
                async move {
                    seen.lock().unwrap().push(body);
                    Json(json!({"choices": [{"message": {"content": "ok"}}]}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let make_row = |cfg: &str| LlmProviderRow {
            id: "prov-router".to_string(),
            name: "router".to_string(),
            enabled: 1,
            priority: 1,
            auth_type: "api_key".to_string(),
            api_key: None,
            oauth_client_id: None,
            oauth_client_secret: None,
            oauth_access_token: None,
            oauth_refresh_token: None,
            oauth_token_expires_at: None,
            oauth_scopes: None,
            config: cfg.to_string(),
            projects_only: 0,
            request_count: 0,
            token_count: 0,
            error_count: 0,
            last_error: None,
            last_error_at: None,
            created_at: String::new(),
            updated_at: String::new(),
            last_used_at: None,
        };

        let base_url = format!("http://{address}");
        let default_provider = RuntimeLlmProvider::from(make_row(&format!(
            r#"{{"provider_type":"openai_compat","endpoint":"{base_url}","model":"haiku"}}"#
        )));
        assert!(!default_provider.disable_prompt_caching);

        let opt_out_provider = RuntimeLlmProvider::from(make_row(&format!(
            r#"{{"provider_type":"openai_compat","endpoint":"{base_url}","model":"haiku","disable_prompt_caching":true}}"#
        )));
        assert!(opt_out_provider.disable_prompt_caching);

        let service = service_for(address);
        service
            .call_provider(&default_provider, None, "hello", 10)
            .await
            .unwrap();
        service
            .call_provider(&opt_out_provider, None, "hello", 10)
            .await
            .unwrap();

        let bodies = captured.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert!(
            bodies[0].get("prompt_cache_options").is_none(),
            "prompt_cache_options must be omitted by default"
        );
        assert_eq!(
            bodies[1]["prompt_cache_options"],
            json!({"mode": "explicit"})
        );

        server.abort();
    }

    #[tokio::test]
    async fn summary_max_tokens_is_configurable_per_provider_with_sane_default() {
        use std::sync::Mutex;

        let seen_limits: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = seen_limits.clone();
        let app = Router::new().route(
            "/chat/completions",
            post(move |Json(body): Json<Value>| {
                let captured = captured.clone();
                async move {
                    captured
                        .lock()
                        .unwrap()
                        .push(body["max_tokens"].as_u64().unwrap_or(0));
                    Json(json!({
                        "choices": [{
                            "message": {"content": r#"{"title":"Sec","summary":"Summary."}"#},
                            "finish_reason": "stop"
                        }]
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // Default summary ceiling is DEFAULT_SUMMARY_MAX_TOKENS (1500), not 650.
        let service = service_for(address);
        let (title, summary) = service
            .summarize_chunk("proj-1", "job-1", "fn main() {}", 0, 1, "src/main.rs")
            .await
            .unwrap();
        assert_eq!(title, "Sec");
        assert_eq!(summary, "Summary.");

        // Per-provider summary_max_tokens overrides the default.
        {
            let mut guard = service.inner.providers.write().await;
            guard[0].summary_max_tokens = Some(2400);
        }
        service
            .summarize_chunk("proj-1", "job-1", "fn main() {}", 0, 1, "src/main.rs")
            .await
            .unwrap();

        let limits = seen_limits.lock().unwrap();
        assert_eq!(
            limits.as_slice(),
            &[DEFAULT_SUMMARY_MAX_TOKENS as u64, 2400]
        );

        server.abort();
    }

    #[test]
    fn summary_max_tokens_override_scales_up_for_multi_section_batches() {
        let provider = RuntimeLlmProvider {
            id: String::new(),
            name: "router".to_string(),
            provider_type: "openai_compat".to_string(),
            base_url: "http://127.0.0.1:1".to_string(),
            model: "haiku".to_string(),
            api_key: None,
            oauth_access_token: None,
            priority: 1,
            extra_headers: None,
            send_project_header: false,
            timeout_secs: None,
            disable_prompt_caching: false,
            summary_max_tokens: Some(1000),
            projects_only: false,
        };

        let single = TokenLimit::single(1).for_provider(&provider);
        let batch_7 = TokenLimit::batch(7, false, 1).for_provider(&provider);
        let combined_7 = TokenLimit::batch(7, true, 1).for_provider(&provider);
        let batch_7_retry = TokenLimit::batch(7, false, 2).for_provider(&provider);

        assert_eq!(single, 1000);
        assert!(
            batch_7 > single && batch_7 >= 2440,
            "7-section batch with summary_max_tokens=1000 must scale above single limit (got {batch_7})"
        );
        assert!(
            combined_7 > batch_7,
            "combined 7-section file summary must include file headroom (got {combined_7} vs {batch_7})"
        );
        assert_eq!(batch_7_retry, batch_7 * 2);
    }

    #[tokio::test]
    async fn truncated_mid_json_summary_is_retried_once_with_higher_limit_and_never_split() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Mutex;

        let calls = Arc::new(AtomicUsize::new(0));
        let seen_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let c_calls = calls.clone();
        let c_bodies = seen_bodies.clone();
        let app = Router::new().route(
            "/chat/completions",
            post(move |Json(body): Json<Value>| {
                let c_calls = c_calls.clone();
                let c_bodies = c_bodies.clone();
                async move {
                    let n = c_calls.fetch_add(1, Ordering::SeqCst);
                    c_bodies.lock().unwrap().push(body);
                    if n == 0 {
                        // Cut off mid-JSON at the output token ceiling
                        Json(json!({
                            "choices": [{
                                "message": {"content": r#"[{"id":1,"title":"A","summary":"Cut off mid-sent"#},
                                "finish_reason": "length"
                            }]
                        }))
                    } else {
                        // Retry succeeds with complete JSON for all 4 sections
                        Json(json!({
                            "choices": [{
                                "message": {"content": r#"[
                                    {"id":1,"title":"A","summary":"One."},
                                    {"id":2,"title":"B","summary":"Two."},
                                    {"id":3,"title":"C","summary":"Three."},
                                    {"id":4,"title":"D","summary":"Four."}
                                ]"#},
                                "finish_reason": "stop"
                            }]
                        }))
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let service = service_for(address);
        {
            let mut guard = service.inner.providers.write().await;
            guard[0].summary_max_tokens = Some(1000);
        }

        let chunks = ["c1", "c2", "c3", "c4"];
        let result = service
            .summarize_chunks_batch("proj-1", "job-1", &chunks, 0, 4, "src/big.rs")
            .await
            .unwrap();
        assert_eq!(result.len(), 4);
        assert_eq!(calls.load(Ordering::SeqCst), 2, "retried once, never split");

        let bodies = seen_bodies.lock().unwrap();
        let first_limit = bodies[0]["max_tokens"].as_u64().unwrap();
        let retry_limit = bodies[1]["max_tokens"].as_u64().unwrap();
        assert!(
            first_limit > 1000,
            "4-section batch must scale above single summary_max_tokens=1000 (got {first_limit})"
        );
        assert_eq!(retry_limit, first_limit * 2);
        let retry_prompt = bodies[1]["messages"][0]["content"].as_str().unwrap();
        assert!(
            retry_prompt.contains("Be brief"),
            "retry prompt should include brevity instruction"
        );

        server.abort();
    }

    #[tokio::test]
    async fn non_truncated_unparseable_retry_falls_back_instead_of_reporting_truncation() {
        use std::sync::atomic::AtomicUsize;

        let calls = Arc::new(AtomicUsize::new(0));
        let c_calls = calls.clone();
        let app = Router::new().route(
            "/chat/completions",
            post(move || {
                let c_calls = c_calls.clone();
                async move {
                    let n = c_calls.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // First call is cut off mid-JSON.
                        Json(json!({
                            "choices": [{
                                "message": {"content": r#"{"sections":[{"id":1,"title":"Cut"#},
                                "finish_reason": "length"
                            }]
                        }))
                    } else {
                        // Retry completes normally (`stop`) but returns non-JSON prose.
                        Json(json!({
                            "choices": [{
                                "message": {"content": "Sorry, I cannot summarise this."},
                                "finish_reason": "stop"
                            }]
                        }))
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let service = service_for(address);
        let chunks = ["c1", "c2"];

        // Combined single-batch path returns Ok(None) (so caller falls back) instead of Err("cut off").
        let combined = service
            .try_summarize_file_single_batch("proj-1", "job-1", &chunks, "src/a.rs", "rust", 50)
            .await
            .unwrap();
        assert!(combined.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Batch path returns Unparseable (not Truncated).
        calls.store(0, Ordering::SeqCst);
        let batch = service
            .try_summarize_batch("proj-1", "job-1", &chunks, 0, 2, "src/a.rs")
            .await
            .unwrap();
        assert!(matches!(batch, BatchSummaryOutcome::Unparseable));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        server.abort();
    }

    #[tokio::test]
    async fn persistently_truncated_batch_fails_after_single_retry_without_splitting() {
        use std::sync::atomic::AtomicUsize;

        let calls = Arc::new(AtomicUsize::new(0));
        let c_calls = calls.clone();
        let app = Router::new().route(
            "/chat/completions",
            post(move || {
                let c_calls = c_calls.clone();
                async move {
                    c_calls.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "choices": [{
                            "message": {"content": r#"{"sections":[{"id":1,"title":"Cut"#},
                            "finish_reason": "length"
                        }]
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let service = service_for(address);
        let chunks = ["c1", "c2", "c3", "c4"];

        // Batch path: exactly 2 calls (initial + 1 retry), NEVER split into 2+2 or 1+1+1+1.
        let err = service
            .summarize_chunks_batch("proj-1", "job-1", &chunks, 0, 4, "src/big.rs")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cut off"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Single-batch combined file path: also exactly 2 calls, returns Err (not Ok(None)).
        calls.store(0, Ordering::SeqCst);
        let err = service
            .try_summarize_file_single_batch("proj-1", "job-1", &chunks, "src/big.rs", "rust", 100)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cut off"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        server.abort();
    }

    fn service_for(address: std::net::SocketAddr) -> LlmService {
        LlmService {
            inner: Arc::new(LlmServiceInner {
                db: None,
                providers: RwLock::new(vec![RuntimeLlmProvider {
                    id: String::new(),
                    name: "test".to_string(),
                    provider_type: "openai_compat".to_string(),
                    base_url: format!("http://{address}"),
                    model: "test".to_string(),
                    api_key: None,
                    oauth_access_token: None,
                    priority: 1,
                    extra_headers: None,
                    send_project_header: false,
                    timeout_secs: None,
                    disable_prompt_caching: false,
                    summary_max_tokens: None,
                    projects_only: false,
                }]),
                all_providers_local: AtomicBool::new(true),
                client: Client::new(),
                default_timeout: Duration::from_secs(
                    crate::config::DEFAULT_LLM_REQUEST_TIMEOUT_SECS,
                ),
                health: StdMutex::default(),
                rate_limit_deferrals: RwLock::new(HashMap::new()),
                _token_usage_retention_shutdown: None,
            }),
        }
    }

    /// Minimal HTTP/1.1 responder for a raw socket: read one request, answer
    /// with an OpenAI-shaped completion and close.
    async fn serve_one_completion(socket: &mut tokio::net::TcpStream, content: &str) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = socket.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                let want = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buf.len() >= end + 4 + want {
                    break;
                }
            }
        }
        let body = json!({"choices": [{"message": {"content": content}}]}).to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        socket.shutdown().await.ok();
    }

    /// Issue #50: only the two messages written at the transport sites
    /// count as transport failures; provider answers, rate limits and
    /// deferrals keep their own classes.
    #[test]
    fn transport_errors_are_the_send_and_read_failures_only() {
        assert!(LlmService::is_transport_error(&Error::Llm(format!(
            "{SEND_FAILED_PREFIX}error sending request for url (http://localhost:18789/v1/chat/completions)"
        ))));
        assert!(LlmService::is_transport_error(&Error::Llm(format!(
            "{READ_FAILED_PREFIX}connection reset by peer"
        ))));
        for other in [
            Error::Llm("Provider returned 500 Internal Server Error: busy".to_string()),
            Error::Llm("Provider returned 400 Bad Request: nope".to_string()),
            Error::Llm(
                "Provider test deferred by upstream Retry-After for 86000s more".to_string(),
            ),
            Error::RateLimitExceeded,
        ] {
            assert!(!LlmService::is_transport_error(&other), "{other}");
        }
    }

    /// Issue #50: a gateway that drops the first two connections still
    /// serves the request; the third attempt succeeds within the transport
    /// budget after the two backoff waits.
    #[tokio::test]
    async fn transport_failures_are_retried_within_the_budget() {
        use std::sync::atomic::AtomicUsize;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let server_accepted = accepted.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let n = server_accepted.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    // Drop the connection before answering: the client sees
                    // a send failure, not an HTTP status.
                    drop(socket);
                    continue;
                }
                serve_one_completion(&mut socket, "done").await;
            }
        });

        let service = service_for(address);
        let started = Instant::now();
        assert_eq!(service.complete("prompt", 10).await.unwrap(), "done");
        assert_eq!(accepted.load(Ordering::SeqCst), 3);
        assert!(
            started.elapsed() >= Duration::from_millis(1400),
            "two backoff waits of 500 ms and 1 s expected"
        );
        assert!(service.is_available().await);
        server.abort();
    }

    /// Issue #50: a provider nobody is listening on fails after exactly the
    /// transport budget with its backoff, not after the six attempts kept
    /// for provider-side answers.
    #[tokio::test]
    async fn unreachable_provider_fails_after_the_transport_budget() {
        // Bind, then drop: the port is free again and connections are refused.
        let address = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap()
        };
        let service = service_for(address);
        let started = Instant::now();
        let error = service.complete("prompt", 10).await.unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            matches!(&error, Error::LlmUnavailable(msg) if msg.starts_with(SEND_FAILED_PREFIX)),
            "{error}"
        );
        assert!(
            elapsed >= Duration::from_millis(1400),
            "backoff of 500 ms + 1 s expected, got {elapsed:?}"
        );
        // Generous for slow runners; six attempts would take at least 15.5 s.
        assert!(
            elapsed < Duration::from_secs(12),
            "three attempts, not six: {elapsed:?}"
        );
    }

    /// Issue #50: a provider-side answer is not a transport failure. A 400
    /// is not retried at all, as before.
    #[tokio::test]
    async fn provider_answers_are_not_transport_retried() {
        use std::sync::atomic::AtomicUsize;

        let hits = Arc::new(AtomicUsize::new(0));
        let handler_hits = hits.clone();
        let app = Router::new().route(
            "/chat/completions",
            post(move || {
                let hits = handler_hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (
                        axum::http::StatusCode::BAD_REQUEST,
                        Json(json!({"error": {"message": "bad prompt"}})),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let service = service_for(address);
        let error = service.complete("prompt", 10).await.unwrap_err();
        assert!(
            matches!(&error, Error::Llm(msg) if msg.starts_with("Provider returned 400")),
            "{error}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[test]
    fn parse_retry_after_handles_seconds_dates_and_garbage() {
        use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};

        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("86400"));
        assert_eq!(
            parse_retry_after(&headers),
            Some(Duration::from_secs(86400))
        );

        let date = (Utc::now() + chrono::Duration::seconds(120)).to_rfc2822();
        headers.insert(RETRY_AFTER, HeaderValue::from_str(&date).unwrap());
        let parsed = parse_retry_after(&headers).unwrap();
        assert!(parsed.as_secs() > 110 && parsed.as_secs() <= 120);

        // A date in the past clamps to zero rather than failing to parse
        let past = (Utc::now() - chrono::Duration::seconds(120)).to_rfc2822();
        headers.insert(RETRY_AFTER, HeaderValue::from_str(&past).unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::ZERO));

        headers.insert(RETRY_AFTER, HeaderValue::from_static("soon"));
        assert_eq!(parse_retry_after(&headers), None);

        assert_eq!(parse_retry_after(&HeaderMap::new()), None);
    }

    #[tokio::test]
    async fn retry_after_deferral_is_capped_at_30_minutes_and_reports_active_deferral() {
        assert_eq!(RETRY_AFTER_CAP_SECS, 30 * 60);
        let service = service_for("127.0.0.1:1".parse().unwrap());
        let provider = {
            let guard = service.inner.providers.read().await;
            guard[0].clone()
        };

        assert!(service
            .active_deferral_on(&LlmRoute::ServerDefault)
            .await
            .is_none());

        // A day-scale Retry-After (86400s) is capped at 30 minutes (1800s).
        service
            .defer_provider(&provider, Duration::from_secs(24 * 60 * 60))
            .await;

        let remaining = service.deferral_remaining(&provider).await.unwrap();
        assert!(remaining <= Duration::from_secs(RETRY_AFTER_CAP_SECS));
        assert!(remaining > Duration::from_secs(RETRY_AFTER_CAP_SECS - 60));

        let active = service
            .active_deferral_on(&LlmRoute::ServerDefault)
            .await
            .expect("all credentialed providers are deferred");
        assert_eq!(active.provider, "test");
        let delta_secs = (active.until - Utc::now()).num_seconds();
        assert!(
            delta_secs <= RETRY_AFTER_CAP_SECS as i64
                && delta_secs > (RETRY_AFTER_CAP_SECS - 60) as i64,
            "unexpected deferral timestamp delta: {delta_secs}s"
        );
    }

    #[tokio::test]
    async fn long_retry_after_defers_provider_instead_of_hammering() {
        use std::sync::atomic::AtomicUsize;

        let hits = Arc::new(AtomicUsize::new(0));
        let handler_hits = hits.clone();
        let app = Router::new().route(
            "/chat/completions",
            post(move || {
                let hits = handler_hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "86400")],
                        Json(json!({"error": {"message": "accounts exhausted"}})),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let service = service_for(address);

        // One request, no retry cycle: the day-scale Retry-After wins
        service.complete("first", 10).await.unwrap_err();
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Later calls fail fast without touching the upstream
        service.complete("second", 10).await.unwrap_err();
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // And the service reports unavailable so indexing defers its LLM work
        assert!(!service.is_available().await);

        server.abort();
    }

    #[tokio::test]
    async fn short_retry_after_is_used_as_the_retry_delay() {
        use axum::response::IntoResponse;
        use std::sync::atomic::AtomicUsize;

        let hits = Arc::new(AtomicUsize::new(0));
        let handler_hits = hits.clone();
        let app = Router::new().route(
            "/chat/completions",
            post(move || {
                let hits = handler_hits.clone();
                async move {
                    if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                        (
                            axum::http::StatusCode::TOO_MANY_REQUESTS,
                            [("retry-after", "1")],
                            Json(json!({"error": {"message": "throttled"}})),
                        )
                            .into_response()
                    } else {
                        Json(json!({"choices": [{"message": {"content": "done"}}]})).into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let service = service_for(address);

        let started = Instant::now();
        assert_eq!(service.complete("prompt", 10).await.unwrap(), "done");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        // The 1s advertised wait was honoured (internal schedule starts at 0.5s)
        assert!(started.elapsed() >= Duration::from_secs(1));

        // Success cleared the deferral
        assert!(service.is_available().await);

        server.abort();
    }

    #[test]
    fn provider_unavailable_classifier_separates_outages_from_input_rejections() {
        for unavailable in [
            Error::RateLimitExceeded,
            Error::LlmUnavailable("down".to_string()),
            Error::Llm(format!("{SEND_FAILED_PREFIX}connection refused")),
            Error::Llm(format!("{READ_FAILED_PREFIX}connection reset")),
            Error::Llm("Provider test deferred by upstream Retry-After for 600s more".to_string()),
            Error::Llm("No credentials for provider openai".to_string()),
            Error::Llm("Provider returned 401 Unauthorized: No model to run on".to_string()),
            Error::Llm("Provider returned 403 Forbidden: key revoked".to_string()),
            Error::Llm("Provider returned 404 Not Found: model not found".to_string()),
            Error::Llm("Provider returned 408 Request Timeout: slow".to_string()),
            Error::Llm("Provider returned 429 Too Many Requests: limit".to_string()),
            Error::Llm("Provider returned 500 Internal Server Error: boom".to_string()),
            Error::Llm("Provider returned 503 Service Unavailable: busy".to_string()),
            Error::Llm(
                "Provider returned 400 Bad Request: {\"error\":{\"status\":\"INVALID_ARGUMENT\",\"details\":[{\"reason\":\"API_KEY_INVALID\"}]}}".to_string(),
            ),
            Error::Llm("Provider returned 400 Bad Request: API key not valid. Please pass a valid API key.".to_string()),
            Error::Llm("Provider returned 400 Bad Request: API key expired. Please renew the API key.".to_string()),
        ] {
            assert!(
                LlmService::is_provider_unavailable_error(&unavailable),
                "expected provider-unavailable: {unavailable}"
            );
        }

        for per_item in [
            Error::Llm("Provider returned 400 Bad Request: prompt too long".to_string()),
            Error::Llm("Provider returned 413 Payload Too Large: oversized".to_string()),
            Error::Llm("Provider returned 422 Unprocessable Entity: bad json".to_string()),
            Error::Llm("Failed to parse response: invalid json".to_string()),
            Error::Llm("No content in test response".to_string()),
        ] {
            assert!(
                !LlmService::is_provider_unavailable_error(&per_item),
                "expected per-item error, not outage: {per_item}"
            );
        }
    }

    #[tokio::test]
    async fn auth_and_missing_provider_errors_return_llm_unavailable() {
        // No providers configured.
        let empty = LlmService::from_config(&LlmConfig { providers: vec![] });
        assert!(matches!(
            empty.complete("prompt", 10).await.unwrap_err(),
            Error::LlmUnavailable(_)
        ));

        // 401 ("No model to run on"), 403, and 404 all map to LlmUnavailable.
        for status in [
            axum::http::StatusCode::UNAUTHORIZED,
            axum::http::StatusCode::FORBIDDEN,
            axum::http::StatusCode::NOT_FOUND,
        ] {
            let app = Router::new().route(
                "/chat/completions",
                post(move || async move {
                    (
                        status,
                        Json(json!({"error": {"message": "No model to run on"}})),
                    )
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

            let service = service_for(address);
            let err = service.complete("prompt", 10).await.unwrap_err();
            assert!(
                matches!(err, Error::LlmUnavailable(_)),
                "status {status} should map to LlmUnavailable, got {err:?}"
            );
            server.abort();
        }
    }

    // ── A project's own provider ────────────────────────────────────

    /// One account behind a stub endpoint: how often it was called, and the
    /// status it answers with.
    struct Account {
        id: String,
        calls: Arc<AtomicU32>,
        status: Arc<std::sync::Mutex<axum::http::StatusCode>>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Account {
        async fn open(db: &DbPool, name: &str, priority: i32, projects_only: bool) -> Self {
            let calls = Arc::new(AtomicU32::new(0));
            let status = Arc::new(std::sync::Mutex::new(axum::http::StatusCode::OK));
            let (seen, answer) = (calls.clone(), status.clone());
            let app = Router::new().route(
                "/chat/completions",
                post(move || {
                    let (seen, answer) = (seen.clone(), answer.clone());
                    async move {
                        seen.fetch_add(1, Ordering::SeqCst);
                        let status = *answer.lock().unwrap();
                        (
                            status,
                            Json(json!({
                                "choices": [{"message": {"content": "done"}}],
                                "usage": {
                                    "prompt_tokens": 10,
                                    "completion_tokens": 5,
                                    "total_tokens": 15
                                }
                            })),
                        )
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let row = crate::db::create_llm_provider(
                db,
                crate::db::CreateLlmProvider {
                    name: name.to_string(),
                    enabled: true,
                    priority,
                    auth_type: "api_key".to_string(),
                    api_key: Some(format!("{name}-key")),
                    config: json!({
                        "provider_type": "openai_compat",
                        "endpoint": format!("http://{address}"),
                    }),
                    projects_only,
                },
            )
            .await
            .unwrap();
            Self {
                id: row.id,
                calls,
                status,
                server,
            }
        }

        /// Calls since the last look.
        fn calls(&self) -> u32 {
            self.calls.swap(0, Ordering::SeqCst)
        }

        fn answer(&self, status: axum::http::StatusCode) {
            *self.status.lock().unwrap() = status;
        }
    }

    impl Drop for Account {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    /// Two projects: `named` uses the `own` account, `plain` the server
    /// default, which is the `house` account. `own` has the better priority,
    /// so it would win any list it slipped into.
    async fn two_accounts() -> (DbPool, LlmService, Account, Account) {
        let db = crate::db::init_pool(":memory:").await.unwrap();
        crate::db::migrate(&db).await.unwrap();
        for id in ["named", "plain"] {
            sqlx::query(
                "INSERT INTO projects (id, slug, name, provider, root_path) VALUES (?, ?, ?, 'local', '/tmp/x')",
            )
            .bind(id)
            .bind(id)
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        }
        let house = Account::open(&db, "house", 5, false).await;
        let own = Account::open(&db, "own", 1, true).await;
        crate::db::set_project_llm_provider_id(&db, "named", Some(&own.id))
            .await
            .unwrap();
        let service = LlmService::new_with_timeout(
            db.clone(),
            &LlmConfig { providers: vec![] },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        (db, service, house, own)
    }

    #[tokio::test]
    async fn a_project_pays_the_provider_it_names_and_the_rest_pay_the_default() {
        let (db, service, house, own) = two_accounts().await;

        service
            .complete_for_project("named", "hi", 10)
            .await
            .unwrap();
        assert_eq!((own.calls(), house.calls()), (1, 0));

        sqlx::query(
            "INSERT INTO jobs (id, type, status, project_id) VALUES ('job', 'reindex_repo', 'running', 'named')",
        )
        .execute(&db)
        .await
        .unwrap();
        service
            .complete_for_indexing_job("named", "job", "hi", 10)
            .await
            .unwrap();
        assert_eq!((own.calls(), house.calls()), (1, 0));

        service
            .complete_for_project("plain", "hi", 10)
            .await
            .unwrap();
        service.complete("no project", 10).await.unwrap();
        assert_eq!((own.calls(), house.calls()), (0, 2));
    }

    #[tokio::test]
    async fn a_failing_project_provider_never_falls_back_and_stays_its_own_outage() {
        let (_db, service, house, own) = two_accounts().await;
        own.answer(axum::http::StatusCode::UNAUTHORIZED);

        for _ in 0..ERROR_THRESHOLD {
            let error = service
                .complete_for_project("named", "hi", 10)
                .await
                .unwrap_err();
            assert!(matches!(error, Error::LlmUnavailable(_)), "{error:?}");
        }
        assert_eq!((own.calls(), house.calls()), (ERROR_THRESHOLD, 0));
        assert!(!service.is_available_for_project("named").await);
        assert!(service.is_available_for_project("plain").await);
        assert!(service.is_available().await);
        assert!(service.get_error_info().await.is_none());
    }

    #[tokio::test]
    async fn a_failing_default_never_reaches_a_projects_only_provider() {
        let (_db, service, house, own) = two_accounts().await;
        house.answer(axum::http::StatusCode::UNAUTHORIZED);

        for _ in 0..ERROR_THRESHOLD {
            assert!(service
                .complete_for_project("plain", "hi", 10)
                .await
                .is_err());
        }
        assert_eq!((own.calls(), house.calls()), (0, ERROR_THRESHOLD));
        assert!(!service.probe_on(&LlmRoute::ServerDefault).await);
        assert_eq!(own.calls(), 0, "a health check pays too");

        service
            .complete_for_project("named", "hi", 10)
            .await
            .unwrap();
        assert!(service.is_available_for_project("named").await);
        assert!(!service.is_available_for_project("plain").await);
    }

    #[tokio::test]
    async fn a_disabled_provider_or_unreadable_project_calls_nobody() {
        let (db, service, house, own) = two_accounts().await;
        crate::db::update_llm_provider(
            &db,
            &own.id,
            crate::db::UpdateLlmProvider {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        service.refresh_providers().await.unwrap();

        for project in ["named", "no-such-project"] {
            let error = service
                .complete_for_project(project, "hi", 10)
                .await
                .unwrap_err();
            assert!(matches!(error, Error::LlmUnavailable(_)), "{error:?}");
            assert!(
                !error.to_string().contains("own"),
                "the message reaches project members: {error}"
            );
            assert!(!service.is_available_for_project(project).await);
        }
        assert_eq!((own.calls(), house.calls()), (0, 0));
    }

    #[tokio::test]
    async fn a_changed_choice_applies_to_the_next_call() {
        let (db, service, house, own) = two_accounts().await;
        crate::db::set_project_llm_provider_id(&db, "named", None)
            .await
            .unwrap();
        service
            .complete_for_project("named", "hi", 10)
            .await
            .unwrap();
        assert_eq!((own.calls(), house.calls()), (0, 1));

        crate::db::set_project_llm_provider_id(&db, "plain", Some(&own.id))
            .await
            .unwrap();
        service
            .complete_for_project("plain", "hi", 10)
            .await
            .unwrap();
        assert_eq!((own.calls(), house.calls()), (1, 0));
    }

    #[tokio::test]
    async fn usage_says_which_provider_paid_for_which_project() {
        let (db, service, house, own) = two_accounts().await;
        for project in ["named", "named", "plain"] {
            service
                .complete_for_project(project, "hi", 10)
                .await
                .unwrap();
        }
        service.complete("no project", 10).await.unwrap();

        let usage = crate::db::list_llm_provider_token_usage(
            &db,
            Utc::now() - chrono::Duration::minutes(1),
        )
        .await
        .unwrap();
        let paid: Vec<(Option<&str>, &str, i64, i64)> = usage
            .iter()
            .map(|row| {
                (
                    row.provider_name.as_deref(),
                    row.project_id.as_str(),
                    row.requests,
                    row.total_tokens,
                )
            })
            .collect();
        assert_eq!(
            paid,
            vec![
                (Some("house"), "plain", 1, 15),
                (Some("own"), "named", 2, 30),
            ]
        );

        // The provider's own totals also count the call without a project.
        for (account, requests) in [(&house, 2), (&own, 2)] {
            let row = crate::db::get_llm_provider(&db, &account.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                (row.request_count, row.token_count),
                (requests, requests * 15)
            );
        }
    }

    #[tokio::test]
    async fn reserving_a_provider_takes_it_out_of_the_default_or_says_so() {
        let (db, service, house, own) = two_accounts().await;
        crate::db::update_llm_provider(
            &db,
            &house.id,
            crate::db::UpdateLlmProvider {
                projects_only: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        service.refresh_providers().await.unwrap();
        assert!(service
            .complete_for_project("plain", "hi", 10)
            .await
            .is_err());
        assert_eq!((own.calls(), house.calls()), (0, 0));

        db.close().await;
        assert!(
            service.refresh_providers().await.is_err(),
            "the admin must hear that a saved change isn't in effect"
        );
    }
}
