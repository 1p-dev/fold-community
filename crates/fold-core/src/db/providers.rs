//! LLM and Embedding provider database queries.
//!
//! Handles provider configuration storage, retrieval, and OAuth state management.

use crate::{Error, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use sqlx::FromRow;

use super::DbPool;

// ============================================================================
// LLM Provider Types
// ============================================================================

/// LLM provider record from the database.
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct LlmProviderRow {
    pub id: String,
    pub name: String,
    pub enabled: i32,
    pub priority: i32,
    pub auth_type: String,
    pub api_key: Option<String>,
    pub oauth_client_id: Option<String>,
    pub oauth_client_secret: Option<String>,
    pub oauth_access_token: Option<String>,
    pub oauth_refresh_token: Option<String>,
    pub oauth_token_expires_at: Option<String>,
    pub oauth_scopes: Option<String>,
    pub config: String,
    /// 1 when only projects that name this provider may use it. A column, not
    /// a `config` key, because `config` is replaced whole by API edits and env
    /// seeding, and losing this would put other projects on this account.
    pub projects_only: i32,
    // Usage tracking
    pub request_count: i64,
    pub token_count: i64,
    pub error_count: i64,
    pub last_error: Option<String>,
    pub last_error_at: Option<String>,
    // Metadata
    pub created_at: String,
    pub updated_at: String,
    pub last_used_at: Option<String>,
}

impl LlmProviderRow {
    pub fn is_enabled(&self) -> bool {
        self.enabled != 0
    }

    pub fn config_json(&self) -> Result<JsonValue> {
        serde_json::from_str(&self.config).map_err(|e| Error::Internal(e.to_string()))
    }

    pub fn model(&self) -> Option<String> {
        self.config_json()
            .ok()
            .and_then(|c| c.get("model").and_then(|m| m.as_str()).map(String::from))
    }

    pub fn endpoint(&self) -> Option<String> {
        self.config_json()
            .ok()
            .and_then(|c| c.get("endpoint").and_then(|e| e.as_str()).map(String::from))
    }

    pub fn is_oauth_token_expired(&self) -> bool {
        if let Some(ref expires) = self.oauth_token_expires_at {
            if let Ok(dt) = DateTime::parse_from_rfc3339(expires) {
                return dt < Utc::now();
            }
        }
        // If no expiry set, consider it not expired
        false
    }
}

/// Input for creating/updating an LLM provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateLlmProvider {
    pub name: String,
    pub enabled: bool,
    pub priority: i32,
    pub auth_type: String,
    pub api_key: Option<String>,
    pub config: JsonValue,
    /// Serve only the projects that name this provider.
    #[serde(default)]
    pub projects_only: bool,
}

/// Input for updating an LLM provider.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateLlmProvider {
    pub enabled: Option<bool>,
    pub priority: Option<i32>,
    pub api_key: Option<String>,
    pub oauth_access_token: Option<String>,
    pub oauth_refresh_token: Option<String>,
    pub oauth_token_expires_at: Option<DateTime<Utc>>,
    pub config: Option<JsonValue>,
    pub projects_only: Option<bool>,
}

// ============================================================================
// Embedding Provider Types
// ============================================================================

/// Embedding provider record from the database.
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct EmbeddingProviderRow {
    pub id: String,
    pub name: String,
    pub enabled: i32,
    pub priority: i32,
    pub auth_type: String,
    pub api_key: Option<String>,
    pub oauth_client_id: Option<String>,
    pub oauth_client_secret: Option<String>,
    pub oauth_access_token: Option<String>,
    pub oauth_refresh_token: Option<String>,
    pub oauth_token_expires_at: Option<String>,
    pub oauth_scopes: Option<String>,
    pub config: String,
    // Usage tracking
    pub request_count: i64,
    pub token_count: i64,
    pub error_count: i64,
    pub last_error: Option<String>,
    pub last_error_at: Option<String>,
    // Metadata
    pub created_at: String,
    pub updated_at: String,
    pub last_used_at: Option<String>,
}

impl EmbeddingProviderRow {
    pub fn is_enabled(&self) -> bool {
        self.enabled != 0
    }

    pub fn config_json(&self) -> Result<JsonValue> {
        serde_json::from_str(&self.config).map_err(|e| Error::Internal(e.to_string()))
    }

    pub fn model(&self) -> Option<String> {
        self.config_json()
            .ok()
            .and_then(|c| c.get("model").and_then(|m| m.as_str()).map(String::from))
    }

    pub fn dimension(&self) -> Option<usize> {
        self.config_json().ok().and_then(|c| {
            c.get("dimension")
                .and_then(|d| d.as_u64())
                .map(|d| d as usize)
        })
    }

    pub fn endpoint(&self) -> Option<String> {
        self.config_json()
            .ok()
            .and_then(|c| c.get("endpoint").and_then(|e| e.as_str()).map(String::from))
    }

    /// Get search priority from config (if set).
    /// Search priority determines provider ordering for search queries.
    pub fn search_priority(&self) -> Option<i32> {
        self.config_json().ok().and_then(|c| {
            c.get("search_priority")
                .and_then(|p| p.as_i64())
                .map(|p| p as i32)
        })
    }

    pub fn is_oauth_token_expired(&self) -> bool {
        if let Some(ref expires) = self.oauth_token_expires_at {
            if let Ok(dt) = DateTime::parse_from_rfc3339(expires) {
                return dt < Utc::now();
            }
        }
        false
    }
}

/// Input for creating/updating an embedding provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateEmbeddingProvider {
    pub name: String,
    pub enabled: bool,
    pub priority: i32,
    /// Priority for search queries (lower = higher priority).
    /// If not set, uses the same priority as indexing.
    pub search_priority: Option<i32>,
    pub auth_type: String,
    pub api_key: Option<String>,
    pub config: JsonValue,
}

/// Input for updating an embedding provider.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateEmbeddingProvider {
    pub enabled: Option<bool>,
    pub priority: Option<i32>,
    /// Priority for search queries (lower = higher priority).
    pub search_priority: Option<i32>,
    pub api_key: Option<String>,
    pub oauth_access_token: Option<String>,
    pub oauth_refresh_token: Option<String>,
    pub oauth_token_expires_at: Option<DateTime<Utc>>,
    pub config: Option<JsonValue>,
}

// ============================================================================
// OAuth State Types
// ============================================================================

/// OAuth state for provider authentication flow.
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct ProviderOAuthStateRow {
    pub id: String,
    pub state: String,
    pub provider_type: String,
    pub provider_name: String,
    pub pkce_verifier: Option<String>,
    pub redirect_uri: Option<String>,
    pub user_id: Option<String>,
    pub created_at: String,
    pub expires_at: String,
}

impl ProviderOAuthStateRow {
    pub fn is_expired(&self) -> bool {
        if let Ok(dt) = DateTime::parse_from_rfc3339(&self.expires_at) {
            dt < Utc::now()
        } else {
            true
        }
    }
}

/// Input for creating OAuth state.
#[derive(Debug, Clone)]
pub struct CreateProviderOAuthState {
    pub id: String,
    pub state: String,
    pub provider_type: String,
    pub provider_name: String,
    pub pkce_verifier: Option<String>,
    pub redirect_uri: Option<String>,
    pub user_id: Option<String>,
    pub expires_at: DateTime<Utc>,
}

// ============================================================================
// LLM Provider Queries
// ============================================================================

/// Create a new LLM provider.
pub async fn create_llm_provider(
    pool: &DbPool,
    mut input: CreateLlmProvider,
) -> Result<LlmProviderRow> {
    let id = crate::models::new_id();
    if input.api_key.as_ref().is_some_and(|k| k.trim().is_empty()) {
        input.api_key = None;
    }
    let config_json = serde_json::to_string(&input.config)?;

    sqlx::query_as::<_, LlmProviderRow>(
        r#"
        INSERT INTO llm_providers (id, name, enabled, priority, auth_type, api_key, config, projects_only)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?)
        RETURNING *
        "#,
    )
    .bind(&id)
    .bind(&input.name)
    .bind(if input.enabled { 1 } else { 0 })
    .bind(input.priority)
    .bind(&input.auth_type)
    .bind(&input.api_key)
    .bind(&config_json)
    .bind(input.projects_only)
    .fetch_one(pool)
    .await
    .map_err(|e| match e {
        sqlx::Error::Database(ref db_err) if db_err.is_unique_violation() => {
            Error::AlreadyExists(format!("LLM provider '{}' already exists", input.name))
        }
        _ => Error::Database(e),
    })
}

/// Get an LLM provider by ID.
pub async fn get_llm_provider(pool: &DbPool, id: &str) -> Result<Option<LlmProviderRow>> {
    sqlx::query_as::<_, LlmProviderRow>("SELECT * FROM llm_providers WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(Error::Database)
}

/// Get an LLM provider by name.
pub async fn get_llm_provider_by_name(pool: &DbPool, name: &str) -> Result<Option<LlmProviderRow>> {
    sqlx::query_as::<_, LlmProviderRow>("SELECT * FROM llm_providers WHERE name = ?")
        .bind(name)
        .fetch_optional(pool)
        .await
        .map_err(Error::Database)
}

/// List all LLM providers.
pub async fn list_llm_providers(pool: &DbPool) -> Result<Vec<LlmProviderRow>> {
    sqlx::query_as::<_, LlmProviderRow>(
        "SELECT * FROM llm_providers ORDER BY priority ASC, name ASC",
    )
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// List enabled LLM providers ordered by priority.
pub async fn list_enabled_llm_providers(pool: &DbPool) -> Result<Vec<LlmProviderRow>> {
    sqlx::query_as::<_, LlmProviderRow>(
        r#"
        SELECT * FROM llm_providers
        WHERE enabled = 1
        ORDER BY priority ASC
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// Update an LLM provider.
pub async fn update_llm_provider(
    pool: &DbPool,
    id: &str,
    mut input: UpdateLlmProvider,
) -> Result<LlmProviderRow> {
    if input.api_key.as_ref().is_some_and(|k| k.trim().is_empty()) {
        input.api_key = None;
    }

    let mut updates = Vec::new();
    let mut bindings: Vec<String> = Vec::new();

    if let Some(enabled) = input.enabled {
        updates.push("enabled = ?");
        bindings.push(if enabled {
            "1".to_string()
        } else {
            "0".to_string()
        });
    }
    if let Some(priority) = input.priority {
        updates.push("priority = ?");
        bindings.push(priority.to_string());
    }
    if let Some(api_key) = input.api_key {
        updates.push("api_key = ?");
        bindings.push(api_key);
    }
    if let Some(access_token) = input.oauth_access_token {
        updates.push("oauth_access_token = ?");
        bindings.push(access_token);
    }
    if let Some(refresh_token) = input.oauth_refresh_token {
        updates.push("oauth_refresh_token = ?");
        bindings.push(refresh_token);
    }
    if let Some(expires_at) = input.oauth_token_expires_at {
        updates.push("oauth_token_expires_at = ?");
        bindings.push(expires_at.to_rfc3339());
    }
    if let Some(config) = input.config {
        updates.push("config = ?");
        bindings.push(serde_json::to_string(&config)?);
    }

    if let Some(projects_only) = input.projects_only {
        updates.push("projects_only = ?");
        bindings.push(if projects_only { "1" } else { "0" }.to_string());
    }

    if updates.is_empty() {
        return get_llm_provider(pool, id)
            .await?
            .ok_or_else(|| Error::NotFound(format!("LLM provider not found: {}", id)));
    }

    updates.push("updated_at = datetime('now')");

    let query = format!(
        "UPDATE llm_providers SET {} WHERE id = ? RETURNING *",
        updates.join(", ")
    );

    let mut q = sqlx::query_as::<_, LlmProviderRow>(&query);
    for binding in &bindings {
        q = q.bind(binding);
    }
    q = q.bind(id);

    q.fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("LLM provider not found: {}", id)))
}

/// Update LLM provider's last_used_at timestamp.
pub async fn update_llm_provider_last_used(pool: &DbPool, id: &str) -> Result<()> {
    sqlx::query("UPDATE llm_providers SET last_used_at = datetime('now') WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Delete an LLM provider.
///
/// Refused with [`Error::Conflict`] while a project names it: those projects
/// would otherwise move silently onto another account. The foreign key on
/// `projects.llm_provider_id` enforces it; this only words the refusal.
pub async fn delete_llm_provider(pool: &DbPool, id: &str) -> Result<()> {
    let result = sqlx::query("DELETE FROM llm_providers WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(ref db_err) if db_err.is_foreign_key_violation() => {
                Error::Conflict(
                    "This LLM provider is chosen by one or more projects. Give them another provider first."
                        .to_string(),
                )
            }
            _ => Error::Database(e),
        })?;

    if result.rows_affected() == 0 {
        return Err(Error::NotFound(format!("LLM provider not found: {}", id)));
    }

    Ok(())
}

/// Upsert an LLM provider (insert or update by name). An existing row keeps
/// its `projects_only` setting.
pub async fn upsert_llm_provider(
    pool: &DbPool,
    mut input: CreateLlmProvider,
) -> Result<LlmProviderRow> {
    let id = crate::models::new_id();
    if input.api_key.as_ref().is_some_and(|k| k.trim().is_empty()) {
        input.api_key = None;
    }
    let config_json = serde_json::to_string(&input.config)?;

    sqlx::query_as::<_, LlmProviderRow>(
        r#"
        INSERT INTO llm_providers (id, name, enabled, priority, auth_type, api_key, config)
        VALUES (?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(name) DO UPDATE SET
            enabled = excluded.enabled,
            priority = excluded.priority,
            auth_type = excluded.auth_type,
            api_key = COALESCE(excluded.api_key, llm_providers.api_key),
            config = excluded.config,
            updated_at = datetime('now')
        RETURNING *
        "#,
    )
    .bind(&id)
    .bind(&input.name)
    .bind(if input.enabled { 1 } else { 0 })
    .bind(input.priority)
    .bind(&input.auth_type)
    .bind(&input.api_key)
    .bind(&config_json)
    .fetch_one(pool)
    .await
    .map_err(Error::Database)
}

// ============================================================================
// Embedding Provider Queries
// ============================================================================

/// Create a new embedding provider.
pub async fn create_embedding_provider(
    pool: &DbPool,
    mut input: CreateEmbeddingProvider,
) -> Result<EmbeddingProviderRow> {
    let id = crate::models::new_id();
    // Normalise empty API keys to None so they are stored as NULL
    if input.api_key.as_ref().is_some_and(|k| k.trim().is_empty()) {
        input.api_key = None;
    }
    // Merge search_priority into config if set
    let mut config = input.config.clone();
    if let Some(sp) = input.search_priority {
        if let Some(obj) = config.as_object_mut() {
            obj.insert("search_priority".to_string(), serde_json::json!(sp));
        }
    }
    let config_json = serde_json::to_string(&config)?;

    sqlx::query_as::<_, EmbeddingProviderRow>(
        r#"
        INSERT INTO embedding_providers (id, name, enabled, priority, auth_type, api_key, config)
        VALUES (?, ?, ?, ?, ?, ?, ?)
        RETURNING *
        "#,
    )
    .bind(&id)
    .bind(&input.name)
    .bind(if input.enabled { 1 } else { 0 })
    .bind(input.priority)
    .bind(&input.auth_type)
    .bind(&input.api_key)
    .bind(&config_json)
    .fetch_one(pool)
    .await
    .map_err(|e| match e {
        sqlx::Error::Database(ref db_err) if db_err.is_unique_violation() => Error::AlreadyExists(
            format!("Embedding provider '{}' already exists", input.name),
        ),
        _ => Error::Database(e),
    })
}

/// Get an embedding provider by ID.
pub async fn get_embedding_provider(
    pool: &DbPool,
    id: &str,
) -> Result<Option<EmbeddingProviderRow>> {
    sqlx::query_as::<_, EmbeddingProviderRow>("SELECT * FROM embedding_providers WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(Error::Database)
}

/// Get an embedding provider by name.
pub async fn get_embedding_provider_by_name(
    pool: &DbPool,
    name: &str,
) -> Result<Option<EmbeddingProviderRow>> {
    sqlx::query_as::<_, EmbeddingProviderRow>("SELECT * FROM embedding_providers WHERE name = ?")
        .bind(name)
        .fetch_optional(pool)
        .await
        .map_err(Error::Database)
}

/// List all embedding providers.
pub async fn list_embedding_providers(pool: &DbPool) -> Result<Vec<EmbeddingProviderRow>> {
    sqlx::query_as::<_, EmbeddingProviderRow>(
        "SELECT * FROM embedding_providers ORDER BY priority ASC, name ASC",
    )
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// List enabled embedding providers ordered by priority.
pub async fn list_enabled_embedding_providers(pool: &DbPool) -> Result<Vec<EmbeddingProviderRow>> {
    sqlx::query_as::<_, EmbeddingProviderRow>(
        r#"
        SELECT * FROM embedding_providers
        WHERE enabled = 1
        ORDER BY priority ASC
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// Update an embedding provider.
pub async fn update_embedding_provider(
    pool: &DbPool,
    id: &str,
    mut input: UpdateEmbeddingProvider,
) -> Result<EmbeddingProviderRow> {
    // Normalise empty API keys to None so we don't overwrite existing keys
    if input.api_key.as_ref().is_some_and(|k| k.trim().is_empty()) {
        input.api_key = None;
    }

    let mut updates = Vec::new();
    let mut bindings: Vec<String> = Vec::new();

    if let Some(enabled) = input.enabled {
        updates.push("enabled = ?");
        bindings.push(if enabled {
            "1".to_string()
        } else {
            "0".to_string()
        });
    }
    if let Some(priority) = input.priority {
        updates.push("priority = ?");
        bindings.push(priority.to_string());
    }
    if let Some(api_key) = input.api_key {
        updates.push("api_key = ?");
        bindings.push(api_key);
    }
    if let Some(access_token) = input.oauth_access_token {
        updates.push("oauth_access_token = ?");
        bindings.push(access_token);
    }
    if let Some(refresh_token) = input.oauth_refresh_token {
        updates.push("oauth_refresh_token = ?");
        bindings.push(refresh_token);
    }
    if let Some(expires_at) = input.oauth_token_expires_at {
        updates.push("oauth_token_expires_at = ?");
        bindings.push(expires_at.to_rfc3339());
    }

    // Handle config and search_priority together
    // If search_priority is set, we need to merge it into config
    let final_config = match (input.config, input.search_priority) {
        (Some(mut config), Some(sp)) => {
            // Merge search_priority into provided config
            if let Some(obj) = config.as_object_mut() {
                obj.insert("search_priority".to_string(), serde_json::json!(sp));
            }
            Some(config)
        }
        (Some(config), None) => Some(config),
        (None, Some(sp)) => {
            // Need to fetch existing config and merge search_priority
            if let Some(existing) = get_embedding_provider(pool, id).await? {
                let mut config = existing.config_json().unwrap_or(serde_json::json!({}));
                if let Some(obj) = config.as_object_mut() {
                    obj.insert("search_priority".to_string(), serde_json::json!(sp));
                }
                Some(config)
            } else {
                Some(serde_json::json!({"search_priority": sp}))
            }
        }
        (None, None) => None,
    };

    if let Some(config) = final_config {
        updates.push("config = ?");
        bindings.push(serde_json::to_string(&config)?);
    }

    if updates.is_empty() {
        return get_embedding_provider(pool, id)
            .await?
            .ok_or_else(|| Error::NotFound(format!("Embedding provider not found: {}", id)));
    }

    updates.push("updated_at = datetime('now')");

    let query = format!(
        "UPDATE embedding_providers SET {} WHERE id = ? RETURNING *",
        updates.join(", ")
    );

    let mut q = sqlx::query_as::<_, EmbeddingProviderRow>(&query);
    for binding in &bindings {
        q = q.bind(binding);
    }
    q = q.bind(id);

    q.fetch_optional(pool)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Embedding provider not found: {}", id)))
}

/// Update embedding provider's last_used_at timestamp.
pub async fn update_embedding_provider_last_used(pool: &DbPool, id: &str) -> Result<()> {
    sqlx::query("UPDATE embedding_providers SET last_used_at = datetime('now') WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Delete an embedding provider.
pub async fn delete_embedding_provider(pool: &DbPool, id: &str) -> Result<()> {
    let result = sqlx::query("DELETE FROM embedding_providers WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;

    if result.rows_affected() == 0 {
        return Err(Error::NotFound(format!(
            "Embedding provider not found: {}",
            id
        )));
    }

    Ok(())
}

/// Upsert an embedding provider (insert or update by name).
pub async fn upsert_embedding_provider(
    pool: &DbPool,
    mut input: CreateEmbeddingProvider,
) -> Result<EmbeddingProviderRow> {
    let id = crate::models::new_id();
    // Normalise empty API keys to None so COALESCE preserves existing keys
    if input.api_key.as_ref().is_some_and(|k| k.trim().is_empty()) {
        input.api_key = None;
    }
    // Merge search_priority into config if set
    let mut config = input.config.clone();
    if let Some(sp) = input.search_priority {
        if let Some(obj) = config.as_object_mut() {
            obj.insert("search_priority".to_string(), serde_json::json!(sp));
        }
    }
    let config_json = serde_json::to_string(&config)?;

    sqlx::query_as::<_, EmbeddingProviderRow>(
        r#"
        INSERT INTO embedding_providers (id, name, enabled, priority, auth_type, api_key, config)
        VALUES (?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(name) DO UPDATE SET
            enabled = excluded.enabled,
            priority = excluded.priority,
            auth_type = excluded.auth_type,
            api_key = COALESCE(excluded.api_key, embedding_providers.api_key),
            config = excluded.config,
            updated_at = datetime('now')
        RETURNING *
        "#,
    )
    .bind(&id)
    .bind(&input.name)
    .bind(if input.enabled { 1 } else { 0 })
    .bind(input.priority)
    .bind(&input.auth_type)
    .bind(&input.api_key)
    .bind(&config_json)
    .fetch_one(pool)
    .await
    .map_err(Error::Database)
}

// ============================================================================
// OAuth State Queries
// ============================================================================

/// Create a new OAuth state for provider authentication.
pub async fn create_provider_oauth_state(
    pool: &DbPool,
    input: CreateProviderOAuthState,
) -> Result<ProviderOAuthStateRow> {
    sqlx::query_as::<_, ProviderOAuthStateRow>(
        r#"
        INSERT INTO provider_oauth_states (id, state, provider_type, provider_name, pkce_verifier, redirect_uri, user_id, expires_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?)
        RETURNING *
        "#,
    )
    .bind(&input.id)
    .bind(&input.state)
    .bind(&input.provider_type)
    .bind(&input.provider_name)
    .bind(&input.pkce_verifier)
    .bind(&input.redirect_uri)
    .bind(&input.user_id)
    .bind(input.expires_at.to_rfc3339())
    .fetch_one(pool)
    .await
    .map_err(Error::Database)
}

/// Get OAuth state by state token.
pub async fn get_provider_oauth_state(
    pool: &DbPool,
    state: &str,
) -> Result<Option<ProviderOAuthStateRow>> {
    sqlx::query_as::<_, ProviderOAuthStateRow>(
        "SELECT * FROM provider_oauth_states WHERE state = ?",
    )
    .bind(state)
    .fetch_optional(pool)
    .await
    .map_err(Error::Database)
}

/// Get valid (non-expired) OAuth state by state token.
pub async fn get_valid_provider_oauth_state(
    pool: &DbPool,
    state: &str,
) -> Result<Option<ProviderOAuthStateRow>> {
    sqlx::query_as::<_, ProviderOAuthStateRow>(
        r#"
        SELECT * FROM provider_oauth_states
        WHERE state = ? AND expires_at > datetime('now')
        "#,
    )
    .bind(state)
    .fetch_optional(pool)
    .await
    .map_err(Error::Database)
}

/// Delete OAuth state by state token.
pub async fn delete_provider_oauth_state(pool: &DbPool, state: &str) -> Result<()> {
    sqlx::query("DELETE FROM provider_oauth_states WHERE state = ?")
        .bind(state)
        .execute(pool)
        .await?;
    Ok(())
}

/// Cleanup expired OAuth states.
pub async fn cleanup_expired_provider_oauth_states(pool: &DbPool) -> Result<u64> {
    let result =
        sqlx::query("DELETE FROM provider_oauth_states WHERE expires_at < datetime('now')")
            .execute(pool)
            .await?;
    Ok(result.rows_affected())
}

// ============================================================================
// Seed/Bootstrap Functions
// ============================================================================

/// True when `name` is a provider an admin reserved for chosen projects.
///
/// Startup matches the server's own credentials to rows by name. On such a row
/// they would replace the account the admin chose, and the server's account
/// would pay while every screen still showed the project's provider. So startup
/// leaves these rows alone, whole.
async fn is_projects_only_llm_provider(pool: &DbPool, name: &str) -> Result<bool> {
    Ok(get_llm_provider_by_name(pool, name)
        .await?
        .is_some_and(|provider| provider.projects_only != 0))
}

/// Seed LLM providers from environment variables.
/// This populates the database with providers from the current env config.
pub async fn seed_llm_providers_from_env(
    pool: &DbPool,
    providers: &[crate::config::LlmProvider],
) -> Result<Vec<LlmProviderRow>> {
    let mut results = Vec::new();

    for provider in providers {
        if is_projects_only_llm_provider(pool, &provider.name).await? {
            continue;
        }
        let mut config = serde_json::json!({
            "model": provider.model,
            "endpoint": provider.base_url,
        });

        // Store provider_type in config when it differs from name
        if let Some(ref pt) = provider.provider_type {
            config["provider_type"] = serde_json::json!(pt);
        }
        if let Some(ref headers) = provider.extra_headers {
            config["extra_headers"] = serde_json::json!(headers);
        }

        let row = upsert_llm_provider(
            pool,
            CreateLlmProvider {
                name: provider.name.clone(),
                enabled: true,
                priority: provider.priority as i32,
                auth_type: "api_key".to_string(),
                api_key: Some(provider.api_key.clone()),
                config,
                projects_only: false,
            },
        )
        .await?;

        results.push(row);
    }

    Ok(results)
}

/// Seed embedding providers from environment variables.
pub async fn seed_embedding_providers_from_env(
    pool: &DbPool,
    providers: &[crate::config::EmbeddingProvider],
) -> Result<Vec<EmbeddingProviderRow>> {
    let mut results = Vec::new();

    for provider in providers {
        let config = serde_json::json!({
            "model": provider.model,
            "endpoint": provider.base_url,
        });

        let row = upsert_embedding_provider(
            pool,
            CreateEmbeddingProvider {
                name: provider.name.clone(),
                enabled: true,
                priority: provider.priority as i32,
                search_priority: provider.search_priority.map(|p| p as i32),
                auth_type: "api_key".to_string(),
                api_key: Some(provider.api_key.clone()),
                config,
            },
        )
        .await?;

        results.push(row);
    }

    Ok(results)
}

/// Reconcile stored embedding providers with the environment, and seed
/// environment providers when no enabled embedding provider exists yet.
///
/// For each configured environment provider:
/// - If no row with that `name` exists yet in `embedding_providers`:
///   - When **no enabled embedding provider exists** in the database (a fresh
///     install, a keyless boot that later received a key, or a provider switch
///     after disabling/deleting the previous embedder), a new enabled row is
///     inserted.
///   - When **another embedding provider is already enabled**, the new env
///     provider is NOT inserted (a warning is logged instead). Inserting a new
///     higher-priority embedder (e.g. Gemini at priority 1 on an Ollama-indexed
///     install) would silently mix vectors from different models in the same
///     collection, and would resurrect providers deleted via the API while
///     their key stayed in `.env`.
/// - If a row with that `name` already exists (enabled or disabled), it is
///   never duplicated or re-enabled, OAuth rows (`auth_type != 'api_key'`) are
///   never altered, and API-configured `enabled`, `priority`, `model`,
///   `dimension`, and `search_priority` are preserved. For existing `api_key`
///   rows, credentials are updated from env, and `config.endpoint` is
///   overwritten from env for providers with an env base-URL setting (`gemini`
///   via `GEMINI_EMBEDDING_BASE_URL`, `ollama` via `OLLAMA_URL`, including
///   API-created `ollama` rows when `OLLAMA_URL` is set).
///
/// Providers already in the database that are absent from the environment (such
/// as API-created providers) are left alone. Returns the number of rows
/// inserted or updated.
pub async fn reconcile_embedding_provider_keys_from_env(
    pool: &DbPool,
    providers: &[crate::config::EmbeddingProvider],
) -> Result<u32> {
    let had_enabled_provider: bool =
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM embedding_providers WHERE enabled != 0")
            .fetch_one(pool)
            .await?
            > 0;

    let mut updated = 0u32;
    for provider in providers {
        let is_ollama = provider.name == "ollama";
        let env_base_url = provider.base_url.trim().trim_end_matches('/');

        if is_ollama {
            if env_base_url.is_empty() {
                continue;
            }
        } else if provider.api_key.trim().is_empty() {
            continue;
        }

        let rows: Vec<(String, String, Option<String>, String)> = sqlx::query_as(
            r#"
            SELECT id, auth_type, api_key, config
            FROM embedding_providers
            WHERE name = ?
            "#,
        )
        .bind(&provider.name)
        .fetch_all(pool)
        .await?;

        if rows.is_empty() {
            if had_enabled_provider {
                tracing::warn!(
                    provider = %provider.name,
                    "Skipping env embedding provider because another embedding provider is already enabled; use the providers API or --switch-embedding-provider to switch embedders"
                );
                continue;
            }
            let endpoint = if env_base_url.is_empty() {
                provider.base_url.trim().to_string()
            } else {
                env_base_url.to_string()
            };
            let config = serde_json::json!({
                "model": provider.model,
                "endpoint": endpoint,
            });
            create_embedding_provider(
                pool,
                CreateEmbeddingProvider {
                    name: provider.name.clone(),
                    enabled: true,
                    priority: provider.priority as i32,
                    search_priority: provider.search_priority.map(|p| p as i32),
                    auth_type: "api_key".to_string(),
                    api_key: if provider.api_key.trim().is_empty() {
                        None
                    } else {
                        Some(provider.api_key.clone())
                    },
                    config,
                },
            )
            .await?;
            tracing::info!(
                provider = %provider.name,
                "Seeded newly configured embedding provider from environment"
            );
            updated += 1;
            continue;
        }

        // Only Gemini and Ollama have env base-URL settings
        // (`GEMINI_EMBEDDING_BASE_URL` and `OLLAMA_URL`); openai/openrouter use
        // fixed defaults in config.rs, so resetting their stored endpoint would
        // overwrite an operator's API-set custom proxy.
        let reconcile_endpoint = provider.name == "gemini" || is_ollama;

        for (id, auth_type, stored_key, stored_config) in rows {
            if auth_type != "api_key" {
                continue;
            }

            let key_differs =
                !is_ollama && stored_key.as_deref() != Some(provider.api_key.as_str());

            let (mut config_map, parsed_ok) =
                match serde_json::from_str::<JsonValue>(&stored_config) {
                    Ok(JsonValue::Object(map)) => (map, true),
                    _ => (serde_json::Map::new(), false),
                };

            let current_endpoint = config_map
                .get("endpoint")
                .and_then(|v| v.as_str())
                .map(|s| s.trim());
            let endpoint_differs = reconcile_endpoint
                && !env_base_url.is_empty()
                && current_endpoint != Some(env_base_url);

            if !key_differs && !endpoint_differs {
                continue;
            }

            let new_config = if endpoint_differs {
                if !parsed_ok && !stored_config.trim().is_empty() {
                    tracing::warn!(
                        provider = %provider.name,
                        "Stored embedding provider config was not a JSON object; replacing with endpoint object"
                    );
                }
                config_map.insert(
                    "endpoint".to_string(),
                    JsonValue::String(env_base_url.to_string()),
                );
                serde_json::to_string(&JsonValue::Object(config_map))?
            } else {
                stored_config
            };

            let result = if is_ollama {
                sqlx::query(
                    r#"
                    UPDATE embedding_providers
                    SET config = ?, updated_at = datetime('now')
                    WHERE id = ? AND auth_type = 'api_key'
                    "#,
                )
                .bind(&new_config)
                .bind(&id)
                .execute(pool)
                .await?
            } else {
                sqlx::query(
                    r#"
                    UPDATE embedding_providers
                    SET api_key = ?, config = ?, updated_at = datetime('now')
                    WHERE id = ? AND auth_type = 'api_key'
                    "#,
                )
                .bind(&provider.api_key)
                .bind(&new_config)
                .bind(&id)
                .execute(pool)
                .await?
            };

            if result.rows_affected() > 0 {
                tracing::warn!(
                    provider = %provider.name,
                    key_updated = key_differs,
                    endpoint_updated = endpoint_differs,
                    "Stored embedding provider differed from environment; updated to the env value"
                );
                updated += result.rows_affected() as u32;
            }
        }
    }
    Ok(updated)
}

/// Reconcile stored LLM provider API keys with the environment.
///
/// Same contract as [`reconcile_embedding_provider_keys_from_env`]; the LLM
/// seeding path has the identical gap (the claudecode OAuth row already
/// gets its token refreshed on every startup — API-key rows never did).
pub async fn reconcile_llm_provider_keys_from_env(
    pool: &DbPool,
    providers: &[crate::config::LlmProvider],
) -> Result<u32> {
    let mut updated = 0u32;
    for provider in providers {
        if provider.api_key.trim().is_empty() {
            continue;
        }
        let result = sqlx::query(
            r#"
            UPDATE llm_providers
            SET api_key = ?, updated_at = datetime('now')
            WHERE name = ? AND auth_type = 'api_key' AND projects_only = 0
              AND (api_key IS NULL OR api_key != ?)
            "#,
        )
        .bind(&provider.api_key)
        .bind(&provider.name)
        .bind(&provider.api_key)
        .execute(pool)
        .await?;
        if result.rows_affected() > 0 {
            tracing::warn!(
                provider = %provider.name,
                "Stored LLM provider API key differed from environment; updated to the env value"
            );
            updated += result.rows_affected() as u32;
        }
    }
    Ok(updated)
}

/// Refresh the Claude Code provider from this machine's credentials at startup,
/// unless an admin reserved it for chosen projects. An admin's own token import
/// calls [`seed_claudecode_provider_async`] and may still replace it.
pub async fn seed_claudecode_provider_at_startup(
    pool: &DbPool,
    access_token: &str,
    subscription_type: Option<&str>,
) -> Result<()> {
    if !is_projects_only_llm_provider(pool, "claudecode").await? {
        seed_claudecode_provider_async(pool, access_token, subscription_type).await?;
    }
    Ok(())
}

/// Seed Claude Code provider from ~/.claude credentials.
/// This reads the OAuth token from Claude Code's local credentials file.
pub async fn seed_claudecode_provider_async(
    pool: &DbPool,
    access_token: &str,
    subscription_type: Option<&str>,
) -> Result<LlmProviderRow> {
    let config = serde_json::json!({
        "model": "claude-3-5-haiku-20241022",
        "endpoint": "https://api.anthropic.com/v1",
        "subscription_type": subscription_type,
    });

    // Upsert the provider record
    upsert_llm_provider(
        pool,
        CreateLlmProvider {
            name: "claudecode".to_string(),
            enabled: true,
            priority: 5, // Lower priority than explicit API key providers
            auth_type: "oauth".to_string(),
            api_key: None,
            config,
            projects_only: false,
        },
    )
    .await?;

    // Update the OAuth token and return the updated row
    sqlx::query_as::<_, LlmProviderRow>(
        r#"
        UPDATE llm_providers
        SET oauth_access_token = ?,
            updated_at = datetime('now')
        WHERE name = 'claudecode'
        RETURNING *
        "#,
    )
    .bind(access_token)
    .fetch_one(pool)
    .await
    .map_err(Error::Database)
}

// ============================================================================
// Usage Tracking Functions
// ============================================================================

/// Record successful LLM provider usage.
pub async fn record_llm_provider_usage(pool: &DbPool, id: &str, tokens_used: i64) -> Result<()> {
    sqlx::query(
        r#"
        UPDATE llm_providers
        SET request_count = request_count + 1,
            token_count = token_count + ?,
            last_used_at = datetime('now')
        WHERE id = ?
        "#,
    )
    .bind(tokens_used)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Record LLM provider error.
pub async fn record_llm_provider_error(pool: &DbPool, id: &str, error_message: &str) -> Result<()> {
    sqlx::query(
        r#"
        UPDATE llm_providers
        SET error_count = error_count + 1,
            last_error = ?,
            last_error_at = datetime('now'),
            updated_at = datetime('now')
        WHERE id = ?
        "#,
    )
    .bind(error_message)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Record successful embedding provider usage.
pub async fn record_embedding_provider_usage(
    pool: &DbPool,
    id: &str,
    tokens_used: i64,
) -> Result<()> {
    sqlx::query(
        r#"
        UPDATE embedding_providers
        SET request_count = request_count + 1,
            token_count = token_count + ?,
            last_used_at = datetime('now'),
            updated_at = datetime('now')
        WHERE id = ?
        "#,
    )
    .bind(tokens_used)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Record embedding provider error.
pub async fn record_embedding_provider_error(
    pool: &DbPool,
    id: &str,
    error_message: &str,
) -> Result<()> {
    sqlx::query(
        r#"
        UPDATE embedding_providers
        SET error_count = error_count + 1,
            last_error = ?,
            last_error_at = datetime('now'),
            updated_at = datetime('now')
        WHERE id = ?
        "#,
    )
    .bind(error_message)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Reset usage stats for an LLM provider.
pub async fn reset_llm_provider_stats(pool: &DbPool, id: &str) -> Result<()> {
    sqlx::query(
        r#"
        UPDATE llm_providers
        SET request_count = 0,
            token_count = 0,
            error_count = 0,
            last_error = NULL,
            last_error_at = NULL,
            updated_at = datetime('now')
        WHERE id = ?
        "#,
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Reset usage stats for an embedding provider.
pub async fn reset_embedding_provider_stats(pool: &DbPool, id: &str) -> Result<()> {
    sqlx::query(
        r#"
        UPDATE embedding_providers
        SET request_count = 0,
            token_count = 0,
            error_count = 0,
            last_error = NULL,
            last_error_at = NULL,
            updated_at = datetime('now')
        WHERE id = ?
        "#,
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{init_pool, migrate};

    async fn setup_test_db() -> DbPool {
        let pool = init_pool(":memory:").await.unwrap();
        migrate(&pool).await.unwrap();
        pool
    }

    #[tokio::test]
    async fn reconcile_updates_only_differing_api_key_rows() {
        let pool = setup_test_db().await;

        // Seeded row holding the original (now rotated-away) key.
        upsert_embedding_provider(
            &pool,
            CreateEmbeddingProvider {
                name: "gemini".to_string(),
                enabled: true,
                priority: 1,
                search_priority: None,
                auth_type: "api_key".to_string(),
                api_key: Some("key-april".to_string()),
                config: serde_json::json!({"model": "gemini-embedding-001"}),
            },
        )
        .await
        .unwrap();

        let env = vec![crate::config::EmbeddingProvider {
            name: "gemini".to_string(),
            base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
            model: "gemini-embedding-001".to_string(),
            api_key: "key-rotated".to_string(),
            priority: 1,
            search_priority: None,
        }];

        // Rotated env key overwrites the stored one.
        let updated = reconcile_embedding_provider_keys_from_env(&pool, &env)
            .await
            .unwrap();
        assert_eq!(updated, 1);
        let stored: String =
            sqlx::query_scalar("SELECT api_key FROM embedding_providers WHERE name = 'gemini'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, "key-rotated");

        // Matching key: no-op.
        let updated = reconcile_embedding_provider_keys_from_env(&pool, &env)
            .await
            .unwrap();
        assert_eq!(updated, 0);

        // Empty env key never clobbers a stored one.
        let mut env_empty = env.clone();
        env_empty[0].api_key = "  ".to_string();
        let updated = reconcile_embedding_provider_keys_from_env(&pool, &env_empty)
            .await
            .unwrap();
        assert_eq!(updated, 0);

        // OAuth rows are never altered even under the same name.
        upsert_embedding_provider(
            &pool,
            CreateEmbeddingProvider {
                name: "custom-oauth".to_string(),
                enabled: true,
                priority: 2,
                search_priority: None,
                auth_type: "oauth".to_string(),
                api_key: Some("oauth-token".to_string()),
                config: serde_json::json!({}),
            },
        )
        .await
        .unwrap();
        let mut env_oauth = env.clone();
        env_oauth[0].name = "custom-oauth".to_string();
        let updated = reconcile_embedding_provider_keys_from_env(&pool, &env_oauth)
            .await
            .unwrap();
        assert_eq!(updated, 0);
    }

    #[tokio::test]
    async fn reconcile_moves_stored_endpoint_to_proxy_and_back_preserving_other_config() {
        let pool = setup_test_db().await;
        let default_url = crate::config::DEFAULT_GEMINI_EMBEDDING_BASE_URL;
        let proxy_url = "https://proxy.example.com/gemini/v1beta";

        // Seeded row with default endpoint, custom model/dimension/search_priority, and API-set priority.
        upsert_embedding_provider(
            &pool,
            CreateEmbeddingProvider {
                name: "gemini".to_string(),
                enabled: false,
                priority: 7,
                search_priority: Some(3),
                auth_type: "api_key".to_string(),
                api_key: Some("shared-key".to_string()),
                config: serde_json::json!({
                    "model": "gemini-embedding-001",
                    "dimension": 768,
                    "endpoint": default_url
                }),
            },
        )
        .await
        .unwrap();

        // 1. Move to proxy with both key and endpoint changing (trailing slash normalized).
        let to_proxy = vec![crate::config::EmbeddingProvider {
            name: "gemini".to_string(),
            base_url: format!("{proxy_url}/"),
            model: "different-model-should-not-overwrite".to_string(),
            api_key: "p1m_tenant_key".to_string(),
            priority: 1,
            search_priority: Some(5),
        }];
        let updated = reconcile_embedding_provider_keys_from_env(&pool, &to_proxy)
            .await
            .unwrap();
        assert_eq!(updated, 1);

        let row = get_embedding_provider_by_name(&pool, "gemini")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.api_key.as_deref(), Some("p1m_tenant_key"));
        assert_eq!(row.endpoint().as_deref(), Some(proxy_url));
        // Non-credential/non-endpoint fields stay preserved.
        assert!(!row.is_enabled());
        assert_eq!(row.priority, 7);
        assert_eq!(row.model().as_deref(), Some("gemini-embedding-001"));
        assert_eq!(row.dimension(), Some(768));
        assert_eq!(row.search_priority(), Some(3));

        // Re-running with matching key and endpoint is a no-op.
        let updated = reconcile_embedding_provider_keys_from_env(&pool, &to_proxy)
            .await
            .unwrap();
        assert_eq!(updated, 0);

        // 2. Move BACK to default with ONLY the endpoint changing (same key).
        let back_to_default_same_key = vec![crate::config::EmbeddingProvider {
            name: "gemini".to_string(),
            base_url: default_url.to_string(),
            model: "gemini-embedding-001".to_string(),
            api_key: "p1m_tenant_key".to_string(),
            priority: 1,
            search_priority: Some(5),
        }];
        let updated = reconcile_embedding_provider_keys_from_env(&pool, &back_to_default_same_key)
            .await
            .unwrap();
        assert_eq!(updated, 1);

        let row = get_embedding_provider_by_name(&pool, "gemini")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.api_key.as_deref(), Some("p1m_tenant_key"));
        assert_eq!(row.endpoint().as_deref(), Some(default_url));
        assert_eq!(row.model().as_deref(), Some("gemini-embedding-001"));
        assert_eq!(row.dimension(), Some(768));
        assert_eq!(row.search_priority(), Some(3));

        // 3. Move to proxy with ONLY the endpoint changing (same key).
        let to_proxy_same_key = vec![crate::config::EmbeddingProvider {
            name: "gemini".to_string(),
            base_url: proxy_url.to_string(),
            model: "gemini-embedding-001".to_string(),
            api_key: "p1m_tenant_key".to_string(),
            priority: 1,
            search_priority: Some(5),
        }];
        let updated = reconcile_embedding_provider_keys_from_env(&pool, &to_proxy_same_key)
            .await
            .unwrap();
        assert_eq!(updated, 1);
        let row = get_embedding_provider_by_name(&pool, "gemini")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.endpoint().as_deref(), Some(proxy_url));

        // 4. Empty env key skips BOTH key and endpoint reconciliation.
        let empty_key = vec![crate::config::EmbeddingProvider {
            name: "gemini".to_string(),
            base_url: default_url.to_string(),
            model: "gemini-embedding-001".to_string(),
            api_key: "   ".to_string(),
            priority: 1,
            search_priority: Some(5),
        }];
        let updated = reconcile_embedding_provider_keys_from_env(&pool, &empty_key)
            .await
            .unwrap();
        assert_eq!(updated, 0);
        let row = get_embedding_provider_by_name(&pool, "gemini")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.api_key.as_deref(), Some("p1m_tenant_key"));
        assert_eq!(row.endpoint().as_deref(), Some(proxy_url));

        // 5. Empty base_url reconciles key without clobbering stored endpoint.
        let empty_base_url = vec![crate::config::EmbeddingProvider {
            name: "gemini".to_string(),
            base_url: "  ".to_string(),
            model: "gemini-embedding-001".to_string(),
            api_key: "key-only-update".to_string(),
            priority: 1,
            search_priority: Some(5),
        }];
        let updated = reconcile_embedding_provider_keys_from_env(&pool, &empty_base_url)
            .await
            .unwrap();
        assert_eq!(updated, 1);
        let row = get_embedding_provider_by_name(&pool, "gemini")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.api_key.as_deref(), Some("key-only-update"));
        assert_eq!(row.endpoint().as_deref(), Some(proxy_url));

        // 6. OAuth row is never altered (neither key nor endpoint).
        upsert_embedding_provider(
            &pool,
            CreateEmbeddingProvider {
                name: "oauth-embed".to_string(),
                enabled: true,
                priority: 2,
                search_priority: None,
                auth_type: "oauth".to_string(),
                api_key: Some("oauth-token".to_string()),
                config: serde_json::json!({"endpoint": default_url}),
            },
        )
        .await
        .unwrap();
        let oauth_env = vec![crate::config::EmbeddingProvider {
            name: "oauth-embed".to_string(),
            base_url: proxy_url.to_string(),
            model: "gemini-embedding-001".to_string(),
            api_key: "new-key".to_string(),
            priority: 2,
            search_priority: None,
        }];
        let updated = reconcile_embedding_provider_keys_from_env(&pool, &oauth_env)
            .await
            .unwrap();
        assert_eq!(updated, 0);
        let oauth_row = get_embedding_provider_by_name(&pool, "oauth-embed")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(oauth_row.endpoint().as_deref(), Some(default_url));
    }

    #[tokio::test]
    async fn reconcile_preserves_custom_endpoint_for_non_gemini_providers() {
        let pool = setup_test_db().await;
        let custom_endpoint = "https://custom-openai.example.com/v1";

        upsert_embedding_provider(
            &pool,
            CreateEmbeddingProvider {
                name: "openai".to_string(),
                enabled: true,
                priority: 2,
                search_priority: None,
                auth_type: "api_key".to_string(),
                api_key: Some("sk-old".to_string()),
                config: serde_json::json!({
                    "model": "text-embedding-3-small",
                    "endpoint": custom_endpoint
                }),
            },
        )
        .await
        .unwrap();

        let env = vec![crate::config::EmbeddingProvider {
            name: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            model: "text-embedding-3-small".to_string(),
            api_key: "sk-rotated".to_string(),
            priority: 2,
            search_priority: None,
        }];

        // Key is reconciled, but API-configured custom endpoint stays intact.
        let updated = reconcile_embedding_provider_keys_from_env(&pool, &env)
            .await
            .unwrap();
        assert_eq!(updated, 1);
        let row = get_embedding_provider_by_name(&pool, "openai")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.api_key.as_deref(), Some("sk-rotated"));
        assert_eq!(row.endpoint().as_deref(), Some(custom_endpoint));

        // Second run with same key is a no-op (does not reset endpoint).
        let updated = reconcile_embedding_provider_keys_from_env(&pool, &env)
            .await
            .unwrap();
        assert_eq!(updated, 0);
        let row = get_embedding_provider_by_name(&pool, "openai")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.endpoint().as_deref(), Some(custom_endpoint));
    }

    #[tokio::test]
    async fn reconcile_does_not_seed_new_env_provider_when_another_embedder_is_enabled() {
        let pool = setup_test_db().await;

        // An Ollama-indexed install already has an enabled ollama provider.
        create_embedding_provider(
            &pool,
            CreateEmbeddingProvider {
                name: "ollama".to_string(),
                enabled: true,
                priority: 10,
                search_priority: Some(1),
                auth_type: "api_key".to_string(),
                api_key: None,
                config: serde_json::json!({
                    "model": "nomic-embed-text:latest",
                    "endpoint": "http://ollama:11434"
                }),
            },
        )
        .await
        .unwrap();

        // Operator later adds GOOGLE_API_KEY (priority 1) while ollama is enabled.
        // Gemini must NOT be inserted, or it would silently take over indexing
        // and mix Gemini vectors into the Ollama collection.
        let env = vec![
            crate::config::EmbeddingProvider {
                name: "gemini".to_string(),
                base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
                model: "gemini-embedding-001".to_string(),
                api_key: "g-late-key".to_string(),
                priority: 1,
                search_priority: Some(5),
            },
            crate::config::EmbeddingProvider {
                name: "ollama".to_string(),
                base_url: "http://ollama:11434".to_string(),
                model: "nomic-embed-text:latest".to_string(),
                api_key: String::new(),
                priority: 10,
                search_priority: Some(1),
            },
        ];

        let changed = reconcile_embedding_provider_keys_from_env(&pool, &env)
            .await
            .unwrap();
        assert_eq!(changed, 0);
        assert!(
            get_embedding_provider_by_name(&pool, "gemini")
                .await
                .unwrap()
                .is_none(),
            "gemini must not be seeded while ollama is enabled"
        );
        let enabled = list_enabled_embedding_providers(&pool).await.unwrap();
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].name, "ollama");
    }

    #[tokio::test]
    async fn reconcile_seeds_new_env_providers_when_no_embedder_is_enabled_and_preserves_disabled_rows(
    ) {
        let pool = setup_test_db().await;

        // Only a disabled openrouter row exists (e.g. operator disabled old embedder).
        create_embedding_provider(
            &pool,
            CreateEmbeddingProvider {
                name: "openrouter".to_string(),
                enabled: false,
                priority: 3,
                search_priority: None,
                auth_type: "api_key".to_string(),
                api_key: Some("or-key".to_string()),
                config: serde_json::json!({"model": "openai/text-embedding-3-small"}),
            },
        )
        .await
        .unwrap();

        // With no enabled embedder, adding GOOGLE_API_KEY and OLLAMA_URL seeds them
        // while keeping the disabled openrouter row disabled.
        let env = vec![
            crate::config::EmbeddingProvider {
                name: "gemini".to_string(),
                base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
                model: "gemini-embedding-001".to_string(),
                api_key: "g-late-key".to_string(),
                priority: 1,
                search_priority: Some(5),
            },
            crate::config::EmbeddingProvider {
                name: "openrouter".to_string(),
                base_url: "https://openrouter.ai/api/v1".to_string(),
                model: "openai/text-embedding-3-small".to_string(),
                api_key: "or-key".to_string(),
                priority: 3,
                search_priority: None,
            },
            crate::config::EmbeddingProvider {
                name: "ollama".to_string(),
                base_url: "http://ollama:11434/".to_string(),
                model: "nomic-embed-text:latest".to_string(),
                api_key: String::new(),
                priority: 10,
                search_priority: Some(1),
            },
        ];

        let changed = reconcile_embedding_provider_keys_from_env(&pool, &env)
            .await
            .unwrap();
        assert_eq!(changed, 2, "gemini and ollama seeded, openrouter unchanged");

        let gemini = get_embedding_provider_by_name(&pool, "gemini")
            .await
            .unwrap()
            .unwrap();
        assert!(gemini.is_enabled());
        assert_eq!(gemini.api_key.as_deref(), Some("g-late-key"));

        let ollama = get_embedding_provider_by_name(&pool, "ollama")
            .await
            .unwrap()
            .unwrap();
        assert!(ollama.is_enabled());
        assert_eq!(ollama.api_key, None);
        assert_eq!(ollama.endpoint().as_deref(), Some("http://ollama:11434"));

        // Explicitly disabled openrouter row stayed disabled.
        let openrouter = get_embedding_provider_by_name(&pool, "openrouter")
            .await
            .unwrap()
            .unwrap();
        assert!(!openrouter.is_enabled());

        // Deleting gemini via API while ollama remains enabled keeps gemini deleted
        // on the next boot even if GOOGLE_API_KEY stays in env.
        delete_embedding_provider(&pool, &gemini.id).await.unwrap();
        let after_delete = reconcile_embedding_provider_keys_from_env(&pool, &env)
            .await
            .unwrap();
        assert_eq!(after_delete, 0);
        assert!(
            get_embedding_provider_by_name(&pool, "gemini")
                .await
                .unwrap()
                .is_none(),
            "deleted provider must not be resurrected while another embedder is enabled"
        );
    }

    #[tokio::test]
    async fn test_create_and_get_llm_provider() {
        let pool = setup_test_db().await;

        let input = CreateLlmProvider {
            name: "openai".to_string(),
            enabled: true,
            priority: 1,
            auth_type: "api_key".to_string(),
            api_key: Some("sk-test-key".to_string()),
            config: serde_json::json!({
                "model": "gpt-4o-mini",
                "endpoint": "https://api.openai.com/v1"
            }),
            projects_only: false,
        };

        let provider = create_llm_provider(&pool, input).await.unwrap();
        assert_eq!(provider.name, "openai");
        assert!(provider.is_enabled());

        let fetched = get_llm_provider(&pool, &provider.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fetched.id, provider.id);
        assert_eq!(fetched.model(), Some("gpt-4o-mini".to_string()));
    }

    #[tokio::test]
    async fn test_list_enabled_providers() {
        let pool = setup_test_db().await;

        // Create enabled provider
        create_llm_provider(
            &pool,
            CreateLlmProvider {
                name: "gemini".to_string(),
                enabled: true,
                priority: 1,
                auth_type: "api_key".to_string(),
                api_key: None,
                config: serde_json::json!({}),
                projects_only: false,
            },
        )
        .await
        .unwrap();

        // Create disabled provider
        create_llm_provider(
            &pool,
            CreateLlmProvider {
                name: "openai".to_string(),
                enabled: false,
                priority: 2,
                auth_type: "api_key".to_string(),
                api_key: None,
                config: serde_json::json!({}),
                projects_only: false,
            },
        )
        .await
        .unwrap();

        let enabled = list_enabled_llm_providers(&pool).await.unwrap();
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].name, "gemini");
    }

    #[tokio::test]
    async fn test_upsert_provider() {
        let pool = setup_test_db().await;

        let input = CreateLlmProvider {
            name: "anthropic".to_string(),
            enabled: true,
            priority: 2,
            auth_type: "api_key".to_string(),
            api_key: Some("key-1".to_string()),
            config: serde_json::json!({"model": "claude-3-5-haiku"}),
            projects_only: false,
        };

        // First insert
        let p1 = upsert_llm_provider(&pool, input.clone()).await.unwrap();
        assert_eq!(p1.api_key, Some("key-1".to_string()));

        // Upsert with new key
        let input2 = CreateLlmProvider {
            name: "anthropic".to_string(),
            enabled: true,
            priority: 1, // Changed priority
            auth_type: "api_key".to_string(),
            api_key: Some("key-2".to_string()),
            config: serde_json::json!({"model": "claude-3-5-sonnet"}),
            projects_only: false,
        };

        let p2 = upsert_llm_provider(&pool, input2).await.unwrap();
        assert_eq!(p2.id, p1.id); // Same ID
        assert_eq!(p2.priority, 1); // Updated priority
        assert_eq!(p2.api_key, Some("key-2".to_string())); // Updated key
    }

    #[tokio::test]
    async fn test_oauth_state_lifecycle() {
        let pool = setup_test_db().await;

        let state = CreateProviderOAuthState {
            id: "state-1".to_string(),
            state: "random-state-token".to_string(),
            provider_type: "llm".to_string(),
            provider_name: "anthropic".to_string(),
            pkce_verifier: Some("verifier-123".to_string()),
            redirect_uri: Some("http://localhost:8765/callback".to_string()),
            user_id: None,
            expires_at: Utc::now() + chrono::Duration::minutes(10),
        };

        let created = create_provider_oauth_state(&pool, state).await.unwrap();
        assert_eq!(created.provider_name, "anthropic");

        let fetched = get_valid_provider_oauth_state(&pool, "random-state-token")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fetched.pkce_verifier, Some("verifier-123".to_string()));

        delete_provider_oauth_state(&pool, "random-state-token")
            .await
            .unwrap();

        let deleted = get_provider_oauth_state(&pool, "random-state-token")
            .await
            .unwrap();
        assert!(deleted.is_none());
    }

    #[tokio::test]
    async fn a_provider_named_by_a_project_cannot_be_deleted() {
        let pool = setup_test_db().await;
        sqlx::query(
            "INSERT INTO projects (id, slug, name, provider, root_path) VALUES ('p', 'p', 'P', 'local', '/tmp/p')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let provider = create_llm_provider(
            &pool,
            CreateLlmProvider {
                name: "own".to_string(),
                enabled: true,
                priority: 1,
                auth_type: "api_key".to_string(),
                api_key: Some("key".to_string()),
                config: serde_json::json!({"provider_type": "openai_compat"}),
                projects_only: true,
            },
        )
        .await
        .unwrap();
        crate::db::set_project_llm_provider_id(&pool, "p", Some(&provider.id))
            .await
            .unwrap();

        assert!(matches!(
            delete_llm_provider(&pool, &provider.id).await.unwrap_err(),
            Error::Conflict(_)
        ));
        assert_eq!(
            crate::db::get_project_llm_provider_id(&pool, "p")
                .await
                .unwrap()
                .as_deref(),
            Some(provider.id.as_str()),
            "a refused delete leaves the project's choice alone"
        );

        crate::db::set_project_llm_provider_id(&pool, "p", None)
            .await
            .unwrap();
        delete_llm_provider(&pool, &provider.id).await.unwrap();
    }

    /// Startup matches the server's own credentials to rows by name. A row
    /// reserved for chosen projects may carry the same name with another
    /// account's key, and must come out of startup exactly as it went in.
    #[tokio::test]
    async fn startup_never_touches_a_projects_only_provider() {
        let env = |name: &str| crate::config::LlmProvider {
            name: name.to_string(),
            provider_type: None,
            base_url: "https://server.example/v1".to_string(),
            model: "server-model".to_string(),
            api_key: "server-key".to_string(),
            priority: 1,
            extra_headers: None,
        };
        for enabled in [true, false] {
            let pool = setup_test_db().await;
            let mut before = Vec::new();
            for name in ["openai", "claudecode"] {
                let row = create_llm_provider(
                    &pool,
                    CreateLlmProvider {
                        name: name.to_string(),
                        enabled,
                        priority: 7,
                        auth_type: "api_key".to_string(),
                        api_key: Some("project-key".to_string()),
                        config: serde_json::json!({"model": "project-model"}),
                        projects_only: true,
                    },
                )
                .await
                .unwrap();
                before.push(serde_json::to_value(row).unwrap());
            }

            let env_providers = [env("openai"), env("anthropic")];
            assert_eq!(
                reconcile_llm_provider_keys_from_env(&pool, &env_providers)
                    .await
                    .unwrap(),
                0
            );
            let seeded = seed_llm_providers_from_env(&pool, &env_providers)
                .await
                .unwrap();
            assert_eq!(seeded.len(), 1, "the server's other providers still seed");
            assert_eq!(seeded[0].name, "anthropic");
            seed_claudecode_provider_at_startup(&pool, "server-token", None)
                .await
                .unwrap();

            for row in before {
                let id = row["id"].as_str().unwrap();
                let after = get_llm_provider(&pool, id).await.unwrap().unwrap();
                assert_eq!(serde_json::to_value(after).unwrap(), row);
            }
        }
    }

    /// The other side: rows of the server's own still follow the environment,
    /// and an admin's token import still reaches a reserved row.
    #[tokio::test]
    async fn startup_still_updates_the_servers_own_providers() {
        let pool = setup_test_db().await;
        let input = CreateLlmProvider {
            name: "openai".to_string(),
            enabled: true,
            priority: 1,
            auth_type: "api_key".to_string(),
            api_key: Some("old-key".to_string()),
            config: serde_json::json!({}),
            projects_only: false,
        };
        let row = create_llm_provider(&pool, input).await.unwrap();
        let env = crate::config::LlmProvider {
            name: "openai".to_string(),
            provider_type: None,
            base_url: "https://server.example/v1".to_string(),
            model: "m".to_string(),
            api_key: "new-key".to_string(),
            priority: 1,
            extra_headers: None,
        };
        assert_eq!(
            reconcile_llm_provider_keys_from_env(&pool, &[env])
                .await
                .unwrap(),
            1
        );
        let after = get_llm_provider(&pool, &row.id).await.unwrap().unwrap();
        assert_eq!(after.api_key.as_deref(), Some("new-key"));

        seed_claudecode_provider_at_startup(&pool, "first", None)
            .await
            .unwrap();
        let claudecode = get_llm_provider_by_name(&pool, "claudecode")
            .await
            .unwrap()
            .unwrap();
        update_llm_provider(
            &pool,
            &claudecode.id,
            UpdateLlmProvider {
                projects_only: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let imported = seed_claudecode_provider_async(&pool, "imported", None)
            .await
            .unwrap();
        assert_eq!(imported.oauth_access_token.as_deref(), Some("imported"));
        assert_eq!(imported.projects_only, 1);
    }
}
