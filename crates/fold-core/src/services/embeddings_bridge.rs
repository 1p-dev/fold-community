//! Bridge module for fold-embeddings integration with fold-core.
//!
//! Wraps the standalone fold-embeddings crate and provides database integration
//! for provider management, OAuth tokens, and usage tracking.

use std::sync::Arc;

use chrono::Utc;
use fold_embeddings::{
    default_dimension, default_endpoint, default_model, EmbeddingCallbacks,
    EmbeddingConfig as BaseEmbeddingConfig, EmbeddingOutput, EmbeddingProviderConfig,
    EmbeddingService as BaseEmbeddingService, RuntimeEmbeddingProvider,
};
use serde_json::json;
use tracing::{info, warn};

use crate::config::EmbeddingConfig;
use crate::db::{
    list_enabled_embedding_providers, reconcile_embedding_provider_keys_from_env,
    record_embedding_provider_error, seed_embedding_providers_from_env,
    update_embedding_provider_last_used, DbPool, EmbeddingProviderRow, NewProjectTokenUsage,
    ProjectTokenUsageKind, ProjectTokenUsageOperation,
};
use crate::error::{Error, Result};

use super::token_usage::{estimate_tokens, normalize_token_usage, ReportedTokenUsage};

/// Database-backed callbacks for the embedding service.
struct DbCallbacks {
    db: DbPool,
}

#[async_trait::async_trait]
impl EmbeddingCallbacks for DbCallbacks {
    async fn on_provider_used(&self, provider_id: &str) {
        let _ = update_embedding_provider_last_used(&self.db, provider_id).await;
    }

    async fn on_provider_error(&self, provider_id: &str, error: &str) {
        // Persist per-provider failure counters so a broken provider is
        // distinguishable from a healthy idle one via the API (issue #40).
        let _ = record_embedding_provider_error(&self.db, provider_id, error).await;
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
}

impl EmbeddingService {
    /// Create a new embedding service with database-backed providers.
    ///
    /// On first run, seeds providers from environment variables.
    pub async fn new(db: DbPool, config: &EmbeddingConfig) -> Result<Self> {
        // Reconcile stored API keys with the environment on every startup.
        // Seeding only runs when the table is empty, so a rotated env secret
        // otherwise never reaches the stored row and fold keeps presenting
        // the revoked key forever (issue #40). Only the credential is
        // reconciled — enabled/priority/model set via the API are preserved.
        match reconcile_embedding_provider_keys_from_env(&db, &config.providers).await {
            Ok(0) => {}
            Ok(n) => info!(
                reconciled = n,
                "Embedding provider API keys updated from environment"
            ),
            Err(e) => warn!(error = %e, "Failed to reconcile embedding provider keys from env"),
        }

        // Try to load providers from database
        let db_providers = list_enabled_embedding_providers(&db).await?;

        let (providers, dimension) = if db_providers.is_empty() {
            // Seed from environment variables on first run
            if !config.providers.is_empty() {
                info!("Seeding embedding providers from environment variables");
                seed_embedding_providers_from_env(&db, &config.providers).await?;
                let seeded = list_enabled_embedding_providers(&db).await?;
                let providers: Vec<RuntimeEmbeddingProvider> =
                    seeded.into_iter().map(row_to_runtime_provider).collect();

                // Determine dimension from first provider
                let dim = providers
                    .first()
                    .and_then(|p| p.dimension.or_else(|| Some(default_dimension(&p.model))))
                    .unwrap_or(config.dimension);

                (providers, dim)
            } else {
                (Vec::new(), config.dimension)
            }
        } else {
            let providers: Vec<RuntimeEmbeddingProvider> = db_providers
                .into_iter()
                .map(row_to_runtime_provider)
                .collect();

            // Determine dimension from first provider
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

        let callbacks: Option<Arc<dyn EmbeddingCallbacks>> =
            Some(Arc::new(DbCallbacks { db: db.clone() }));

        let inner = BaseEmbeddingService::from_providers(providers, dimension, callbacks)
            .map_err(|e| Error::Internal(e.to_string()))?;

        Ok(Self {
            inner,
            db: Some(db),
        })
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

        Ok(Self { inner, db: None })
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
        self.inner
            .embed_single(text)
            .await
            .map_err(Self::classify)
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
        Ok(self
            .record_scoped_usage(
                project_id,
                None,
                ProjectTokenUsageOperation::Search,
                estimate_tokens(text),
                output,
            )
            .await)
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
            assert!(matches!(mapped, Error::EmbeddingUnavailable(_)), "{mapped:?}");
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
}
