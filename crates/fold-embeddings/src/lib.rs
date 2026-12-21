//! Embedding service with multi-provider fallback.
//!
//! Supports Gemini, OpenAI, and Ollama embedding APIs with automatic fallback
//! when rate limits are hit or providers fail. Falls back to hash-based
//! placeholders when no providers are configured.
//!
//! # Example
//!
//! ```no_run
//! use fold_embeddings::{EmbeddingService, EmbeddingConfig, EmbeddingProviderConfig};
//!
//! # async fn example() -> Result<(), fold_embeddings::Error> {
//! let config = EmbeddingConfig {
//!     providers: vec![
//!         EmbeddingProviderConfig {
//!             name: "gemini".to_string(),
//!             base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
//!             model: "gemini-embedding-001".to_string(),
//!             api_key: "your-api-key".to_string(),
//!             priority: 1,
//!             search_priority: None,
//!         },
//!     ],
//!     dimension: 768,
//! };
//!
//! let service = EmbeddingService::from_config(&config)?;
//! let embeddings = service.embed(vec!["hello world".to_string()]).await?;
//! # Ok(())
//! # }
//! ```

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::RwLock;
use tokio::time::sleep;
use tracing::{debug, info, warn};

/// Maximum retries per provider before fallback
const MAX_RETRIES: u32 = 2;

/// Delay between retries (doubles each time)
const RETRY_DELAY_MS: u64 = 500;

/// Maximum texts per batch for API calls
const MAX_BATCH_SIZE: usize = 100;

/// Consecutive all-provider failures before `is_available` reports an outage.
/// Mirrors the LLM service's breaker so both dependency gates behave alike.
const ERROR_THRESHOLD: u32 = 3;

/// Minimum seconds between optimistic retries once the breaker is open.
const HEALTH_CHECK_INTERVAL_SECS: u64 = 60;

/// The one input [`EmbeddingService::probe`] sends. Short enough that no
/// provider can reject it for size, so a failed probe always means the
/// provider, never the input (issue #54).
const PROBE_TEXT: &str = "fold embedding health probe";

// ============================================================================
// Error types
// ============================================================================

/// Errors that can occur in the embedding service.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Internal error (HTTP client, parsing, etc.)
    #[error("Internal error: {0}")]
    Internal(String),

    /// Provider API error
    #[error("Provider error: {0}")]
    Provider(String),

    /// The provider rejected this input as invalid (HTTP 400/413/422, or a
    /// provider-stable invalid-input message such as an exceeded token
    /// limit). Deterministic for this text: resending the same input fails
    /// the same way every time, so callers must treat it as a per-item
    /// failure — never as a provider outage — and it is excluded from the
    /// retry loop and the failure breaker (issue #53).
    #[error("Invalid input: {0}")]
    InvalidInput(String),

    /// No credentials configured
    #[error("No credentials configured")]
    NoCredentials,

    /// All providers failed
    #[error("All embedding providers failed")]
    AllProvidersFailed,
}

/// Result type for embedding operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Classify a provider's error answer by HTTP status (issue #53).
///
/// A 400-class invalid-input status is a deterministic per-item rejection:
/// the same text fails the same way on every attempt, so retrying,
/// failing over, and tripping the outage breaker cannot help and only
/// stall unrelated work. Authentication (401/403), rate limiting (429)
/// and server-side failures stay outage-class [`Error::Provider`] — they
/// say nothing about the input and recover with time or operator action.
///
/// Status is the most structured signal the HTTP providers preserve. When
/// it is inconclusive (a proxy such as OpenRouter can answer 200 with the
/// upstream error in the body), fall back to matching provider-stable
/// message signatures — and only those, mirroring the issue #50 transport
/// classifier in fold-core's llm.rs, so arbitrary provider text is never
/// interpreted.
fn classify_provider_error(status: u16, message: String) -> Error {
    // Outage-class first: these recover without the input changing, so
    // they must keep pausing work rather than failing items.
    if matches!(status, 401 | 403 | 408 | 429) || (500..600).contains(&status) {
        return Error::Provider(message);
    }
    if matches!(status, 400 | 413 | 422) || is_invalid_input_message(&message) {
        return Error::InvalidInput(message);
    }
    Error::Provider(message)
}

/// Provider-stable signatures of an input rejection, for responses whose
/// HTTP status is inconclusive. The observed production rejection (issue
/// #53) is OpenAI's `Invalid 'input': maximum context length is 8192
/// tokens.`; only such known-stable phrases are matched, never arbitrary
/// provider text (the #50 precedent).
fn is_invalid_input_message(message: &str) -> bool {
    let msg = message.to_ascii_lowercase();
    msg.contains("maximum context length")
        || msg.contains("invalid 'input'")
        || msg.contains("input is too long")
}

// ============================================================================
// Configuration types
// ============================================================================

/// Configuration for the embedding service.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddingConfig {
    /// List of embedding providers in priority order.
    pub providers: Vec<EmbeddingProviderConfig>,
    /// Default embedding dimension.
    pub dimension: usize,
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            providers: Vec::new(),
            dimension: 768,
        }
    }
}

/// Configuration for a single embedding provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddingProviderConfig {
    /// Provider name (e.g., "gemini", "openai", "ollama").
    pub name: String,
    /// Base URL for the API.
    pub base_url: String,
    /// Model name to use.
    pub model: String,
    /// API key for authentication.
    pub api_key: String,
    /// Priority for indexing (lower = higher priority).
    pub priority: u8,
    /// Priority for search queries (lower = higher priority).
    /// If not set, uses the same priority as indexing.
    #[serde(default)]
    pub search_priority: Option<u8>,
}

// ============================================================================
// Runtime provider
// ============================================================================

/// Runtime provider configuration with optional OAuth support.
#[derive(Debug, Clone)]
pub struct RuntimeEmbeddingProvider {
    /// Unique identifier (empty for config-based providers).
    pub id: String,
    /// Provider name (e.g., "gemini", "openai", "ollama").
    pub name: String,
    /// Base URL for the API.
    pub base_url: String,
    /// Model name to use.
    pub model: String,
    /// API key for authentication.
    pub api_key: Option<String>,
    /// OAuth access token (alternative to API key).
    pub oauth_access_token: Option<String>,
    /// Embedding dimension (if known).
    pub dimension: Option<usize>,
    /// Priority for indexing (lower = higher priority).
    pub priority: i32,
    /// Priority for search queries (lower = higher priority).
    /// If None, uses the same priority as indexing.
    pub search_priority: Option<i32>,
}

impl RuntimeEmbeddingProvider {
    /// Get the authentication token (prefers OAuth, falls back to API key).
    pub fn auth_token(&self) -> Option<&str> {
        self.oauth_access_token
            .as_deref()
            .or(self.api_key.as_deref())
    }

    /// Check if provider has valid credentials.
    /// Ollama doesn't require authentication, so it always returns true for Ollama.
    pub fn has_credentials(&self) -> bool {
        self.name == "ollama" || self.api_key.is_some() || self.oauth_access_token.is_some()
    }
}

impl From<&EmbeddingProviderConfig> for RuntimeEmbeddingProvider {
    fn from(config: &EmbeddingProviderConfig) -> Self {
        Self {
            id: String::new(),
            name: config.name.clone(),
            base_url: config.base_url.clone(),
            model: config.model.clone(),
            api_key: if config.api_key.is_empty() {
                None
            } else {
                Some(config.api_key.clone())
            },
            oauth_access_token: None,
            dimension: Some(default_dimension(&config.model)),
            priority: config.priority as i32,
            search_priority: config.search_priority.map(|p| p as i32),
        }
    }
}

// ============================================================================
// Default values
// ============================================================================

/// Get default endpoint for a provider.
pub fn default_endpoint(name: &str) -> String {
    match name {
        "gemini" => "https://generativelanguage.googleapis.com/v1beta".to_string(),
        "openai" => "https://api.openai.com/v1".to_string(),
        "openrouter" => "https://openrouter.ai/api/v1".to_string(),
        "ollama" => "http://localhost:11434".to_string(),
        _ => "https://api.openai.com/v1".to_string(),
    }
}

/// Get default model for a provider.
pub fn default_model(name: &str) -> String {
    match name {
        "gemini" => "gemini-embedding-001".to_string(),
        "openai" => "text-embedding-3-small".to_string(),
        "openrouter" => "openai/text-embedding-3-small".to_string(),
        "ollama" => "nomic-embed-text:latest".to_string(),
        _ => "text-embedding-3-small".to_string(),
    }
}

/// Get default dimension for a model.
/// Note: OpenAI text-embedding-3-* models support custom dimensions via API parameter.
/// We standardize on 768 for compatibility with other providers.
pub fn default_dimension(model: &str) -> usize {
    if model.contains("gemini-embedding-001") {
        768
    } else if model.contains("text-embedding-3-small") {
        768 // Native 1536, but we request 768 via dimensions parameter
    } else if model.contains("text-embedding-3-large") {
        768 // Native 3072, but we request 768 via dimensions parameter
    } else if model.contains("text-embedding-ada-002") {
        1536 // ada-002 doesn't support custom dimensions
    } else if model.contains("nomic-embed-text") {
        768
    } else if model.contains("all-minilm") {
        384
    } else if model.contains("all-mpnet") {
        768
    } else if model.contains("bge-large") || model.contains("mxbai-embed-large") {
        1024
    } else if model.contains("bge-base") || model.contains("bge-small") {
        768
    } else if model.contains("jina-embeddings-v2-base") {
        768
    } else if model.contains("jina-embeddings-v2-small") {
        512
    } else if model.contains("MiniLM-L6") {
        384
    } else if model.contains("mpnet") {
        768
    } else {
        768 // Default - standardised dimension across all primary providers
    }
}

// ============================================================================
// API response types
// ============================================================================

/// Gemini embedding response.
#[derive(Debug, Deserialize)]
struct GeminiEmbedResponse {
    embedding: Option<GeminiEmbedding>,
    error: Option<GeminiError>,
}

#[derive(Debug, Deserialize)]
struct GeminiEmbedding {
    values: Vec<f32>,
}

#[derive(Debug, Deserialize)]
struct GeminiError {
    message: String,
    code: Option<i32>,
}

/// Gemini batch embedding response.
#[derive(Debug, Deserialize)]
struct GeminiBatchResponse {
    embeddings: Option<Vec<GeminiEmbedding>>,
    error: Option<GeminiError>,
}

/// OpenAI embedding response.
#[derive(Debug, Deserialize)]
struct OpenAIEmbedResponse {
    data: Option<Vec<OpenAIEmbedding>>,
    error: Option<OpenAIError>,
    usage: Option<OpenAIUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAIUsage {
    prompt_tokens: Option<i64>,
    total_tokens: Option<i64>,
}

impl From<OpenAIUsage> for EmbeddingTokenUsage {
    fn from(value: OpenAIUsage) -> Self {
        Self {
            input_tokens: value.prompt_tokens,
            total_tokens: value.total_tokens,
        }
    }
}

#[derive(Debug, Deserialize)]
struct OpenAIEmbedding {
    embedding: Vec<f32>,
    index: usize,
}

#[derive(Debug, Deserialize)]
struct OpenAIError {
    message: String,
    #[serde(rename = "type")]
    #[allow(dead_code)]
    error_type: Option<String>,
}

/// Ollama embedding response (single).
#[derive(Debug, Deserialize)]
struct OllamaEmbedResponse {
    embedding: Option<Vec<f32>>,
    error: Option<String>,
    prompt_eval_count: Option<i64>,
}

/// Ollama batch embedding response.
#[derive(Debug, Deserialize)]
struct OllamaBatchResponse {
    embeddings: Option<Vec<Vec<f32>>>,
    error: Option<String>,
    prompt_eval_count: Option<i64>,
}

/// Token metadata returned with a successful embedding request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmbeddingTokenUsage {
    pub input_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
}

/// Embedding result with provider usage metadata when available.
#[derive(Debug)]
pub struct EmbeddingOutput<T> {
    pub value: T,
    pub usage: EmbeddingTokenUsage,
    /// False for the local hash placeholder, which consumes no provider tokens.
    pub provider_used: bool,
}

impl<T> EmbeddingOutput<T> {
    fn provider(value: T, usage: EmbeddingTokenUsage) -> Self {
        Self {
            value,
            usage,
            provider_used: true,
        }
    }

    fn placeholder(value: T) -> Self {
        Self {
            value,
            usage: EmbeddingTokenUsage::default(),
            provider_used: false,
        }
    }
}

// ============================================================================
// Callback trait for database integration
// ============================================================================

/// Callback trait for database operations.
///
/// Implement this trait to integrate with your database for provider management.
#[async_trait::async_trait]
pub trait EmbeddingCallbacks: Send + Sync {
    /// Called after a provider is successfully used.
    async fn on_provider_used(&self, provider_id: &str);

    /// Called after a provider call fails (per provider attempt, before
    /// fallback). Default is a no-op so implementations that only track
    /// successes keep compiling. Implement it to persist error counters —
    /// a provider failing 100% of requests must not look idle-and-healthy
    /// (issue #40).
    async fn on_provider_error(&self, _provider_id: &str, _error: &str) {}
}

/// No-op implementation for when no callbacks are needed.
pub struct NoOpCallbacks;

#[async_trait::async_trait]
impl EmbeddingCallbacks for NoOpCallbacks {
    async fn on_provider_used(&self, _provider_id: &str) {}
}

// ============================================================================
// Embedding service
// ============================================================================

/// Service for generating text embeddings with multi-provider fallback.
///
/// Tries providers in priority order (Gemini -> OpenAI -> Ollama),
/// automatically falling back on rate limits or failures.
/// Uses hash-based placeholders when no providers are configured.
#[derive(Clone)]
pub struct EmbeddingService {
    inner: Arc<EmbeddingServiceInner>,
}

struct EmbeddingServiceInner {
    providers: RwLock<Vec<RuntimeEmbeddingProvider>>,
    dimension: RwLock<usize>,
    client: Client,
    initialized: RwLock<bool>,
    callbacks: Option<Arc<dyn EmbeddingCallbacks>>,
    /// Consecutive all-provider failures (reset on any success).
    error_count: AtomicU32,
    /// Last all-provider failure message, for status surfaces.
    last_error: RwLock<Option<String>>,
    /// When the breaker last let a call through (or recorded a failure).
    last_health_check: RwLock<Option<Instant>>,
}

impl EmbeddingService {
    /// Create a new embedding service from configuration.
    pub fn from_config(config: &EmbeddingConfig) -> Result<Self> {
        Self::from_config_with_callbacks(config, None)
    }

    /// Create a new embedding service from configuration with callbacks.
    pub fn from_config_with_callbacks(
        config: &EmbeddingConfig,
        callbacks: Option<Arc<dyn EmbeddingCallbacks>>,
    ) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| Error::Internal(format!("Failed to create HTTP client: {}", e)))?;

        let providers: Vec<RuntimeEmbeddingProvider> = config
            .providers
            .iter()
            .map(RuntimeEmbeddingProvider::from)
            .collect();

        if providers.is_empty() {
            warn!(
                dimension = config.dimension,
                "No embedding providers configured - using hash-based placeholders"
            );
        } else {
            info!(
                providers = ?providers.iter().map(|p| &p.name).collect::<Vec<_>>(),
                dimension = config.dimension,
                "Embedding service initialized from config"
            );
        }

        Ok(Self {
            inner: Arc::new(EmbeddingServiceInner {
                providers: RwLock::new(providers),
                dimension: RwLock::new(config.dimension),
                client,
                initialized: RwLock::new(false),
                callbacks,
                error_count: AtomicU32::new(0),
                last_error: RwLock::new(None),
                last_health_check: RwLock::new(None),
            }),
        })
    }

    /// Create a new embedding service with runtime providers.
    ///
    /// Use this when loading providers from a database.
    pub fn from_providers(
        providers: Vec<RuntimeEmbeddingProvider>,
        dimension: usize,
        callbacks: Option<Arc<dyn EmbeddingCallbacks>>,
    ) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| Error::Internal(format!("Failed to create HTTP client: {}", e)))?;

        if providers.is_empty() {
            warn!(
                dimension = dimension,
                "No embedding providers configured - using hash-based placeholders"
            );
        } else {
            info!(
                providers = ?providers.iter().map(|p| &p.name).collect::<Vec<_>>(),
                dimension = dimension,
                "Embedding service initialized from providers"
            );
        }

        Ok(Self {
            inner: Arc::new(EmbeddingServiceInner {
                providers: RwLock::new(providers),
                dimension: RwLock::new(dimension),
                client,
                initialized: RwLock::new(false),
                callbacks,
                error_count: AtomicU32::new(0),
                last_error: RwLock::new(None),
                last_health_check: RwLock::new(None),
            }),
        })
    }

    /// Update the providers at runtime.
    pub async fn set_providers(&self, providers: Vec<RuntimeEmbeddingProvider>) {
        // Update dimension from first provider
        if let Some(first) = providers.first() {
            let dim = first
                .dimension
                .or_else(|| Some(default_dimension(&first.model)))
                .unwrap_or(768);
            let mut dim_guard = self.inner.dimension.write().await;
            *dim_guard = dim;
        }

        info!(
            providers = ?providers.iter().map(|p| &p.name).collect::<Vec<_>>(),
            "Updated embedding providers"
        );

        let mut guard = self.inner.providers.write().await;
        *guard = providers;
    }

    /// Get the embedding dimension.
    pub async fn dimension(&self) -> usize {
        *self.inner.dimension.read().await
    }

    /// Get provider names in priority order.
    pub async fn providers(&self) -> Vec<String> {
        let guard = self.inner.providers.read().await;
        guard.iter().map(|p| p.name.clone()).collect()
    }

    /// Check if real embedding providers are available.
    pub async fn has_providers(&self) -> bool {
        let guard = self.inner.providers.read().await;
        !guard.is_empty()
    }

    /// Check if the embedding service is currently usable.
    ///
    /// Returns false when no providers are configured OR when recent calls
    /// have all failed (breaker open). While the breaker is open it turns
    /// optimistic once per [`HEALTH_CHECK_INTERVAL_SECS`], letting one real
    /// call through as the probe; a success resets the breaker. Mirrors the
    /// LLM service's `is_available`.
    pub async fn is_available(&self) -> bool {
        if !self.has_providers().await {
            return false;
        }

        if self.inner.error_count.load(Ordering::Relaxed) >= ERROR_THRESHOLD {
            let last_check = self.inner.last_health_check.read().await;
            if let Some(last) = *last_check {
                if last.elapsed().as_secs() < HEALTH_CHECK_INTERVAL_SECS {
                    return false;
                }
            }
            // Optimistic window: don't reset here — the next successful
            // call clears the breaker.
        }

        true
    }

    /// True while recent calls have all failed (breaker open), regardless of
    /// the optimism window. Callers that want certainty should follow up with
    /// [`probe`].
    pub async fn is_in_error_state(&self) -> bool {
        self.has_providers().await
            && self.inner.error_count.load(Ordering::Relaxed) >= ERROR_THRESHOLD
    }

    /// Issue one tiny live embedding to test provider health.
    ///
    /// Deliberately asymmetric (issue #54). A SUCCESS travels the normal
    /// success path: the provider-used callback fires and the breaker
    /// clears, so the job worker's recovery sweep can see the dependency
    /// come back. A FAILURE records NOTHING: no `error_count` increment,
    /// no `last_error`, no `on_provider_error` callback (the persisted
    /// counter that reached 71,958 on one tenant), no breaker arming. A
    /// probe is a question, not work: answering "still broken" must not
    /// deepen the very state the caller is asking about, or a health check
    /// run every 30 s would itself keep the provider looking worse.
    ///
    /// One request per credentialed provider, first success wins, no
    /// retries — this is a health check, not an attempt to get an
    /// embedding. Never call it on a hot path.
    pub async fn probe(&self) -> bool {
        self.probe_detailed().await.is_ok()
    }

    /// Issue one tiny live embedding to test provider health, returning the
    /// last failure message when every credentialed provider fails.
    ///
    /// Same asymmetric contract as [`probe`]: a success clears the breaker and
    /// fires `on_provider_used`, while a failure records nothing.
    pub async fn probe_detailed(&self) -> std::result::Result<(), String> {
        let providers = {
            let guard = self.inner.providers.read().await;
            guard.clone()
        };
        let mut last_error: Option<String> = None;
        let mut tried_any = false;
        for provider in providers.iter().filter(|p| p.has_credentials()) {
            tried_any = true;
            match self.call_provider_single(provider, PROBE_TEXT).await {
                Ok(_) => {
                    if !provider.id.is_empty() {
                        if let Some(callbacks) = &self.inner.callbacks {
                            callbacks.on_provider_used(&provider.id).await;
                        }
                    }
                    self.clear_error().await;
                    return Ok(());
                }
                Err(e) => {
                    let msg = e.to_string();
                    // Defence in depth: strip any `?key=...` query secret if
                    // an error message ever carried a URL.
                    let sanitized = match msg.find("?key=") {
                        Some(idx) => format!("{}?key=[redacted]", &msg[..idx]),
                        None => msg,
                    };
                    last_error = Some(sanitized);
                }
            }
        }
        if !tried_any {
            Err("No credentialed embedding provider configured".to_string())
        } else {
            Err(last_error.unwrap_or_else(|| "Embedding provider probe failed".to_string()))
        }
    }

    /// Last all-provider failure message and the consecutive failure count.
    pub async fn get_error_info(&self) -> Option<(String, u32)> {
        let error = self.inner.last_error.read().await;
        error
            .as_ref()
            .map(|msg| (msg.clone(), self.inner.error_count.load(Ordering::Relaxed)))
    }

    /// Record an all-provider failure into the breaker.
    async fn record_error(&self, error: &str) {
        {
            let mut last_error = self.inner.last_error.write().await;
            *last_error = Some(error.to_string());
        }
        self.inner.error_count.fetch_add(1, Ordering::Relaxed);
        let mut last_check = self.inner.last_health_check.write().await;
        *last_check = Some(Instant::now());
    }

    /// Fold an all-provider failure into the breaker and return it.
    ///
    /// A deterministic input rejection ([`Error::InvalidInput`]) is
    /// excluded: it is the item's fault, not the provider's, so it must
    /// not open the breaker that pauses every other caller's indexing
    /// (issue #53 — one oversized chunk paused unrelated projects).
    async fn record_all_provider_failure(&self, err: Error) -> Error {
        if !matches!(err, Error::InvalidInput(_)) {
            self.record_error(&err.to_string()).await;
        }
        err
    }

    /// Whether a per-provider failure should reach the error callback that
    /// persists provider error counters (issue #40). A deterministic input
    /// rejection is excluded for the same reason it skips the breaker: a
    /// healthy provider correctly refusing one bad input must not read as
    /// a broken provider (issue #53 — 71,958 recorded errors on one
    /// tenant were this single rejection repeated).
    fn counts_as_provider_error(error: &Error) -> bool {
        !matches!(error, Error::InvalidInput(_))
    }

    /// Clear the breaker after a successful call.
    async fn clear_error(&self) {
        if self.inner.error_count.swap(0, Ordering::Relaxed) > 0 {
            let mut last_error = self.inner.last_error.write().await;
            *last_error = None;
        }
    }

    /// Lazily initialize the service.
    async fn ensure_initialized(&self) -> Result<()> {
        let mut initialized = self.inner.initialized.write().await;
        if !*initialized {
            let providers = self.inner.providers.read().await;
            if providers.is_empty() {
                info!("Embedding service ready (placeholder mode)");
            } else {
                info!(
                    providers = ?providers.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
                    "Embedding service ready"
                );
            }
            *initialized = true;
        }
        Ok(())
    }

    /// Generate embeddings for multiple texts.
    pub async fn embed(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
        Ok(self.embed_with_usage(texts).await?.value)
    }

    /// Generate embeddings and return provider-reported token metadata when available.
    pub async fn embed_with_usage(
        &self,
        texts: Vec<String>,
    ) -> Result<EmbeddingOutput<Vec<Vec<f32>>>> {
        if texts.is_empty() {
            return Ok(EmbeddingOutput::placeholder(Vec::new()));
        }

        self.ensure_initialized().await?;

        let providers = {
            let guard = self.inner.providers.read().await;
            guard.clone()
        };

        // Use hash fallback if no providers
        if providers.is_empty() {
            debug!(
                count = texts.len(),
                "Generating hash-based placeholder embeddings"
            );
            let dim = *self.inner.dimension.read().await;
            return Ok(EmbeddingOutput::placeholder(
                texts.iter().map(|t| self.hash_embed(t, dim)).collect(),
            ));
        }

        debug!(count = texts.len(), "Generating API embeddings");

        // Try each provider with fallback
        let mut last_error = None;

        for provider in &providers {
            if !provider.has_credentials() {
                debug!(provider = %provider.name, "Skipping provider without credentials");
                continue;
            }

            match self.try_provider_batch(provider, &texts).await {
                Ok(output) => {
                    // Notify callback of successful use
                    if !provider.id.is_empty() {
                        if let Some(callbacks) = &self.inner.callbacks {
                            callbacks.on_provider_used(&provider.id).await;
                        }
                    }
                    self.clear_error().await;
                    return Ok(output);
                }
                Err(e) => {
                    warn!(
                        provider = %provider.name,
                        error = %e,
                        "Embedding provider failed, trying next"
                    );
                    if !provider.id.is_empty() && Self::counts_as_provider_error(&e) {
                        if let Some(callbacks) = &self.inner.callbacks {
                            callbacks
                                .on_provider_error(&provider.id, &e.to_string())
                                .await;
                        }
                    }
                    last_error = Some(e);
                }
            }
        }

        // When providers are configured but ALL fail, return error (don't use hash fallback)
        // This ensures indexing stops and waits for providers to come back online
        let err = last_error.unwrap_or(Error::AllProvidersFailed);
        Err(self.record_all_provider_failure(err).await)
    }

    /// Generate embedding for a single text.
    pub async fn embed_single(&self, text: &str) -> Result<Vec<f32>> {
        Ok(self.embed_single_with_usage(text).await?.value)
    }

    /// Generate one embedding and return provider-reported token metadata when available.
    pub async fn embed_single_with_usage(&self, text: &str) -> Result<EmbeddingOutput<Vec<f32>>> {
        self.ensure_initialized().await?;

        let providers = {
            let guard = self.inner.providers.read().await;
            guard.clone()
        };

        if providers.is_empty() {
            let dim = *self.inner.dimension.read().await;
            return Ok(EmbeddingOutput::placeholder(self.hash_embed(text, dim)));
        }

        let mut last_error = None;

        for provider in &providers {
            if !provider.has_credentials() {
                continue;
            }

            match self.try_provider_single(provider, text).await {
                Ok(output) => {
                    if !provider.id.is_empty() {
                        if let Some(callbacks) = &self.inner.callbacks {
                            callbacks.on_provider_used(&provider.id).await;
                        }
                    }
                    self.clear_error().await;
                    return Ok(output);
                }
                Err(e) => {
                    warn!(
                        provider = %provider.name,
                        error = %e,
                        "Embedding provider failed, trying next"
                    );
                    if !provider.id.is_empty() && Self::counts_as_provider_error(&e) {
                        if let Some(callbacks) = &self.inner.callbacks {
                            callbacks
                                .on_provider_error(&provider.id, &e.to_string())
                                .await;
                        }
                    }
                    last_error = Some(e);
                }
            }
        }

        // When providers are configured but ALL fail, return error
        let err = last_error.unwrap_or(Error::AllProvidersFailed);
        Err(self.record_all_provider_failure(err).await)
    }

    /// Generate embedding for a single text using search-priority ordering.
    ///
    /// This method uses `search_priority` to order providers, allowing fast local
    /// providers (e.g., Ollama) to be preferred for search queries while slower
    /// high-quality providers (e.g., OpenAI) are used for indexing.
    ///
    /// If no `search_priority` is set on providers, falls back to normal priority.
    pub async fn embed_single_for_search(&self, text: &str) -> Result<Vec<f32>> {
        Ok(self.embed_single_for_search_with_usage(text).await?.value)
    }

    /// Generate one search-priority embedding with provider usage metadata when available.
    pub async fn embed_single_for_search_with_usage(
        &self,
        text: &str,
    ) -> Result<EmbeddingOutput<Vec<f32>>> {
        self.ensure_initialized().await?;

        let mut providers = {
            let guard = self.inner.providers.read().await;
            guard.clone()
        };

        if providers.is_empty() {
            let dim = *self.inner.dimension.read().await;
            return Ok(EmbeddingOutput::placeholder(self.hash_embed(text, dim)));
        }

        // Sort by search_priority (falling back to priority if not set)
        providers.sort_by_key(|p| p.search_priority.unwrap_or(p.priority));

        let mut last_error = None;

        for provider in &providers {
            if !provider.has_credentials() {
                continue;
            }

            match self.try_provider_single(provider, text).await {
                Ok(output) => {
                    if !provider.id.is_empty() {
                        if let Some(callbacks) = &self.inner.callbacks {
                            callbacks.on_provider_used(&provider.id).await;
                        }
                    }
                    debug!(
                        provider = %provider.name,
                        search_priority = ?provider.search_priority,
                        "Search embedding generated"
                    );
                    self.clear_error().await;
                    return Ok(output);
                }
                Err(e) => {
                    warn!(
                        provider = %provider.name,
                        error = %e,
                        "Search embedding provider failed, trying next"
                    );
                    if !provider.id.is_empty() && Self::counts_as_provider_error(&e) {
                        if let Some(callbacks) = &self.inner.callbacks {
                            callbacks
                                .on_provider_error(&provider.id, &e.to_string())
                                .await;
                        }
                    }
                    last_error = Some(e);
                }
            }
        }

        // When providers are configured but ALL fail, return error
        let err = last_error.unwrap_or(Error::AllProvidersFailed);
        Err(self.record_all_provider_failure(err).await)
    }

    /// Generate embeddings in batches for large inputs.
    pub async fn embed_batch(
        &self,
        texts: Vec<String>,
        batch_size: usize,
    ) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let batch_size = batch_size.min(MAX_BATCH_SIZE);
        let mut all_embeddings = Vec::with_capacity(texts.len());

        for chunk in texts.chunks(batch_size) {
            let embeddings = self.embed(chunk.to_vec()).await?;
            all_embeddings.extend(embeddings);
        }

        Ok(all_embeddings)
    }

    /// Try a provider for batch embedding with retries.
    async fn try_provider_batch(
        &self,
        provider: &RuntimeEmbeddingProvider,
        texts: &[String],
    ) -> Result<EmbeddingOutput<Vec<Vec<f32>>>> {
        let mut delay = Duration::from_millis(RETRY_DELAY_MS);

        for attempt in 0..MAX_RETRIES {
            match self.call_provider_batch(provider, texts).await {
                Ok(embeddings) => return Ok(embeddings),
                Err(e) => {
                    if Self::is_retryable(&e) && attempt < MAX_RETRIES - 1 {
                        debug!(
                            provider = %provider.name,
                            attempt,
                            delay_ms = delay.as_millis(),
                            "Retrying after error"
                        );
                        sleep(delay).await;
                        delay *= 2;
                    } else {
                        return Err(e);
                    }
                }
            }
        }

        Err(Error::Internal("Max retries exceeded".to_string()))
    }

    /// Try a provider for single embedding with retries.
    async fn try_provider_single(
        &self,
        provider: &RuntimeEmbeddingProvider,
        text: &str,
    ) -> Result<EmbeddingOutput<Vec<f32>>> {
        let mut delay = Duration::from_millis(RETRY_DELAY_MS);

        for attempt in 0..MAX_RETRIES {
            match self.call_provider_single(provider, text).await {
                Ok(embedding) => return Ok(embedding),
                Err(e) => {
                    if Self::is_retryable(&e) && attempt < MAX_RETRIES - 1 {
                        debug!(
                            provider = %provider.name,
                            attempt,
                            delay_ms = delay.as_millis(),
                            "Retrying after error"
                        );
                        sleep(delay).await;
                        delay *= 2;
                    } else {
                        return Err(e);
                    }
                }
            }
        }

        Err(Error::Internal("Max retries exceeded".to_string()))
    }

    /// Call provider's batch embedding API.
    async fn call_provider_batch(
        &self,
        provider: &RuntimeEmbeddingProvider,
        texts: &[String],
    ) -> Result<EmbeddingOutput<Vec<Vec<f32>>>> {
        match provider.name.as_str() {
            "gemini" => self.call_gemini_batch(provider, texts).await,
            "openai" | "openrouter" => self.call_openai_batch(provider, texts).await,
            "ollama" => self.call_ollama_batch(provider, texts).await,
            _ => Err(Error::Internal(format!(
                "Unknown embedding provider: {}",
                provider.name
            ))),
        }
    }

    /// Call provider's single embedding API.
    async fn call_provider_single(
        &self,
        provider: &RuntimeEmbeddingProvider,
        text: &str,
    ) -> Result<EmbeddingOutput<Vec<f32>>> {
        match provider.name.as_str() {
            "gemini" => self.call_gemini_single(provider, text).await,
            "openai" | "openrouter" => self.call_openai_single(provider, text).await,
            "ollama" => self.call_ollama_single(provider, text).await,
            _ => Err(Error::Internal(format!(
                "Unknown embedding provider: {}",
                provider.name
            ))),
        }
    }

    /// Read and deserialise a JSON response with a size guard.
    ///
    /// Embedding responses are typically a few KB (vectors). 50 MB is generous.
    async fn read_json_response<T: serde::de::DeserializeOwned>(
        response: reqwest::Response,
        label: &str,
    ) -> Result<T> {
        const MAX_RESPONSE_BYTES: u64 = 50 * 1024 * 1024;
        if let Some(len) = response.content_length() {
            if len > MAX_RESPONSE_BYTES {
                return Err(Error::Internal(format!(
                    "{}: response too large ({} bytes, limit {})",
                    label, len, MAX_RESPONSE_BYTES
                )));
            }
        }
        let bytes = response.bytes().await.map_err(|e| {
            Error::Internal(format!(
                "{}: failed to read response: {}",
                label,
                e.without_url()
            ))
        })?;
        if bytes.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(Error::Internal(format!(
                "{}: response body too large ({} bytes, limit {})",
                label,
                bytes.len(),
                MAX_RESPONSE_BYTES
            )));
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| Error::Internal(format!("{}: failed to parse JSON: {}", label, e)))
    }

    /// Call Gemini embedding API for single text.
    async fn call_gemini_single(
        &self,
        provider: &RuntimeEmbeddingProvider,
        text: &str,
    ) -> Result<EmbeddingOutput<Vec<f32>>> {
        let auth_token = provider.auth_token().ok_or(Error::NoCredentials)?;

        let url = format!(
            "{}/models/{}:embedContent",
            provider.base_url.trim_end_matches('/'),
            provider.model
        );

        let dimension = provider
            .dimension
            .unwrap_or(*self.inner.dimension.read().await);
        let body = json!({
            "model": format!("models/{}", provider.model),
            "content": {
                "parts": [{"text": text}]
            },
            "outputDimensionality": dimension
        });

        let response = self
            .inner
            .client
            .post(&url)
            .header("x-goog-api-key", auth_token)
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::Internal(format!("Gemini request failed: {}", e.without_url())))?;

        let status = response.status();
        let resp: GeminiEmbedResponse = Self::read_json_response(response, "Gemini embed").await?;

        if let Some(error) = resp.error {
            let code = error.code.unwrap_or(status.as_u16() as i32);
            return Err(classify_provider_error(
                u16::try_from(code).unwrap_or(0),
                format!("Gemini error ({}): {}", code, error.message),
            ));
        }

        resp.embedding
            .map(|e| EmbeddingOutput::provider(e.values, EmbeddingTokenUsage::default()))
            .ok_or_else(|| Error::Internal("No embedding in Gemini response".to_string()))
    }

    /// Call Gemini batch embedding API.
    async fn call_gemini_batch(
        &self,
        provider: &RuntimeEmbeddingProvider,
        texts: &[String],
    ) -> Result<EmbeddingOutput<Vec<Vec<f32>>>> {
        let auth_token = provider.auth_token().ok_or(Error::NoCredentials)?;

        let url = format!(
            "{}/models/{}:batchEmbedContents",
            provider.base_url.trim_end_matches('/'),
            provider.model
        );

        let requests: Vec<_> = texts
            .iter()
            .map(|text| {
                json!({
                    "model": format!("models/{}", provider.model),
                    "content": {
                        "parts": [{"text": text}]
                    }
                })
            })
            .collect();

        let body = json!({ "requests": requests });

        let response = self
            .inner
            .client
            .post(&url)
            .header("x-goog-api-key", auth_token)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                Error::Internal(format!("Gemini batch request failed: {}", e.without_url()))
            })?;

        let status = response.status();
        let resp: GeminiBatchResponse =
            Self::read_json_response(response, "Gemini batch embed").await?;

        if let Some(error) = resp.error {
            let code = error.code.unwrap_or(status.as_u16() as i32);
            return Err(classify_provider_error(
                u16::try_from(code).unwrap_or(0),
                format!("Gemini batch error ({}): {}", code, error.message),
            ));
        }

        resp.embeddings
            .map(|embs| {
                EmbeddingOutput::provider(
                    embs.into_iter().map(|e| e.values).collect(),
                    EmbeddingTokenUsage::default(),
                )
            })
            .ok_or_else(|| Error::Internal("No embeddings in Gemini batch response".to_string()))
    }

    /// Call OpenAI embedding API for single text.
    async fn call_openai_single(
        &self,
        provider: &RuntimeEmbeddingProvider,
        text: &str,
    ) -> Result<EmbeddingOutput<Vec<f32>>> {
        let auth_token = provider.auth_token().ok_or(Error::NoCredentials)?;

        let url = format!("{}/embeddings", provider.base_url);
        let is_openrouter = provider.name == "openrouter";

        let mut body = json!({
            "model": provider.model,
            "input": text,
            "dimensions": 768
        });

        if is_openrouter {
            body["provider"] = json!({ "require_parameters": true });
        }

        let mut request = self
            .inner
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", auth_token));

        if is_openrouter {
            request = request.header("HTTP-Referer", "https://fold.dev");
        }

        let response = request
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::Internal(format!("OpenAI request failed: {}", e)))?;

        let status = response.status().as_u16();
        let resp: OpenAIEmbedResponse = Self::read_json_response(response, "OpenAI embed").await?;
        let usage = resp.usage.map(Into::into).unwrap_or_default();

        if let Some(error) = resp.error {
            return Err(classify_provider_error(
                status,
                format!("OpenAI error: {}", error.message),
            ));
        }

        resp.data
            .and_then(|d| d.into_iter().next())
            .map(|e| EmbeddingOutput::provider(e.embedding, usage))
            .ok_or_else(|| Error::Internal("No embedding in OpenAI response".to_string()))
    }

    /// Call OpenAI batch embedding API.
    async fn call_openai_batch(
        &self,
        provider: &RuntimeEmbeddingProvider,
        texts: &[String],
    ) -> Result<EmbeddingOutput<Vec<Vec<f32>>>> {
        let auth_token = provider.auth_token().ok_or(Error::NoCredentials)?;

        let url = format!("{}/embeddings", provider.base_url);
        let is_openrouter = provider.name == "openrouter";

        let mut body = json!({
            "model": provider.model,
            "input": texts,
            "dimensions": 768
        });

        if is_openrouter {
            body["provider"] = json!({ "require_parameters": true });
        }

        let mut request = self
            .inner
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", auth_token));

        if is_openrouter {
            request = request.header("HTTP-Referer", "https://fold.dev");
        }

        let response = request
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::Internal(format!("OpenAI batch request failed: {}", e)))?;

        let status = response.status().as_u16();
        let resp: OpenAIEmbedResponse =
            Self::read_json_response(response, "OpenAI batch embed").await?;
        let usage = resp.usage.map(Into::into).unwrap_or_default();

        if let Some(error) = resp.error {
            return Err(classify_provider_error(
                status,
                format!("OpenAI batch error: {}", error.message),
            ));
        }

        let mut data = resp
            .data
            .ok_or_else(|| Error::Internal("No embeddings in OpenAI batch response".to_string()))?;

        // Sort by index to ensure correct order
        data.sort_by_key(|e| e.index);

        Ok(EmbeddingOutput::provider(
            data.into_iter().map(|e| e.embedding).collect(),
            usage,
        ))
    }

    /// Call Ollama embedding API for a single text.
    async fn call_ollama_single(
        &self,
        provider: &RuntimeEmbeddingProvider,
        text: &str,
    ) -> Result<EmbeddingOutput<Vec<f32>>> {
        let url = format!("{}/api/embeddings", provider.base_url);

        let body = json!({
            "model": provider.model,
            "prompt": text
        });

        let response = self
            .inner
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::Internal(format!("Ollama request failed: {}", e)))?;

        let resp: OllamaEmbedResponse = Self::read_json_response(response, "Ollama embed").await?;

        if let Some(error) = resp.error {
            return Err(Error::Provider(format!("Ollama error: {}", error)));
        }

        let usage = EmbeddingTokenUsage {
            input_tokens: resp.prompt_eval_count,
            total_tokens: resp.prompt_eval_count,
        };
        resp.embedding
            .map(|embedding| EmbeddingOutput::provider(embedding, usage))
            .ok_or_else(|| Error::Internal("No embedding in Ollama response".to_string()))
    }

    /// Call Ollama batch embedding API (supports both batch and single requests).
    async fn call_ollama_batch(
        &self,
        provider: &RuntimeEmbeddingProvider,
        texts: &[String],
    ) -> Result<EmbeddingOutput<Vec<Vec<f32>>>> {
        // Use /api/embed (newer batch API) with `input` array
        let url = format!("{}/api/embed", provider.base_url);

        let body = json!({
            "model": provider.model,
            "input": texts
        });

        let response = self
            .inner
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::Internal(format!("Ollama batch request failed: {}", e)))?;

        let resp: OllamaBatchResponse =
            Self::read_json_response(response, "Ollama batch embed").await?;

        // Check for error field
        if let Some(error) = resp.error {
            return Err(Error::Provider(format!("Ollama error: {}", error)));
        }

        // /api/embed returns { "embeddings": [[...], [...], ...] }
        if let Some(embeddings) = resp.embeddings {
            let prompt_tokens = resp.prompt_eval_count;
            return Ok(EmbeddingOutput::provider(
                embeddings,
                EmbeddingTokenUsage {
                    input_tokens: prompt_tokens,
                    total_tokens: prompt_tokens,
                },
            ));
        }

        Err(Error::Internal(
            "No embeddings in Ollama response".to_string(),
        ))
    }

    /// Check if an error is retryable (rate limit, temporary failure).
    fn is_retryable(error: &Error) -> bool {
        // A deterministic input rejection never becomes valid by resending
        // the identical input (issue #53).
        if matches!(error, Error::InvalidInput(_)) {
            return false;
        }
        let msg = error.to_string().to_lowercase();
        msg.contains("rate")
            || msg.contains("limit")
            || msg.contains("429")
            || msg.contains("503")
            || msg.contains("timeout")
            || msg.contains("temporarily")
    }

    /// Generate a deterministic embedding from text using hashing.
    /// This is NOT semantic - just a fallback for development/testing.
    pub fn hash_embed(&self, text: &str, dim: usize) -> Vec<f32> {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut embedding = vec![0.0f32; dim];

        // Use multiple hash seeds to fill the embedding
        for i in 0..dim {
            let mut hasher = DefaultHasher::new();
            text.hash(&mut hasher);
            (i as u64).hash(&mut hasher);
            let hash = hasher.finish();

            // Convert to float in [-1, 1] range
            embedding[i] = ((hash as f64 / u64::MAX as f64) * 2.0 - 1.0) as f32;
        }

        // Normalize to unit length
        let norm: f32 = embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for x in &mut embedding {
                *x /= norm;
            }
        }

        embedding
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> EmbeddingConfig {
        EmbeddingConfig {
            providers: vec![],
            dimension: 768,
        }
    }

    #[test]
    fn test_hash_embed_deterministic() {
        let service = EmbeddingService::from_config(&test_config()).unwrap();

        let emb1 = service.hash_embed("test text", 768);
        let emb2 = service.hash_embed("test text", 768);

        assert_eq!(emb1, emb2);
        assert_eq!(emb1.len(), 768);
    }

    #[test]
    fn test_hash_embed_normalized() {
        let service = EmbeddingService::from_config(&test_config()).unwrap();

        let emb = service.hash_embed("test text", 768);
        let norm: f32 = emb.iter().map(|x| x * x).sum::<f32>().sqrt();

        // Should be approximately 1.0 (unit vector)
        assert!((norm - 1.0).abs() < 0.001);
    }

    #[tokio::test]
    async fn test_no_providers_uses_fallback() {
        let config = test_config();
        let service = EmbeddingService::from_config(&config).unwrap();

        assert!(!service.has_providers().await);
        assert_eq!(service.dimension().await, 768);
    }

    #[tokio::test]
    async fn test_embed_empty_returns_empty() {
        let service = EmbeddingService::from_config(&test_config()).unwrap();
        let result = service.embed(vec![]).await.unwrap();
        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn test_embed_uses_hash_fallback() {
        let service = EmbeddingService::from_config(&test_config()).unwrap();
        let texts = vec!["hello".to_string(), "world".to_string()];

        let result = service.embed(texts).await.unwrap();

        assert_eq!(result.len(), 2);
        assert_eq!(result[0].len(), 768);
        assert_eq!(result[1].len(), 768);
    }

    #[tokio::test]
    async fn hash_fallback_reports_no_provider_usage() {
        let service = EmbeddingService::from_config(&test_config()).unwrap();
        let output = service
            .embed_single_with_usage("local placeholder")
            .await
            .unwrap();

        assert!(!output.provider_used);
        assert_eq!(output.usage, EmbeddingTokenUsage::default());
    }

    #[test]
    fn openai_usage_metadata_is_preserved() {
        let response: OpenAIEmbedResponse = serde_json::from_str(
            r#"{
                "data": [{"embedding": [0.1, 0.2], "index": 0}],
                "usage": {"prompt_tokens": 7, "total_tokens": 7}
            }"#,
        )
        .unwrap();
        let usage: EmbeddingTokenUsage = response.usage.unwrap().into();

        assert_eq!(usage.input_tokens, Some(7));
        assert_eq!(usage.total_tokens, Some(7));
    }

    #[test]
    fn test_default_dimensions() {
        assert_eq!(default_dimension("gemini-embedding-001"), 768);
        assert_eq!(default_dimension("text-embedding-3-small"), 768); // Truncated via dimensions param
        assert_eq!(default_dimension("text-embedding-3-large"), 768); // Truncated via dimensions param
        assert_eq!(default_dimension("unknown-model"), 768);
    }

    #[test]
    fn test_default_endpoints() {
        assert_eq!(
            default_endpoint("gemini"),
            "https://generativelanguage.googleapis.com/v1beta"
        );
        assert_eq!(default_endpoint("openai"), "https://api.openai.com/v1");
        assert_eq!(
            default_endpoint("openrouter"),
            "https://openrouter.ai/api/v1"
        );
        assert_eq!(default_endpoint("ollama"), "http://localhost:11434");
    }

    #[test]
    fn test_default_models() {
        assert_eq!(default_model("gemini"), "gemini-embedding-001");
        assert_eq!(default_model("openai"), "text-embedding-3-small");
        assert_eq!(default_model("openrouter"), "openai/text-embedding-3-small");
        assert_eq!(default_model("ollama"), "nomic-embed-text:latest");
    }

    fn breaker_test_service() -> EmbeddingService {
        EmbeddingService::from_providers(
            vec![RuntimeEmbeddingProvider {
                id: "p1".to_string(),
                name: "gemini".to_string(),
                base_url: "http://localhost:1".to_string(),
                model: "gemini-embedding-001".to_string(),
                api_key: Some("key".to_string()),
                oauth_access_token: None,
                dimension: Some(768),
                priority: 1,
                search_priority: None,
            }],
            768,
            None,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn breaker_unavailable_without_providers() {
        let service = EmbeddingService::from_config(&test_config()).unwrap();
        assert!(!service.is_available().await);
        assert!(!service.is_in_error_state().await);
    }

    #[tokio::test]
    async fn breaker_opens_after_threshold_and_clears_on_success() {
        let service = breaker_test_service();
        assert!(service.is_available().await);

        for _ in 0..ERROR_THRESHOLD {
            service.record_error("provider down").await;
        }
        assert!(service.is_in_error_state().await);
        assert!(
            !service.is_available().await,
            "breaker must hold within the health-check interval"
        );
        let (msg, count) = service.get_error_info().await.unwrap();
        assert_eq!(msg, "provider down");
        assert_eq!(count, ERROR_THRESHOLD);

        service.clear_error().await;
        assert!(service.is_available().await);
        assert!(!service.is_in_error_state().await);
        assert!(service.get_error_info().await.is_none());
    }

    #[tokio::test]
    async fn breaker_stays_closed_below_threshold() {
        let service = breaker_test_service();
        for _ in 0..(ERROR_THRESHOLD - 1) {
            service.record_error("blip").await;
        }
        assert!(service.is_available().await);
        assert!(!service.is_in_error_state().await);
    }

    // ── Deterministic input rejections (issue #53) ──────────────────

    /// The exact rejection observed in production — OpenAI's 400 for an
    /// input over the model's 8,192-token limit — classifies as a per-item
    /// InvalidInput, by status and by message signature alone.
    #[test]
    fn observed_openai_token_limit_rejection_is_invalid_input() {
        let observed = "Invalid 'input': maximum context length is 8192 tokens";

        // Status 400: deterministic regardless of message.
        assert!(matches!(
            classify_provider_error(400, format!("OpenAI error: {}", observed)),
            Error::InvalidInput(_)
        ));

        // Inconclusive status (a proxy answering 200 with the upstream
        // error in the body): the stable message signature still catches it.
        assert!(matches!(
            classify_provider_error(200, format!("OpenAI error: {}", observed)),
            Error::InvalidInput(_)
        ));
        assert!(is_invalid_input_message(observed));
    }

    /// Outage-class answers keep their outage classification: auth, quota
    /// and server errors recover without the input changing, and an
    /// unknown answer defaults to outage (the conservative side — it
    /// pauses and retries instead of failing files).
    #[test]
    fn outage_class_statuses_stay_provider_errors() {
        for status in [401u16, 403, 408, 429, 500, 502, 503] {
            assert!(
                matches!(
                    classify_provider_error(status, "anything".to_string()),
                    Error::Provider(_)
                ),
                "status {status} must stay outage-class"
            );
        }
        // 429 stays outage-class even when the message mentions a limit.
        assert!(matches!(
            classify_provider_error(429, "maximum context length reached".to_string()),
            Error::Provider(_)
        ));
        // Unknown answer, no known signature: outage-class by default.
        assert!(matches!(
            classify_provider_error(200, "something unexpected".to_string()),
            Error::Provider(_)
        ));
        // Other deterministic rejections: 413 and 422.
        assert!(matches!(
            classify_provider_error(413, "payload too large".to_string()),
            Error::InvalidInput(_)
        ));
        assert!(matches!(
            classify_provider_error(422, "unprocessable".to_string()),
            Error::InvalidInput(_)
        ));
    }

    /// Resending an invalid input can never succeed, so the per-provider
    /// retry loop must not spend attempts on it.
    #[test]
    fn invalid_input_is_never_retryable() {
        assert!(!EmbeddingService::is_retryable(&Error::InvalidInput(
            "maximum context length is 8192 tokens".to_string()
        )));
        // Sanity: rate limits stay retryable.
        assert!(EmbeddingService::is_retryable(&Error::Provider(
            "429 rate limit".to_string()
        )));
    }

    /// One bad input must not open the breaker that pauses every other
    /// project's indexing (issue #53): the deterministic class bypasses
    /// record_error entirely, while real failures still count.
    #[tokio::test]
    async fn invalid_input_leaves_the_breaker_and_error_state_untouched() {
        let service = breaker_test_service();

        for _ in 0..ERROR_THRESHOLD {
            let err = service
                .record_all_provider_failure(Error::InvalidInput(
                    "Invalid 'input': maximum context length is 8192 tokens".to_string(),
                ))
                .await;
            assert!(
                matches!(err, Error::InvalidInput(_)),
                "error passes through"
            );
        }

        assert!(service.is_available().await);
        assert!(!service.is_in_error_state().await);
        assert!(service.get_error_info().await.is_none());

        // Contrast: the same number of outage-class failures opens it.
        for _ in 0..ERROR_THRESHOLD {
            service
                .record_all_provider_failure(Error::Provider("down".to_string()))
                .await;
        }
        assert!(service.is_in_error_state().await);
    }

    // ── Probe asymmetry (issue #54) ─────────────────────────────────

    /// Counts what the service reports about its providers.
    struct CountingCallbacks {
        used: Arc<AtomicU32>,
        errors: Arc<AtomicU32>,
    }

    #[async_trait::async_trait]
    impl EmbeddingCallbacks for CountingCallbacks {
        async fn on_provider_used(&self, _provider_id: &str) {
            self.used.fetch_add(1, Ordering::SeqCst);
        }
        async fn on_provider_error(&self, _provider_id: &str, _error: &str) {
            self.errors.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Minimal HTTP/1.1 embeddings endpoint on a raw socket: counts the
    /// requests it receives and answers each with a 200 vector or a 500.
    async fn serve_embeddings(
        listener: tokio::net::TcpListener,
        healthy: Arc<std::sync::atomic::AtomicBool>,
        hits: Arc<AtomicU32>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let Ok(n) = socket.read(&mut chunk).await else {
                    break;
                };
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
            hits.fetch_add(1, Ordering::SeqCst);
            let (status, body) = if healthy.load(Ordering::SeqCst) {
                (
                    "200 OK",
                    json!({"data": [{"embedding": vec![0.01_f32; 768], "index": 0}]}).to_string(),
                )
            } else {
                (
                    "500 Internal Server Error",
                    json!({"error": {"message": "upstream is down"}}).to_string(),
                )
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    }

    /// The probe's asymmetry, which the whole index guard rests on (issue
    /// #54): a FAILING probe records nothing at all — no breaker count, no
    /// last_error, no persisted provider-error callback — while a
    /// SUCCEEDING probe travels the normal success path and clears the
    /// breaker, which is what lets the worker's recovery sweep resume
    /// paused jobs.
    #[tokio::test]
    async fn probe_failure_records_nothing_and_probe_success_clears_the_breaker() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let healthy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hits = Arc::new(AtomicU32::new(0));
        let server = tokio::spawn(serve_embeddings(listener, healthy.clone(), hits.clone()));

        let used = Arc::new(AtomicU32::new(0));
        let errors = Arc::new(AtomicU32::new(0));
        let service = EmbeddingService::from_providers(
            vec![RuntimeEmbeddingProvider {
                id: "p1".to_string(),
                name: "openai".to_string(),
                base_url: format!("http://{address}"),
                model: "text-embedding-3-small".to_string(),
                api_key: Some("key".to_string()),
                oauth_access_token: None,
                dimension: Some(768),
                priority: 1,
                search_priority: None,
            }],
            768,
            Some(Arc::new(CountingCallbacks {
                used: used.clone(),
                errors: errors.clone(),
            })),
        )
        .unwrap();

        // Arm the breaker the way real work does: three all-provider
        // failures through the normal embed path.
        for _ in 0..ERROR_THRESHOLD {
            assert!(service.embed_single("real work").await.is_err());
        }
        assert!(service.is_in_error_state().await);
        let errors_after_work = errors.load(Ordering::SeqCst);
        assert!(errors_after_work > 0, "real failures still count");
        let (_, count_after_work) = service.get_error_info().await.unwrap();

        // A failing probe: one request, and nothing recorded anywhere.
        hits.store(0, Ordering::SeqCst);
        assert!(!service.probe().await);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "one request, no retries");
        assert_eq!(
            errors.load(Ordering::SeqCst),
            errors_after_work,
            "a failed probe must not touch the persisted provider error counter"
        );
        let (_, count_after_probe) = service.get_error_info().await.unwrap();
        assert_eq!(
            count_after_probe, count_after_work,
            "a failed probe must not increment the breaker"
        );

        // A succeeding probe clears the breaker through the success path.
        healthy.store(true, Ordering::SeqCst);
        let used_before = used.load(Ordering::SeqCst);
        assert!(service.probe().await);
        assert!(!service.is_in_error_state().await);
        assert!(service.is_available().await);
        assert!(service.get_error_info().await.is_none());
        assert_eq!(
            used.load(Ordering::SeqCst),
            used_before + 1,
            "a successful probe reports the provider as used"
        );

        server.abort();
    }

    /// With no credentialed provider there is nothing to ask, so the probe
    /// answers false rather than silently succeeding on a hash placeholder
    /// (issue #54: the guard must never read placeholder mode as health).
    #[tokio::test]
    async fn probe_without_providers_is_false() {
        let service = EmbeddingService::from_config(&test_config()).unwrap();
        assert!(!service.probe().await);
    }

    /// The persisted per-provider error counter (issue #40) is likewise
    /// spared: a healthy provider refusing one bad input must not read as
    /// broken. Everything else still counts.
    #[test]
    fn invalid_input_is_excluded_from_provider_error_callbacks() {
        assert!(!EmbeddingService::counts_as_provider_error(
            &Error::InvalidInput("too long".to_string())
        ));
        assert!(EmbeddingService::counts_as_provider_error(
            &Error::Provider("500".to_string())
        ));
        assert!(EmbeddingService::counts_as_provider_error(
            &Error::Internal("timeout".to_string())
        ));
    }

    #[tokio::test]
    async fn gemini_failed_calls_never_leak_api_key_in_errors() {
        // Bind and drop an ephemeral loopback listener so connections fail immediately.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);

        let secret = "p1m_canary_secret_must_never_appear_in_error";
        let service = EmbeddingService::from_providers(
            vec![RuntimeEmbeddingProvider {
                id: "p-gemini".to_string(),
                name: "gemini".to_string(),
                base_url: format!("http://{closed_addr}/gemini/v1beta"),
                model: "gemini-embedding-001".to_string(),
                api_key: Some(secret.to_string()),
                oauth_access_token: None,
                dimension: Some(768),
                priority: 1,
                search_priority: None,
            }],
            768,
            None,
        )
        .unwrap();

        let single_err = service.embed_single("hello").await.unwrap_err().to_string();
        assert!(
            !single_err.contains(secret),
            "single embed error leaked API key: {single_err}"
        );
        if let Some((last_err, _)) = service.get_error_info().await {
            assert!(
                !last_err.contains(secret),
                "breaker last_error leaked API key: {last_err}"
            );
        }

        let batch_err = service
            .embed(vec!["one".to_string(), "two".to_string()])
            .await
            .unwrap_err()
            .to_string();
        assert!(
            !batch_err.contains(secret),
            "batch embed error leaked API key: {batch_err}"
        );
        if let Some((last_err, _)) = service.get_error_info().await {
            assert!(
                !last_err.contains(secret),
                "breaker last_error after batch leaked API key: {last_err}"
            );
        }
    }
}
