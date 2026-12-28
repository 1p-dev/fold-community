//! Bridge module for fold-embeddings integration with fold-core.
//!
//! Wraps the standalone fold-embeddings crate and provides database integration
//! for provider management, OAuth tokens, and usage tracking.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use fold_embeddings::{
    default_dimension, default_endpoint, default_model, EmbeddingCallbacks,
    EmbeddingConfig as BaseEmbeddingConfig, EmbeddingOutput, EmbeddingProviderConfig,
    EmbeddingService as BaseEmbeddingService, RuntimeEmbeddingProvider,
};
use serde_json::json;
use tracing::{info, warn};

use crate::config::EmbeddingConfig;
use crate::db::{
    list_embedding_providers, list_enabled_embedding_providers,
    reconcile_embedding_provider_keys_from_env, record_embedding_provider_error,
    seed_embedding_providers_from_env, update_embedding_provider_last_used, BackgroundWriteGate,
    DbPool, EmbeddingProviderRow, NewProjectTokenUsage, ProjectTokenUsageKind,
    ProjectTokenUsageOperation, QueuedWriteSlot,
};
use crate::error::{Error, Result};

use super::token_usage::{estimate_tokens, normalize_token_usage, ReportedTokenUsage};

/// Bounded retry backoff for background search token usage accounting when
/// SQLite stays locked past the pool's `busy_timeout`.
const SEARCH_USAGE_RETRY_DELAYS: &[Duration] = &[
    Duration::from_millis(100),
    Duration::from_millis(500),
    Duration::from_millis(1_500),
];

fn is_sqlite_busy_or_locked(error: &Error) -> bool {
    match error {
        Error::Database(sqlx::Error::PoolTimedOut) => true,
        Error::Database(sqlx::Error::Database(db_err)) => {
            let msg = db_err.message().to_ascii_lowercase();
            matches!(
                db_err.code().as_deref(),
                Some("5" | "6" | "261" | "262" | "517")
            ) || msg.contains("database is locked")
                || msg.contains("database table is locked")
                || msg.contains("database is busy")
        }
        _ => false,
    }
}

/// Database-backed callbacks for the embedding service.
struct DbCallbacks {
    db: DbPool,
    bg_write_gate: BackgroundWriteGate,
}

#[async_trait::async_trait]
impl EmbeddingCallbacks for DbCallbacks {
    async fn on_provider_used(&self, provider_id: &str) {
        // Idempotent timestamp update: drop if the background write gate is busy.
        let Some(permit) = self.bg_write_gate.try_acquire_owned() else {
            return;
        };
        let db = self.db.clone();
        let provider_id = provider_id.to_string();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = update_embedding_provider_last_used(&db, &provider_id).await {
                warn!(
                    %error,
                    provider_id = %provider_id,
                    "Failed to update embedding provider last_used_at"
                );
            }
        });
    }

    async fn on_provider_error(&self, provider_id: &str, error: &str) {
        // Persist per-provider failure counters in the background so provider
        // fallback never stalls behind an active SQLite write lock (issue #40).
        let Some(slot) = self.bg_write_gate.try_reserve_queued() else {
            warn!(
                provider_id,
                "Background write queue full; dropping embedding provider error update"
            );
            return;
        };
        let db = self.db.clone();
        let provider_id = provider_id.to_string();
        let error_msg = error.to_string();
        tokio::spawn(async move {
            let Some(_permit) = slot.acquire().await else {
                return;
            };
            if let Err(err) = record_embedding_provider_error(&db, &provider_id, &error_msg).await {
                warn!(
                    error = %err,
                    provider_id = %provider_id,
                    "Failed to record embedding provider error"
                );
            }
        });
    }
}

/// Convert a database provider row to a runtime provider.
fn row_to_runtime_provider(row: EmbeddingProviderRow) -> RuntimeEmbeddingProvider {
    let config = row.config_json().unwrap_or(json!({}));

    RuntimeEmbeddingProvider {
        id: row.id,
        name: row.name.clone(),
        base_url: config
            .get("endpoint")
            .and_then(|e| e.as_str())
            .map(|e| e.trim().trim_end_matches('/'))
            .filter(|e| !e.is_empty())
            .map(String::from)
            .unwrap_or_else(|| default_endpoint(&row.name)),
        model: config
            .get("model")
            .and_then(|m| m.as_str())
            .map(String::from)
            .unwrap_or_else(|| default_model(&row.name)),
        api_key: row.api_key,
        oauth_access_token: row.oauth_access_token,
        dimension: config
            .get("dimension")
            .and_then(|d| d.as_u64())
            .map(|d| d as usize),
        priority: row.priority,
        search_priority: config
            .get("search_priority")
            .and_then(|p| p.as_i64())
            .map(|p| p as i32),
    }
}

/// Service for generating text embeddings with multi-provider fallback.
///
/// This is a wrapper around `fold_embeddings::EmbeddingService` that adds
/// database integration for provider management.
#[derive(Clone)]
pub struct EmbeddingService {
    inner: BaseEmbeddingService,
    db: Option<DbPool>,
    bg_write_gate: BackgroundWriteGate,
}

impl EmbeddingService {
    /// Create a new embedding service with database-backed providers.
    ///
    /// On first run, seeds providers from environment variables.
    pub async fn new(db: DbPool, config: &EmbeddingConfig) -> Result<Self> {
        // Reconcile stored API keys/endpoints with the environment AND seed any
        // newly configured env providers on every startup (issue #40). Existing
        // rows keep their API-set enabled/priority/model; OAuth rows and
        // API-created rows absent from env are left alone.
        match reconcile_embedding_provider_keys_from_env(&db, &config.providers).await {
            Ok(0) => {}
            Ok(n) => info!(
                reconciled = n,
                "Embedding providers reconciled/seeded from environment"
            ),
            Err(e) => warn!(error = %e, "Failed to reconcile embedding providers from env"),
        }

        // Load enabled providers from database. Only fall back to bulk env
        // seeding if the table is completely empty (e.g. reconcile above
        // failed); never re-enable rows the operator explicitly disabled.
        let db_providers = list_enabled_embedding_providers(&db).await?;

        let (providers, dimension) = if db_providers.is_empty()
            && !config.providers.is_empty()
            && list_embedding_providers(&db).await?.is_empty()
        {
            info!("Seeding embedding providers from environment variables");
            seed_embedding_providers_from_env(&db, &config.providers).await?;
            let seeded = list_enabled_embedding_providers(&db).await?;
            let providers: Vec<RuntimeEmbeddingProvider> =
                seeded.into_iter().map(row_to_runtime_provider).collect();

            let dim = providers
                .first()
                .and_then(|p| p.dimension.or_else(|| Some(default_dimension(&p.model))))
                .unwrap_or(config.dimension);

            (providers, dim)
        } else {
            let providers: Vec<RuntimeEmbeddingProvider> = db_providers
                .into_iter()
                .map(row_to_runtime_provider)
                .collect();

            let dim = providers
                .first()
                .and_then(|p| p.dimension.or_else(|| Some(default_dimension(&p.model))))
                .unwrap_or(config.dimension);

            (providers, dim)
        };

        if providers.is_empty() {
            warn!(
                dimension = dimension,
                "No embedding providers configured - using hash-based placeholders"
            );
        } else {
            info!(
                providers = ?providers.iter().map(|p| &p.name).collect::<Vec<_>>(),
                dimension = dimension,
                "Embedding service initialized from database"
            );
        }

        let bg_write_gate = BackgroundWriteGate::default();
        let callbacks: Option<Arc<dyn EmbeddingCallbacks>> = Some(Arc::new(DbCallbacks {
            db: db.clone(),
            bg_write_gate: bg_write_gate.clone(),
        }));

        let inner = BaseEmbeddingService::from_providers(providers, dimension, callbacks)
            .map_err(|e| Error::Internal(e.to_string()))?;

        Ok(Self {
            inner,
            db: Some(db),
            bg_write_gate,
        })
    }

    /// Record usage into `db`, as a service built by [`Self::new`] does,
    /// for tests that build theirs from config.
    #[cfg(test)]
    pub(crate) fn with_usage_db(mut self, db: DbPool) -> Self {
        self.db = Some(db);
        self
    }

    /// Create embedding service from config only (for backwards compatibility).
    pub fn from_config(config: &EmbeddingConfig) -> Result<Self> {
        let base_config = BaseEmbeddingConfig {
            providers: config
                .providers
                .iter()
                .map(|p| EmbeddingProviderConfig {
                    name: p.name.clone(),
                    base_url: p.base_url.clone(),
                    model: p.model.clone(),
                    api_key: p.api_key.clone(),
                    priority: p.priority,
                    search_priority: p.search_priority,
                })
                .collect(),
            dimension: config.dimension,
        };

        let inner = BaseEmbeddingService::from_config(&base_config)
            .map_err(|e| Error::Internal(e.to_string()))?;

        Ok(Self {
            inner,
            db: None,
            bg_write_gate: BackgroundWriteGate::default(),
        })
    }

    /// Shared single-writer gate for background SQLite bookkeeping writes so
    /// queued writes occupy at most one pool connection and never starve
    /// concurrent WAL readers.
    pub(crate) fn background_write_gate(&self) -> BackgroundWriteGate {
        self.bg_write_gate.clone()
    }

    /// Reload providers from the database.
    pub async fn refresh_providers(&self) -> Result<()> {
        let db = self
            .db
            .as_ref()
            .ok_or_else(|| Error::Internal("No database connection".to_string()))?;

        let db_providers = list_enabled_embedding_providers(db).await?;
        let providers: Vec<RuntimeEmbeddingProvider> = db_providers
            .into_iter()
            .map(row_to_runtime_provider)
            .collect();

        info!(
            providers = ?providers.iter().map(|p| &p.name).collect::<Vec<_>>(),
            "Refreshed embedding providers from database"
        );

        self.inner.set_providers(providers).await;

        Ok(())
    }

    /// Get the embedding dimension.
    pub async fn dimension(&self) -> usize {
        self.inner.dimension().await
    }

    /// Get provider names in priority order.
    pub async fn providers(&self) -> Vec<String> {
        self.inner.providers().await
    }

    /// Check if real embedding providers are available.
    pub async fn has_providers(&self) -> bool {
        self.inner.has_providers().await
    }

    /// Check if the embedding service is currently usable: providers are
    /// configured and the failure breaker is not open. Turns optimistic
    /// periodically while open so a real call can act as the probe.
    pub async fn is_available(&self) -> bool {
        self.inner.is_available().await
    }

    /// True while recent embedding calls have all failed (breaker open).
    pub async fn is_in_error_state(&self) -> bool {
        self.inner.is_in_error_state().await
    }

    /// Issue one tiny live embedding to test provider health. Success resets
    /// the breaker. Only for availability checks, never hot paths.
    pub async fn probe(&self) -> bool {
        self.inner.probe().await
    }

    /// Issue one tiny live embedding to test provider health, returning the
    /// failure reason when all credentialed providers fail.
    pub async fn probe_detailed(&self) -> std::result::Result<(), String> {
        self.inner.probe_detailed().await
    }

    /// Last all-provider failure message and consecutive failure count.
    pub async fn get_error_info(&self) -> Option<(String, u32)> {
        self.inner.get_error_info().await
    }

    /// Map an embedding-service failure onto fold-core's error classes.
    ///
    /// The inner service only errors after every configured provider
    /// failed. For outages (transport failures, 5xx, 429/quota, bad
    /// credentials) that means the dependency is down — a state that
    /// recovers, so callers pause and retry rather than recording
    /// permanent failures: `EmbeddingUnavailable`.
    ///
    /// A deterministic input rejection (`fold_embeddings::Error::
    /// InvalidInput`: a 400-class answer or a provider-stable
    /// invalid-input message, classified at the provider call sites where
    /// the HTTP status survives) is not an outage — the same text fails
    /// the same way on every attempt, so waiting for recovery, tripping
    /// the breaker and pausing the job can only loop forever (issue #53).
    /// It maps to the per-item `Embedding` class instead: the indexer
    /// records `index_failed` for the file (failure_stage "embedding")
    /// and the pass continues.
    fn classify(e: fold_embeddings::Error) -> Error {
        match &e {
            fold_embeddings::Error::InvalidInput(_) => Error::Embedding(e.to_string()),
            _ => Error::EmbeddingUnavailable(e.to_string()),
        }
    }

    /// Generate embeddings for multiple texts.
    pub async fn embed(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
        self.inner.embed(texts).await.map_err(Self::classify)
    }

    /// Generate embeddings and attribute the successful provider call to one project.
    pub async fn embed_for_project(
        &self,
        project_id: &str,
        texts: Vec<String>,
    ) -> Result<Vec<Vec<f32>>> {
        Self::validate_project_id(project_id)?;
        let estimated_input = texts.iter().fold(0_i64, |total, text| {
            total.saturating_add(estimate_tokens(text))
        });
        let output = self
            .inner
            .embed_with_usage(texts)
            .await
            .map_err(Self::classify)?;
        Ok(self
            .record_scoped_usage(
                project_id,
                None,
                ProjectTokenUsageOperation::Other,
                estimated_input,
                output,
            )
            .await)
    }

    /// Generate embedding for a single text.
    pub async fn embed_single(&self, text: &str) -> Result<Vec<f32>> {
        self.inner.embed_single(text).await.map_err(Self::classify)
    }

    /// Generate one embedding and attribute the successful provider call to one project.
    pub async fn embed_single_for_project(&self, project_id: &str, text: &str) -> Result<Vec<f32>> {
        Self::validate_project_id(project_id)?;
        let output = self
            .inner
            .embed_single_with_usage(text)
            .await
            .map_err(Self::classify)?;
        Ok(self
            .record_scoped_usage(
                project_id,
                None,
                ProjectTokenUsageOperation::Other,
                estimate_tokens(text),
                output,
            )
            .await)
    }

    /// Generate one indexing embedding and add its usage to the durable job total.
    pub async fn embed_single_for_indexing_job(
        &self,
        project_id: &str,
        job_id: &str,
        text: &str,
    ) -> Result<Vec<f32>> {
        Self::validate_project_id(project_id)?;
        if job_id.trim().is_empty() {
            return Err(Error::InvalidInput(
                "A job ID is required for indexing token accounting".to_string(),
            ));
        }
        let output = self
            .inner
            .embed_single_with_usage(text)
            .await
            .map_err(Self::classify)?;
        Ok(self
            .record_scoped_usage(
                project_id,
                Some(job_id),
                ProjectTokenUsageOperation::Indexing,
                estimate_tokens(text),
                output,
            )
            .await)
    }

    /// Generate embedding for a single text using search-priority ordering.
    ///
    /// Uses `search_priority` to prefer fast local providers for search queries.
    pub async fn embed_single_for_search(&self, text: &str) -> Result<Vec<f32>> {
        self.inner
            .embed_single_for_search(text)
            .await
            .map_err(Self::classify)
    }

    /// Generate one search embedding and attribute it to one canonical project ID.
    ///
    /// Search token accounting is dispatched in the background with bounded
    /// retry so searches never stall behind an active SQLite write lock.
    pub async fn embed_single_for_search_for_project(
        &self,
        project_id: &str,
        text: &str,
    ) -> Result<Vec<f32>> {
        Self::validate_project_id(project_id)?;
        let output = self
            .inner
            .embed_single_for_search_with_usage(text)
            .await
            .map_err(Self::classify)?;
        Ok(self.spawn_search_usage(project_id, estimate_tokens(text), output))
    }

    /// Generate embeddings in batches for large inputs.
    pub async fn embed_batch(
        &self,
        texts: Vec<String>,
        batch_size: usize,
    ) -> Result<Vec<Vec<f32>>> {
        self.inner
            .embed_batch(texts, batch_size)
            .await
            .map_err(Self::classify)
    }

    /// Generate bounded batches and record each successful provider request once.
    pub async fn embed_batch_for_project(
        &self,
        project_id: &str,
        texts: Vec<String>,
        batch_size: usize,
    ) -> Result<Vec<Vec<f32>>> {
        Self::validate_project_id(project_id)?;
        let batch_size = batch_size.clamp(1, 100);
        let mut embeddings = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(batch_size) {
            embeddings.extend(self.embed_for_project(project_id, chunk.to_vec()).await?);
        }
        Ok(embeddings)
    }

    fn validate_project_id(project_id: &str) -> Result<()> {
        if project_id.trim().is_empty() {
            Err(Error::InvalidInput(
                "A canonical project ID is required for token accounting".to_string(),
            ))
        } else {
            Ok(())
        }
    }

    fn spawn_search_usage<T>(
        &self,
        project_id: &str,
        estimated_input: i64,
        output: EmbeddingOutput<T>,
    ) -> T {
        if output.provider_used {
            if let Some(db) = self.db.clone() {
                let usage = normalize_token_usage(
                    estimated_input,
                    0,
                    ReportedTokenUsage {
                        input_tokens: output.usage.input_tokens,
                        output_tokens: Some(0),
                        total_tokens: output.usage.total_tokens,
                    },
                );
                let Some(slot) = self.bg_write_gate.try_reserve_queued() else {
                    warn!(
                        project_id,
                        total_tokens = usage.total_tokens,
                        "Background write queue full; dropping search token usage event"
                    );
                    return output.value;
                };
                let project_id = project_id.to_string();
                let recorded_at = Utc::now();
                tokio::spawn(async move {
                    record_search_usage_with_retry(
                        db,
                        slot,
                        project_id,
                        usage.input_tokens,
                        usage.output_tokens,
                        usage.total_tokens,
                        usage.estimated,
                        recorded_at,
                    )
                    .await;
                });
            }
        }
        output.value
    }

    async fn record_scoped_usage<T>(
        &self,
        project_id: &str,
        job_id: Option<&str>,
        operation: ProjectTokenUsageOperation,
        estimated_input: i64,
        output: EmbeddingOutput<T>,
    ) -> T {
        if output.provider_used {
            if let Some(db) = self.db.as_ref() {
                let usage = normalize_token_usage(
                    estimated_input,
                    0,
                    ReportedTokenUsage {
                        input_tokens: output.usage.input_tokens,
                        output_tokens: Some(0),
                        total_tokens: output.usage.total_tokens,
                    },
                );
                if let Err(error) = crate::db::record_project_token_usage(
                    db,
                    NewProjectTokenUsage {
                        project_id,
                        kind: ProjectTokenUsageKind::Semantic,
                        operation,
                        job_id,
                        llm_provider_id: None,
                        input_tokens: usage.input_tokens,
                        output_tokens: usage.output_tokens,
                        total_tokens: usage.total_tokens,
                        estimated: usage.estimated,
                        recorded_at: Utc::now(),
                    },
                )
                .await
                {
                    warn!(%error, project_id, "Failed to record project semantic token usage");
                }
            }
        }
        output.value
    }
}

#[allow(clippy::too_many_arguments)]
async fn record_search_usage_with_retry(
    db: DbPool,
    slot: QueuedWriteSlot,
    project_id: String,
    input_tokens: i64,
    output_tokens: i64,
    total_tokens: i64,
    estimated: bool,
    recorded_at: DateTime<Utc>,
) {
    for attempt in 0..=SEARCH_USAGE_RETRY_DELAYS.len() {
        let result = {
            let Some(_permit) = slot.acquire().await else {
                return;
            };
            crate::db::record_project_token_usage(
                &db,
                NewProjectTokenUsage {
                    project_id: &project_id,
                    kind: ProjectTokenUsageKind::Semantic,
                    operation: ProjectTokenUsageOperation::Search,
                    job_id: None,
                    llm_provider_id: None,
                    input_tokens,
                    output_tokens,
                    total_tokens,
                    estimated,
                    recorded_at,
                },
            )
            .await
        };

        match result {
            Ok(()) => return,
            Err(error)
                if is_sqlite_busy_or_locked(&error)
                    && attempt < SEARCH_USAGE_RETRY_DELAYS.len() =>
            {
                tokio::time::sleep(SEARCH_USAGE_RETRY_DELAYS[attempt]).await;
            }
            Err(error) => {
                warn!(
                    %error,
                    project_id = %project_id,
                    attempts = attempt + 1,
                    "Failed to record project semantic token usage"
                );
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EmbeddingConfig;

    fn test_config() -> EmbeddingConfig {
        EmbeddingConfig {
            providers: vec![],
            dimension: 768,
        }
    }

    #[tokio::test]
    async fn test_from_config_no_providers() {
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
    async fn keyless_boot_with_empty_env_seeds_nothing_and_later_env_providers_seed_on_restart() {
        use std::collections::HashMap;

        let pool = crate::db::init_pool(":memory:").await.unwrap();
        crate::db::migrate(&pool).await.unwrap();

        // 1. Keyless first boot with empty env vars (as compose files often pass).
        let empty_env = HashMap::from([
            ("OPENROUTER_API_KEY", ""),
            ("GOOGLE_API_KEY", "  "),
            ("OLLAMA_URL", ""),
        ]);
        let empty_cfg = crate::config::Config::parse_embedding_config_from_lookup(|k| {
            empty_env.get(k).map(ToString::to_string)
        });
        let svc1 = EmbeddingService::new(pool.clone(), &empty_cfg)
            .await
            .unwrap();
        assert!(!svc1.has_providers().await);
        assert!(crate::db::list_embedding_providers(&pool)
            .await
            .unwrap()
            .is_empty());

        // 2. Adding OLLAMA_URL on a subsequent boot when no embedder is enabled seeds ollama.
        let ollama_env = HashMap::from([
            ("OPENROUTER_API_KEY", ""),
            ("OLLAMA_URL", "http://127.0.0.1:11434"),
        ]);
        let ollama_cfg = crate::config::Config::parse_embedding_config_from_lookup(|k| {
            ollama_env.get(k).map(ToString::to_string)
        });
        let svc2 = EmbeddingService::new(pool.clone(), &ollama_cfg)
            .await
            .unwrap();
        assert!(svc2.has_providers().await);
        assert_eq!(svc2.providers().await, vec!["ollama".to_string()]);

        // 3. Adding GOOGLE_API_KEY while ollama is already enabled must NOT seed gemini
        // (would otherwise silently switch indexing to a different vector space).
        let both_env = HashMap::from([
            ("GOOGLE_API_KEY", "g-key"),
            ("OLLAMA_URL", "http://127.0.0.1:11434"),
        ]);
        let both_cfg = crate::config::Config::parse_embedding_config_from_lookup(|k| {
            both_env.get(k).map(ToString::to_string)
        });
        let svc3 = EmbeddingService::new(pool.clone(), &both_cfg)
            .await
            .unwrap();
        assert_eq!(svc3.providers().await, vec!["ollama".to_string()]);

        // 4. Operator disables ollama via API (e.g. --switch-embedding-provider) and restarts
        // with GOOGLE_API_KEY: ollama stays disabled and gemini is now seeded and active.
        let ollama_row = crate::db::get_embedding_provider_by_name(&pool, "ollama")
            .await
            .unwrap()
            .unwrap();
        crate::db::update_embedding_provider(
            &pool,
            &ollama_row.id,
            crate::db::UpdateEmbeddingProvider {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let svc4 = EmbeddingService::new(pool.clone(), &both_cfg)
            .await
            .unwrap();
        assert_eq!(svc4.providers().await, vec!["gemini".to_string()]);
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

    /// Issue #53: only a deterministic input rejection becomes the
    /// per-item Embedding error the indexer marks the file failed with
    /// (failure_stage "embedding"); every other failure keeps the
    /// transient EmbeddingUnavailable contract (pause and retry).
    #[test]
    fn deterministic_rejection_is_per_item_everything_else_is_outage() {
        let rejected = EmbeddingService::classify(fold_embeddings::Error::InvalidInput(
            "OpenAI error: Invalid 'input': maximum context length is 8192 tokens".to_string(),
        ));
        assert!(matches!(rejected, Error::Embedding(_)), "{rejected:?}");

        for outage in [
            fold_embeddings::Error::Provider("500".to_string()),
            fold_embeddings::Error::Internal("request failed".to_string()),
            fold_embeddings::Error::NoCredentials,
            fold_embeddings::Error::AllProvidersFailed,
        ] {
            let mapped = EmbeddingService::classify(outage);
            assert!(
                matches!(mapped, Error::EmbeddingUnavailable(_)),
                "{mapped:?}"
            );
        }
    }

    #[tokio::test]
    async fn scoped_embedding_requires_a_project_id_before_work_starts() {
        let service = EmbeddingService::from_config(&test_config()).unwrap();
        let error = service
            .embed_single_for_project("", "must not be embedded")
            .await
            .unwrap_err();

        assert!(matches!(error, Error::InvalidInput(_)));
    }

    #[tokio::test]
    async fn startup_reconcile_moves_gemini_endpoint_to_proxy_and_back_and_routes_calls() {
        use axum::{
            extract::State,
            http::{HeaderMap, Uri},
            routing::post,
            Json, Router,
        };
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        type CapturedCall = (String, Option<String>, Option<String>);
        type CapturedCalls = Arc<Mutex<Vec<CapturedCall>>>;

        let captured: CapturedCalls = Arc::new(Mutex::new(Vec::new()));
        // Use fallback on Uri::path() because Axum 0.7 treats `:suffix` segments as path params.
        let app = Router::new()
            .fallback(post(
                |State(log): State<CapturedCalls>, uri: Uri, headers: HeaderMap| async move {
                    let path = uri.path().to_string();
                    let key_header = headers
                        .get("x-goog-api-key")
                        .and_then(|v| v.to_str().ok())
                        .map(ToString::to_string);
                    log.lock().unwrap().push((
                        path.clone(),
                        uri.query().map(ToString::to_string),
                        key_header,
                    ));
                    if path == "/gemini/v1beta/models/gemini-embedding-001:embedContent" {
                        Json(serde_json::json!({
                            "embedding": { "values": vec![0.1_f32; 768] }
                        }))
                    } else if path
                        == "/gemini/v1beta/models/gemini-embedding-001:batchEmbedContents"
                    {
                        Json(serde_json::json!({
                            "embeddings": [
                                { "values": vec![0.1_f32; 768] },
                                { "values": vec![0.2_f32; 768] }
                            ]
                        }))
                    } else {
                        panic!("unexpected proxy path: {path}");
                    }
                },
            ))
            .with_state(captured.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let pool = crate::db::init_pool(":memory:").await.unwrap();
        crate::db::migrate(&pool).await.unwrap();

        // 1. Initial boot without GEMINI_EMBEDDING_BASE_URL seeds the default endpoint.
        let initial_env = HashMap::from([("GOOGLE_API_KEY", "shared-google-key")]);
        let initial_cfg = crate::config::Config::parse_embedding_config_from_lookup(|k| {
            initial_env.get(k).map(ToString::to_string)
        });
        let _svc1 = EmbeddingService::new(pool.clone(), &initial_cfg)
            .await
            .unwrap();
        let row = crate::db::get_embedding_provider_by_name(&pool, "gemini")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.api_key.as_deref(), Some("shared-google-key"));
        assert_eq!(
            row.endpoint().as_deref(),
            Some(crate::config::DEFAULT_GEMINI_EMBEDDING_BASE_URL)
        );

        // 2. Restart with GEMINI_EMBEDDING_BASE_URL pointing at the proxy + derived key.
        let proxy_base = format!("http://{addr}/gemini/v1beta");
        let proxy_env = HashMap::from([
            ("GOOGLE_API_KEY", "p1m_derived_tenant_key"),
            ("GEMINI_EMBEDDING_BASE_URL", proxy_base.as_str()),
        ]);
        let proxy_cfg = crate::config::Config::parse_embedding_config_from_lookup(|k| {
            proxy_env.get(k).map(ToString::to_string)
        });
        let svc2 = EmbeddingService::new(pool.clone(), &proxy_cfg)
            .await
            .unwrap();
        let row = crate::db::get_embedding_provider_by_name(&pool, "gemini")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.api_key.as_deref(), Some("p1m_derived_tenant_key"));
        assert_eq!(row.endpoint().as_deref(), Some(proxy_base.as_str()));

        // Live single + batch calls must hit the proxy with x-goog-api-key header and no URL query key.
        let single = svc2.embed_single("hello").await.unwrap();
        assert_eq!(single.len(), 768);
        let batch = svc2
            .embed(vec!["one".to_string(), "two".to_string()])
            .await
            .unwrap();
        assert_eq!(batch.len(), 2);
        {
            let calls = captured.lock().unwrap();
            assert_eq!(
                calls.as_slice(),
                &[
                    (
                        "/gemini/v1beta/models/gemini-embedding-001:embedContent".to_string(),
                        None,
                        Some("p1m_derived_tenant_key".to_string())
                    ),
                    (
                        "/gemini/v1beta/models/gemini-embedding-001:batchEmbedContents".to_string(),
                        None,
                        Some("p1m_derived_tenant_key".to_string())
                    ),
                ]
            );
        }

        // 3. Restart with GEMINI_EMBEDDING_BASE_URL unset moves the stored row back to default.
        let reverted_env = HashMap::from([("GOOGLE_API_KEY", "shared-google-key")]);
        let reverted_cfg = crate::config::Config::parse_embedding_config_from_lookup(|k| {
            reverted_env.get(k).map(ToString::to_string)
        });
        let _svc3 = EmbeddingService::new(pool.clone(), &reverted_cfg)
            .await
            .unwrap();
        let row = crate::db::get_embedding_provider_by_name(&pool, "gemini")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.api_key.as_deref(), Some("shared-google-key"));
        assert_eq!(
            row.endpoint().as_deref(),
            Some(crate::config::DEFAULT_GEMINI_EMBEDDING_BASE_URL)
        );
        let runtime = row_to_runtime_provider(row);
        assert_eq!(
            runtime.base_url,
            crate::config::DEFAULT_GEMINI_EMBEDDING_BASE_URL
        );

        server_handle.abort();
    }
}
