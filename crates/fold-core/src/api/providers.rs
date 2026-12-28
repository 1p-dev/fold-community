//! Provider Configuration Routes
//!
//! CRUD operations for LLM and embedding providers in the Fold system.
//! Also handles OAuth authentication flows for providers that support it.
//!
//! Routes:
//! - GET /providers/llm - List all LLM providers
//! - POST /providers/llm - Create LLM provider
//! - GET /providers/llm/:id - Get LLM provider details
//! - PUT /providers/llm/:id - Update LLM provider
//! - DELETE /providers/llm/:id - Delete LLM provider
//! - POST /providers/llm/:id/test - Test LLM provider connection
//! - GET /providers/llm/token-usage - LLM usage by provider and project, last 7 days
//!
//! - GET /providers/embedding - List all embedding providers
//! - POST /providers/embedding - Create embedding provider
//! - GET /providers/embedding/:id - Get embedding provider details
//! - PUT /providers/embedding/:id - Update embedding provider
//! - DELETE /providers/embedding/:id - Delete embedding provider
//! - POST /providers/embedding/:id/test - Test embedding provider connection
//!
//! OAuth routes (admin-only):
//! - GET /providers/:type/:name/oauth/authorize - Start OAuth flow (admin auth via header, query param, or session)

use std::net::{IpAddr, SocketAddr};
use std::time::Instant;

use axum::{
    extract::{ConnectInfo, OriginalUri, Path, Query, State},
    http::{header::AUTHORIZATION, HeaderMap},
    response::Redirect,
    routing::{get, post},
    Json, Router,
};
use axum_extra::extract::CookieJar;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as JsonValue};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::db::{
    create_embedding_provider, create_llm_provider, create_provider_oauth_state,
    delete_embedding_provider, delete_llm_provider, get_embedding_provider, get_llm_provider,
    get_llm_provider_by_name, list_embedding_providers, list_llm_provider_token_usage,
    list_llm_providers, seed_claudecode_provider_async, update_embedding_provider,
    update_llm_provider, CreateEmbeddingProvider, CreateLlmProvider, CreateProviderOAuthState,
    LlmProviderRow, LlmProviderTokenUsage, UpdateEmbeddingProvider, UpdateLlmProvider,
    TOKEN_USAGE_RETENTION_DAYS,
};
use crate::middleware::AuthUser;
use crate::services::{ClaudeCodeInfo, ClaudeCodeService};
use crate::{AppState, Error, Result};

// ============================================================================
// Anthropic OAuth Constants
// ============================================================================

/// Anthropic OAuth client ID (public, same for all implementations)
const ANTHROPIC_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

/// Anthropic OAuth redirect URI
const ANTHROPIC_REDIRECT_URI: &str = "https://console.anthropic.com/oauth/code/callback";

/// Anthropic OAuth authorization endpoint (Claude Max/Pro)
const ANTHROPIC_AUTH_URL_MAX: &str = "https://claude.ai/oauth/authorize";

/// Anthropic OAuth authorization endpoint (Console/API key creation)
const ANTHROPIC_AUTH_URL_CONSOLE: &str = "https://console.anthropic.com/oauth/authorize";

/// OAuth scopes for Anthropic
const ANTHROPIC_SCOPES: &[&str] = &["org:create_api_key", "user:profile", "user:inference"];

// ============================================================================
// Routes
// ============================================================================

/// Build provider management routes (requires authentication).
pub fn routes() -> Router<AppState> {
    Router::new()
        // LLM provider routes
        .route("/llm", get(list_llm).post(create_llm))
        .route("/llm/:id", get(get_llm).put(update_llm).delete(delete_llm))
        .route("/llm/:id/test", post(test_llm))
        .route("/llm/token-usage", get(llm_token_usage))
        // Claude Code token management
        .route("/llm/claudecode/status", get(claudecode_status))
        .route("/llm/claudecode/import", post(import_claudecode_token))
        .route(
            "/llm/claudecode/auto-import",
            post(auto_import_claudecode_token),
        )
        // Embedding provider routes
        .route("/embedding", get(list_embedding).post(create_embedding))
        .route(
            "/embedding/:id",
            get(get_embedding)
                .put(update_embedding)
                .delete(delete_embedding),
        )
        .route("/embedding/:id/test", post(test_embedding))
}

/// Build admin-only provider OAuth authorize routes.
///
/// The authorize handler enforces global admin authentication directly so it can
/// accept the query-parameter API key for browser-navigation redirects in addition
/// to `Authorization: Bearer` headers and the `fold_session` cookie. The unused
/// public `/providers/oauth/callback` route has been removed.
pub fn oauth_authorize_routes() -> Router<AppState> {
    Router::new().route(
        "/:provider_type/:provider_name/oauth/authorize",
        get(oauth_authorize),
    )
}

// ============================================================================
// Request/Response Types
// ============================================================================

/// Request to create a new LLM provider.
#[derive(Debug, Deserialize)]
pub struct CreateLlmProviderRequest {
    /// Provider name. Either a provider type (gemini, openai, anthropic, openrouter,
    /// claudecode, ollama, openai_compat) or, with `provider_type` set, a label of your
    /// own, so one server can hold several accounts of the same type.
    pub name: String,
    /// Provider type when `name` is a label. May also be passed as `config.provider_type`.
    pub provider_type: Option<String>,
    /// Serve only the projects that name this provider. It then never joins the server's
    /// default list, so no other project's calls reach this account.
    #[serde(default)]
    pub projects_only: bool,
    /// Whether the provider is enabled
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Priority (lower = higher priority)
    #[serde(default)]
    pub priority: i32,
    /// Authentication type: api_key or oauth
    #[serde(default = "default_api_key")]
    pub auth_type: String,
    /// API key (for api_key auth type)
    pub api_key: Option<String>,
    /// Optional per-provider HTTP request timeout in seconds (overrides `LLM_REQUEST_TIMEOUT_SECS`).
    /// May also be passed as `config.timeout_secs`.
    pub timeout_secs: Option<u64>,
    /// Provider-specific configuration
    #[serde(default = "default_config")]
    pub config: JsonValue,
}

/// Request to update an LLM provider.
#[derive(Debug, Deserialize)]
pub struct UpdateLlmProviderRequest {
    pub enabled: Option<bool>,
    /// Serve only the projects that name this provider.
    pub projects_only: Option<bool>,
    pub priority: Option<i32>,
    pub api_key: Option<String>,
    /// Optional per-provider HTTP request timeout in seconds (overrides `LLM_REQUEST_TIMEOUT_SECS`).
    /// May also be passed as `config.timeout_secs`.
    pub timeout_secs: Option<u64>,
    pub config: Option<JsonValue>,
}

/// Request to create a new embedding provider.
#[derive(Debug, Deserialize)]
pub struct CreateEmbeddingProviderRequest {
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Priority for indexing (lower = higher priority).
    #[serde(default)]
    pub priority: i32,
    /// Priority for search queries (lower = higher priority).
    /// Use this to prefer fast local providers (e.g., Ollama) for search
    /// while using higher-quality providers (e.g., OpenAI) for indexing.
    pub search_priority: Option<i32>,
    #[serde(default = "default_api_key")]
    pub auth_type: String,
    pub api_key: Option<String>,
    #[serde(default = "default_config")]
    pub config: JsonValue,
}

/// Request to update an embedding provider.
#[derive(Debug, Deserialize)]
pub struct UpdateEmbeddingProviderRequest {
    pub enabled: Option<bool>,
    pub priority: Option<i32>,
    /// Priority for search queries (lower = higher priority).
    pub search_priority: Option<i32>,
    pub api_key: Option<String>,
    pub config: Option<JsonValue>,
}

/// Request to import a Claude Code OAuth token.
/// Users can paste their token from `claude code setup-token` or ~/.claude/.credentials.json
#[derive(Debug, Deserialize)]
pub struct ImportClaudeCodeTokenRequest {
    /// The OAuth access token from Claude Code
    pub access_token: String,
    /// Optional refresh token
    #[allow(dead_code)]
    pub refresh_token: Option<String>,
    /// Optional subscription type (max, pro)
    pub subscription_type: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_api_key() -> String {
    "api_key".to_string()
}

fn default_config() -> JsonValue {
    json!({})
}

/// LLM provider response (excludes sensitive fields).
#[derive(Debug, Serialize)]
pub struct LlmProviderResponse {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// True when only the projects that name this provider use it.
    pub projects_only: bool,
    pub priority: i32,
    pub auth_type: String,
    pub has_api_key: bool,
    pub has_oauth_token: bool,
    pub oauth_token_expired: bool,
    pub config: JsonValue,
    // Usage stats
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

/// Embedding provider response (excludes sensitive fields).
#[derive(Debug, Serialize)]
pub struct EmbeddingProviderResponse {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// Priority for indexing (lower = higher priority).
    pub priority: i32,
    /// Priority for search queries (lower = higher priority).
    /// If None, uses the same priority as indexing.
    pub search_priority: Option<i32>,
    pub auth_type: String,
    pub has_api_key: bool,
    pub has_oauth_token: bool,
    pub oauth_token_expired: bool,
    pub config: JsonValue,
    // Usage stats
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

/// Provider test result with detailed diagnostics.
#[derive(Debug, Serialize)]
pub struct ProviderTestResponse {
    pub success: bool,
    pub message: String,
    pub latency_ms: Option<u64>,
    pub model: Option<String>,
    pub response_preview: Option<String>,
    pub error_code: Option<String>,
    pub error_details: Option<String>,
    pub usage: Option<ProviderTestUsage>,
}

/// Usage info from test request.
#[derive(Debug, Serialize)]
pub struct ProviderTestUsage {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
}

/// OAuth authorization query parameters.
#[derive(Debug, Deserialize)]
pub struct OAuthAuthorizeQuery {
    /// OAuth mode: "max" (Claude Pro/Max) or "console" (API key creation)
    #[serde(default = "default_oauth_mode")]
    pub mode: String,
    /// Optional redirect URI; only the fixed Anthropic console callback URI is permitted.
    pub redirect_uri: Option<String>,
    /// API token for browser-navigation authentication.
    pub token: Option<String>,
}

fn default_oauth_mode() -> String {
    "max".to_string()
}

// ============================================================================
// LLM Provider Handlers
// ============================================================================

/// List all LLM providers.
#[axum::debug_handler]
async fn list_llm(State(state): State<AppState>) -> Result<Json<Vec<LlmProviderResponse>>> {
    let providers = list_llm_providers(&state.db).await?;

    let responses: Vec<LlmProviderResponse> = providers
        .into_iter()
        .map(|p| {
            // Capture borrowed values before moving
            let enabled = p.is_enabled();
            let has_api_key = p.api_key.is_some();
            let has_oauth_token = p.oauth_access_token.is_some();
            let oauth_token_expired = p.is_oauth_token_expired();
            let config_json = serde_json::from_str(&p.config).unwrap_or(json!({}));
            LlmProviderResponse {
                id: p.id,
                name: p.name,
                enabled,
                projects_only: p.projects_only != 0,
                priority: p.priority,
                auth_type: p.auth_type,
                has_api_key,
                has_oauth_token,
                oauth_token_expired,
                config: config_json,
                request_count: p.request_count,
                token_count: p.token_count,
                error_count: p.error_count,
                last_error: p.last_error,
                last_error_at: p.last_error_at,
                created_at: p.created_at,
                updated_at: p.updated_at,
                last_used_at: p.last_used_at,
            }
        })
        .collect();

    Ok(Json(responses))
}

/// Validate optional LLM provider config fields (such as `timeout_secs`).
fn validate_llm_config(config: &mut JsonValue, top_level_timeout_secs: Option<u64>) -> Result<()> {
    if let Some(secs) = top_level_timeout_secs {
        if secs == 0 {
            return Err(Error::Validation(
                "Invalid timeout_secs: must be a positive integer".into(),
            ));
        }
        if let Some(obj) = config.as_object_mut() {
            obj.insert("timeout_secs".to_string(), json!(secs));
        }
    }
    if let Some(obj) = config.as_object() {
        if let Some(val) = obj.get("timeout_secs") {
            if !val.is_null() {
                match val.as_u64() {
                    Some(secs) if secs > 0 => {}
                    _ => {
                        return Err(Error::Validation(
                            "Invalid config.timeout_secs: must be a positive integer".into(),
                        ));
                    }
                }
            }
        }
        if let Some(val) = obj.get("disable_prompt_caching") {
            if !val.is_null() && !val.is_boolean() {
                return Err(Error::Validation(
                    "Invalid config.disable_prompt_caching: must be a boolean".into(),
                ));
            }
        }
        if let Some(val) = obj.get("summary_max_tokens") {
            if !val.is_null() {
                match val.as_u64() {
                    Some(n) if n > 0 && n <= u32::MAX as u64 => {}
                    _ => {
                        return Err(Error::Validation(
                            "Invalid config.summary_max_tokens: must be a positive integer".into(),
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// LLM provider types Fold can call.
const LLM_PROVIDER_TYPES: &[&str] = &[
    "gemini",
    "openai",
    "anthropic",
    "openrouter",
    "claudecode",
    "ollama",
    "openai_compat",
];

/// Longest label a provider may have.
const MAX_LLM_PROVIDER_LABEL_LEN: usize = 64;

/// Check a new provider's name and type, and store the type in `config`, where
/// the LLM service reads it, when the name is a label.
///
/// A name that is itself a type can't label another one through
/// `provider_type`: startup matches environment keys to providers by name, and
/// would write one vendor's key onto another's. Without that field such a name
/// keeps its config untouched, as before labels existed.
fn resolve_llm_provider_type(
    name: &str,
    provider_type: Option<&str>,
    config: &mut JsonValue,
) -> Result<()> {
    if provider_type.is_none() && LLM_PROVIDER_TYPES.contains(&name) {
        return Ok(());
    }
    let provider_type = match (provider_type, config.get("provider_type")) {
        (Some(provider_type), _) => Some(provider_type.to_string()),
        (None, None | Some(JsonValue::Null)) => None,
        (None, Some(value)) => Some(
            value
                .as_str()
                .ok_or_else(|| {
                    Error::Validation("Invalid config.provider_type: must be a string".into())
                })?
                .to_string(),
        ),
    };
    let Some(provider_type) = provider_type else {
        return Err(Error::Validation(format!(
            "Invalid provider name '{}'. Use one of {:?}, or set provider_type to one of them to use a label of your own",
            name, LLM_PROVIDER_TYPES
        )));
    };
    if !LLM_PROVIDER_TYPES.contains(&provider_type.as_str()) {
        return Err(Error::Validation(format!(
            "Invalid provider type '{}'. Must be one of: {:?}",
            provider_type, LLM_PROVIDER_TYPES
        )));
    }
    if name != provider_type && LLM_PROVIDER_TYPES.contains(&name) {
        return Err(Error::Validation(format!(
            "Provider name '{}' is a provider type and can't label a '{}' provider",
            name, provider_type
        )));
    }
    if name.is_empty()
        || name.len() > MAX_LLM_PROVIDER_LABEL_LEN
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(Error::Validation(format!(
            "Invalid provider name: use 1 to {MAX_LLM_PROVIDER_LABEL_LEN} letters, digits, hyphens or underscores"
        )));
    }
    let Some(config) = config.as_object_mut() else {
        return Err(Error::Validation(
            "Invalid config: must be a JSON object".into(),
        ));
    };
    config.insert("provider_type".to_string(), json!(provider_type));
    Ok(())
}

/// Carry a labelled provider's type into a replacement config that leaves it
/// out. Without it the label would be read as the type, and the key sent to
/// the fallback endpoint of an unknown type.
fn keep_llm_provider_type(current: &LlmProviderRow, config: &mut JsonValue) {
    let Some(provider_type) = current
        .config_json()
        .ok()
        .and_then(|config| config.get("provider_type").cloned())
    else {
        return;
    };
    if let Some(config) = config.as_object_mut() {
        if config.get("provider_type").is_none_or(JsonValue::is_null) {
            config.insert("provider_type".to_string(), provider_type);
        }
    }
}

/// Create a new LLM provider.
#[axum::debug_handler]
async fn create_llm(
    State(state): State<AppState>,
    Json(mut req): Json<CreateLlmProviderRequest>,
) -> Result<Json<LlmProviderResponse>> {
    resolve_llm_provider_type(&req.name, req.provider_type.as_deref(), &mut req.config)?;
    validate_llm_config(&mut req.config, req.timeout_secs)?;

    let provider = create_llm_provider(
        &state.db,
        CreateLlmProvider {
            name: req.name,
            enabled: req.enabled,
            priority: req.priority,
            auth_type: req.auth_type,
            api_key: req.api_key,
            config: req.config,
            projects_only: req.projects_only,
        },
    )
    .await?;

    info!(provider_id = %provider.id, name = %provider.name, "Created LLM provider");

    // Refresh in-memory provider cache so next operation uses new provider
    if let Err(e) = state.llm.refresh_providers().await {
        warn!(error = %e, "Failed to refresh LLM provider cache");
    }

    // Capture borrowed values before moving
    let enabled = provider.is_enabled();
    let has_api_key = provider.api_key.is_some();
    let has_oauth_token = provider.oauth_access_token.is_some();
    let oauth_token_expired = provider.is_oauth_token_expired();
    let config_json = serde_json::from_str(&provider.config).unwrap_or(json!({}));

    Ok(Json(LlmProviderResponse {
        id: provider.id,
        name: provider.name,
        enabled,
        projects_only: provider.projects_only != 0,
        priority: provider.priority,
        auth_type: provider.auth_type,
        has_api_key,
        has_oauth_token,
        oauth_token_expired,
        config: config_json,
        request_count: provider.request_count,
        token_count: provider.token_count,
        error_count: provider.error_count,
        last_error: provider.last_error,
        last_error_at: provider.last_error_at,
        created_at: provider.created_at,
        updated_at: provider.updated_at,
        last_used_at: provider.last_used_at,
    }))
}

/// Get an LLM provider by ID.
#[axum::debug_handler]
async fn get_llm(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<LlmProviderResponse>> {
    let provider = get_llm_provider(&state.db, &id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("LLM provider not found: {}", id)))?;

    // Capture borrowed values before moving
    let enabled = provider.is_enabled();
    let has_api_key = provider.api_key.is_some();
    let has_oauth_token = provider.oauth_access_token.is_some();
    let oauth_token_expired = provider.is_oauth_token_expired();
    let config_json = serde_json::from_str(&provider.config).unwrap_or(json!({}));

    Ok(Json(LlmProviderResponse {
        id: provider.id,
        name: provider.name,
        enabled,
        projects_only: provider.projects_only != 0,
        priority: provider.priority,
        auth_type: provider.auth_type,
        has_api_key,
        has_oauth_token,
        oauth_token_expired,
        config: config_json,
        request_count: provider.request_count,
        token_count: provider.token_count,
        error_count: provider.error_count,
        last_error: provider.last_error,
        last_error_at: provider.last_error_at,
        created_at: provider.created_at,
        updated_at: provider.updated_at,
        last_used_at: provider.last_used_at,
    }))
}

/// Make a saved provider change take effect, and tell the admin when it
/// couldn't. Until then calls still use the previous list, so a provider just
/// disabled or reserved for chosen projects would go on paying for others.
async fn apply_saved_llm_providers(state: &AppState) -> Result<()> {
    state.llm.refresh_providers().await.map_err(|error| {
        warn!(%error, "Failed to refresh LLM provider cache");
        Error::Internal(
            "The change was saved but isn't in effect yet: calls still use the previous providers. Save the provider again or restart Fold."
                .to_string(),
        )
    })
}

/// Update an LLM provider.
#[axum::debug_handler]
async fn update_llm(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(mut req): Json<UpdateLlmProviderRequest>,
) -> Result<Json<LlmProviderResponse>> {
    if let Some(secs) = req.timeout_secs {
        if secs == 0 {
            return Err(Error::Validation(
                "Invalid timeout_secs: must be a positive integer".into(),
            ));
        }
        let mut cfg = match req.config.take() {
            Some(c) => c,
            None => get_llm_provider(&state.db, &id)
                .await?
                .ok_or_else(|| Error::NotFound(format!("LLM provider not found: {}", id)))?
                .config_json()
                .unwrap_or(json!({})),
        };
        validate_llm_config(&mut cfg, Some(secs))?;
        req.config = Some(cfg);
    } else if let Some(ref mut cfg) = req.config {
        validate_llm_config(cfg, None)?;
    }
    if let Some(ref mut cfg) = req.config {
        let current = get_llm_provider(&state.db, &id)
            .await?
            .ok_or_else(|| Error::NotFound(format!("LLM provider not found: {}", id)))?;
        keep_llm_provider_type(&current, cfg);
    }

    let provider = update_llm_provider(
        &state.db,
        &id,
        UpdateLlmProvider {
            enabled: req.enabled,
            priority: req.priority,
            api_key: req.api_key,
            config: req.config,
            projects_only: req.projects_only,
            ..Default::default()
        },
    )
    .await?;

    info!(provider_id = %provider.id, "Updated LLM provider");

    // Refresh in-memory provider cache so next operation uses updated config
    apply_saved_llm_providers(&state).await?;

    // Capture borrowed values before moving
    let enabled = provider.is_enabled();
    let has_api_key = provider.api_key.is_some();
    let has_oauth_token = provider.oauth_access_token.is_some();
    let oauth_token_expired = provider.is_oauth_token_expired();
    let config_json = serde_json::from_str(&provider.config).unwrap_or(json!({}));

    Ok(Json(LlmProviderResponse {
        id: provider.id,
        name: provider.name,
        enabled,
        projects_only: provider.projects_only != 0,
        priority: provider.priority,
        auth_type: provider.auth_type,
        has_api_key,
        has_oauth_token,
        oauth_token_expired,
        config: config_json,
        request_count: provider.request_count,
        token_count: provider.token_count,
        error_count: provider.error_count,
        last_error: provider.last_error,
        last_error_at: provider.last_error_at,
        created_at: provider.created_at,
        updated_at: provider.updated_at,
        last_used_at: provider.last_used_at,
    }))
}

/// Delete an LLM provider.
#[axum::debug_handler]
async fn delete_llm(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<JsonValue>> {
    delete_llm_provider(&state.db, &id).await?;
    info!(provider_id = %id, "Deleted LLM provider");

    // Refresh in-memory provider cache so deleted provider is no longer used
    apply_saved_llm_providers(&state).await?;

    Ok(Json(json!({ "deleted": true })))
}

/// LLM usage by provider and project.
#[derive(Debug, Serialize)]
pub struct LlmTokenUsageResponse {
    pub from: chrono::DateTime<Utc>,
    pub until: chrono::DateTime<Utc>,
    pub usage: Vec<LlmProviderTokenUsage>,
}

/// Who paid for what: successful LLM calls by provider and project, over the
/// days Fold keeps usage rows.
#[axum::debug_handler]
async fn llm_token_usage(State(state): State<AppState>) -> Result<Json<LlmTokenUsageResponse>> {
    let until = Utc::now();
    let from = until - chrono::Duration::days(TOKEN_USAGE_RETENTION_DAYS);
    let usage = list_llm_provider_token_usage(&state.db, from).await?;
    Ok(Json(LlmTokenUsageResponse { from, until, usage }))
}

/// Test an LLM provider connection by making a real API call.
#[axum::debug_handler]
async fn test_llm(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProviderTestResponse>> {
    let provider = get_llm_provider(&state.db, &id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("LLM provider not found: {}", id)))?;

    // Resolve provider_type early for credential checking
    let provider_type_for_cred = provider
        .config_json()
        .ok()
        .and_then(|c| {
            c.get("provider_type")
                .and_then(|t| t.as_str())
                .map(String::from)
        })
        .unwrap_or_else(|| provider.name.clone());

    // Check if provider has credentials (some types like openai_compat don't require them)
    let no_auth_required = matches!(provider_type_for_cred.as_str(), "ollama" | "openai_compat");
    let api_key = provider
        .api_key
        .as_ref()
        .or(provider.oauth_access_token.as_ref());
    if api_key.is_none() && !no_auth_required {
        return Ok(Json(ProviderTestResponse {
            success: false,
            message: "No credentials configured".to_string(),
            latency_ms: None,
            model: None,
            response_preview: None,
            error_code: Some("NO_CREDENTIALS".to_string()),
            error_details: Some("Provider has no API key or OAuth token configured".to_string()),
            usage: None,
        }));
    }
    let api_key_str;
    let api_key: &str = match api_key {
        Some(k) => k.as_str(),
        None => {
            api_key_str = String::new();
            &api_key_str
        }
    };

    // Get model with default fallback
    let model = provider
        .model()
        .unwrap_or_else(|| default_model_for_provider(&provider_type_for_cred));

    let timeout_secs = provider
        .config_json()
        .ok()
        .and_then(|c| c.get("timeout_secs").and_then(|v| v.as_u64()))
        .filter(|&secs| secs > 0)
        .unwrap_or_else(|| crate::config::config().llm_request_timeout_secs);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let start = Instant::now();

    // Test based on provider type
    let result = match provider_type_for_cred.as_str() {
        "gemini" => test_gemini_llm(&client, api_key, &model).await,
        "openai" => test_openai_llm(&client, api_key, &model).await,
        "anthropic" => test_anthropic_llm(&client, api_key, &model).await,
        "claudecode" => test_claudecode_llm(&client, api_key, &model).await,
        "openrouter" => test_openrouter_llm(&client, api_key, &model).await,
        "ollama" => {
            let base_url = provider
                .endpoint()
                .unwrap_or_else(|| "http://localhost:11434/v1".to_string());
            test_openai_compat_llm(&client, &base_url, api_key, &model).await
        }
        "openai_compat" => {
            let base_url = provider
                .endpoint()
                .unwrap_or_else(|| "http://localhost:8080/v1".to_string());
            test_openai_compat_llm(&client, &base_url, api_key, &model).await
        }
        _ => Err((
            "UNSUPPORTED_PROVIDER".to_string(),
            format!(
                "Unknown provider type: {} (name: {})",
                provider_type_for_cred, provider.name
            ),
        )),
    };

    let latency_ms = start.elapsed().as_millis() as u64;

    match result {
        Ok((response_preview, usage)) => Ok(Json(ProviderTestResponse {
            success: true,
            message: format!("Provider '{}' is working correctly", provider.name),
            latency_ms: Some(latency_ms),
            model: Some(model),
            response_preview: Some(response_preview),
            error_code: None,
            error_details: None,
            usage: Some(usage),
        })),
        Err((error_code, error_details)) => Ok(Json(ProviderTestResponse {
            success: false,
            message: format!("Provider '{}' test failed", provider.name),
            latency_ms: Some(latency_ms),
            model: Some(model),
            response_preview: None,
            error_code: Some(error_code),
            error_details: Some(error_details),
            usage: None,
        })),
    }
}

/// Default models for each provider.
fn default_model_for_provider(provider: &str) -> String {
    match provider {
        "gemini" => "gemini-1.5-flash".to_string(),
        "openai" => "gpt-4o-mini".to_string(),
        "anthropic" => "claude-3-5-sonnet-20241022".to_string(),
        "claudecode" => "claude-3-5-haiku-20241022".to_string(),
        "openrouter" => "openai/gpt-4o-mini".to_string(),
        "openai_compat" => "default".to_string(),
        _ => "unknown".to_string(),
    }
}

/// Default embedding models for each provider.
fn default_embedding_model_for_provider(provider: &str) -> String {
    match provider {
        "gemini" => "gemini-embedding-001".to_string(),
        "openai" => "text-embedding-3-small".to_string(),
        "openrouter" => "openai/text-embedding-3-small".to_string(),
        "ollama" => "nomic-embed-text".to_string(),
        _ => "unknown".to_string(),
    }
}

/// Default embedding dimensions for each provider.
/// Note: OpenAI/OpenRouter use 768 via the dimensions parameter in API calls.
fn default_dimension_for_provider(provider: &str) -> usize {
    match provider {
        "gemini" => 768,
        "openai" => 768,
        "openrouter" => 768,
        "ollama" => 768,
        _ => 768,
    }
}

/// Test Gemini LLM API.
async fn test_gemini_llm(
    client: &reqwest::Client,
    api_key: &str,
    model: &str,
) -> std::result::Result<(String, ProviderTestUsage), (String, String)> {
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
        model
    );

    let body = json!({
        "contents": [{
            "parts": [{"text": "Say 'Hello' and nothing else."}]
        }],
        "generationConfig": {
            "maxOutputTokens": 10
        }
    });

    let response = client
        .post(&url)
        .header("x-goog-api-key", api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| ("REQUEST_FAILED".to_string(), e.without_url().to_string()))?;

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let error_text = response.text().await.unwrap_or_default();
        return Err((format!("HTTP_{}", status), error_text));
    }

    let json: JsonValue = response
        .json()
        .await
        .map_err(|e| ("PARSE_ERROR".to_string(), e.without_url().to_string()))?;

    let text = json["candidates"][0]["content"]["parts"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_string();

    let usage = ProviderTestUsage {
        input_tokens: json["usageMetadata"]["promptTokenCount"].as_i64(),
        output_tokens: json["usageMetadata"]["candidatesTokenCount"].as_i64(),
        total_tokens: json["usageMetadata"]["totalTokenCount"].as_i64(),
    };

    Ok((text, usage))
}

/// Test OpenAI LLM API.
async fn test_openai_llm(
    client: &reqwest::Client,
    api_key: &str,
    model: &str,
) -> std::result::Result<(String, ProviderTestUsage), (String, String)> {
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "Say 'Hello' and nothing else."}],
        "max_tokens": 10
    });

    let response = client
        .post("https://api.openai.com/v1/chat/completions")
        .header("Authorization", format!("Bearer {}", api_key))
        .json(&body)
        .send()
        .await
        .map_err(|e| ("REQUEST_FAILED".to_string(), e.to_string()))?;

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let error_text = response.text().await.unwrap_or_default();
        return Err((format!("HTTP_{}", status), error_text));
    }

    let json: JsonValue = response
        .json()
        .await
        .map_err(|e| ("PARSE_ERROR".to_string(), e.to_string()))?;

    let text = json["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .to_string();

    let usage = ProviderTestUsage {
        input_tokens: json["usage"]["prompt_tokens"].as_i64(),
        output_tokens: json["usage"]["completion_tokens"].as_i64(),
        total_tokens: json["usage"]["total_tokens"].as_i64(),
    };

    Ok((text, usage))
}

/// Test OpenAI-compatible LLM API (CLI Proxy API, LiteLLM, LocalAI, vLLM, etc.)
async fn test_openai_compat_llm(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    model: &str,
) -> std::result::Result<(String, ProviderTestUsage), (String, String)> {
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "Say 'Hello' and nothing else."}],
        "max_tokens": 10
    });

    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));

    let mut request = client.post(&url).header("Content-Type", "application/json");

    // Only add auth header if an API key is provided
    if !api_key.is_empty() {
        request = request.header("Authorization", format!("Bearer {}", api_key));
    }

    let response = request
        .json(&body)
        .send()
        .await
        .map_err(|e| ("REQUEST_FAILED".to_string(), e.to_string()))?;

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let error_text = response.text().await.unwrap_or_default();
        return Err((format!("HTTP_{}", status), error_text));
    }

    let json: JsonValue = response
        .json()
        .await
        .map_err(|e| ("PARSE_ERROR".to_string(), e.to_string()))?;

    let text = json["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .to_string();

    let usage = ProviderTestUsage {
        input_tokens: json["usage"]["prompt_tokens"].as_i64(),
        output_tokens: json["usage"]["completion_tokens"].as_i64(),
        total_tokens: json["usage"]["total_tokens"].as_i64(),
    };

    Ok((text, usage))
}

/// Test Anthropic LLM API.
async fn test_anthropic_llm(
    client: &reqwest::Client,
    api_key: &str,
    model: &str,
) -> std::result::Result<(String, ProviderTestUsage), (String, String)> {
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "Say 'Hello' and nothing else."}],
        "max_tokens": 10
    });

    let response = client
        .post("https://api.anthropic.com/v1/messages")
        .header("x-api-key", api_key)
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| ("REQUEST_FAILED".to_string(), e.to_string()))?;

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let error_text = response.text().await.unwrap_or_default();
        return Err((format!("HTTP_{}", status), error_text));
    }

    let json: JsonValue = response
        .json()
        .await
        .map_err(|e| ("PARSE_ERROR".to_string(), e.to_string()))?;

    let text = json["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_string();

    let usage = ProviderTestUsage {
        input_tokens: json["usage"]["input_tokens"].as_i64(),
        output_tokens: json["usage"]["output_tokens"].as_i64(),
        total_tokens: Some(
            json["usage"]["input_tokens"].as_i64().unwrap_or(0)
                + json["usage"]["output_tokens"].as_i64().unwrap_or(0),
        ),
    };

    Ok((text, usage))
}

/// Test Claude Code LLM API (uses OAuth Bearer token with special headers).
async fn test_claudecode_llm(
    client: &reqwest::Client,
    oauth_token: &str,
    model: &str,
) -> std::result::Result<(String, ProviderTestUsage), (String, String)> {
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "Say 'Hello' and nothing else."}],
        "max_tokens": 10
    });

    let response = client
        .post("https://api.anthropic.com/v1/messages")
        .header("Authorization", format!("Bearer {}", oauth_token))
        .header("anthropic-version", "2023-06-01")
        .header(
            "anthropic-beta",
            "oauth-2025-04-20, claude-code-20250219, interleaved-thinking-2025-05-14",
        )
        .header("content-type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| ("REQUEST_FAILED".to_string(), e.to_string()))?;

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let error_text = response.text().await.unwrap_or_default();
        return Err((format!("HTTP_{}", status), error_text));
    }

    let json: JsonValue = response
        .json()
        .await
        .map_err(|e| ("PARSE_ERROR".to_string(), e.to_string()))?;

    let text = json["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_string();

    let usage = ProviderTestUsage {
        input_tokens: json["usage"]["input_tokens"].as_i64(),
        output_tokens: json["usage"]["output_tokens"].as_i64(),
        total_tokens: Some(
            json["usage"]["input_tokens"].as_i64().unwrap_or(0)
                + json["usage"]["output_tokens"].as_i64().unwrap_or(0),
        ),
    };

    Ok((text, usage))
}

/// Test OpenRouter LLM API (uses OpenAI-compatible format).
async fn test_openrouter_llm(
    client: &reqwest::Client,
    api_key: &str,
    model: &str,
) -> std::result::Result<(String, ProviderTestUsage), (String, String)> {
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "Say 'Hello' and nothing else."}],
        "max_tokens": 10
    });

    let response = client
        .post("https://openrouter.ai/api/v1/chat/completions")
        .header("Authorization", format!("Bearer {}", api_key))
        .header("HTTP-Referer", "https://fold.dev")
        .json(&body)
        .send()
        .await
        .map_err(|e| ("REQUEST_FAILED".to_string(), e.to_string()))?;

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let error_text = response.text().await.unwrap_or_default();
        return Err((format!("HTTP_{}", status), error_text));
    }

    let json: JsonValue = response
        .json()
        .await
        .map_err(|e| ("PARSE_ERROR".to_string(), e.to_string()))?;

    let text = json["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .to_string();

    let usage = ProviderTestUsage {
        input_tokens: json["usage"]["prompt_tokens"].as_i64(),
        output_tokens: json["usage"]["completion_tokens"].as_i64(),
        total_tokens: json["usage"]["total_tokens"].as_i64(),
    };

    Ok((text, usage))
}

// ============================================================================
// Embedding Provider Handlers
// ============================================================================

/// List all embedding providers.
#[axum::debug_handler]
async fn list_embedding(
    State(state): State<AppState>,
) -> Result<Json<Vec<EmbeddingProviderResponse>>> {
    let providers = list_embedding_providers(&state.db).await?;

    let responses: Vec<EmbeddingProviderResponse> = providers
        .into_iter()
        .map(|p| {
            // Capture borrowed values before moving
            let enabled = p.is_enabled();
            let has_api_key = p.api_key.is_some();
            let has_oauth_token = p.oauth_access_token.is_some();
            let oauth_token_expired = p.is_oauth_token_expired();
            let search_priority = p.search_priority();
            let config_json = serde_json::from_str(&p.config).unwrap_or(json!({}));
            EmbeddingProviderResponse {
                id: p.id,
                name: p.name,
                enabled,
                priority: p.priority,
                search_priority,
                auth_type: p.auth_type,
                has_api_key,
                has_oauth_token,
                oauth_token_expired,
                config: config_json,
                request_count: p.request_count,
                token_count: p.token_count,
                error_count: p.error_count,
                last_error: p.last_error,
                last_error_at: p.last_error_at,
                created_at: p.created_at,
                updated_at: p.updated_at,
                last_used_at: p.last_used_at,
            }
        })
        .collect();

    Ok(Json(responses))
}

/// Validate and normalise `config.endpoint` for a Gemini embedding provider
/// using the same rules as `GEMINI_EMBEDDING_BASE_URL`.
fn validate_gemini_embedding_config(config: &mut JsonValue) -> Result<()> {
    let Some(obj) = config.as_object_mut() else {
        return Ok(());
    };
    let Some(endpoint_val) = obj.get("endpoint") else {
        return Ok(());
    };
    if endpoint_val.is_null() {
        return Ok(());
    }
    let Some(raw) = endpoint_val.as_str() else {
        return Err(Error::Validation(
            "Invalid Gemini embedding endpoint: must be a string".into(),
        ));
    };
    let normalized = crate::config::parse_gemini_embedding_base_url(Some(raw.to_string()))
        .map_err(|reason| {
            Error::Validation(format!("Invalid Gemini embedding endpoint: {reason}"))
        })?;
    obj.insert("endpoint".to_string(), JsonValue::String(normalized));
    Ok(())
}

/// Create a new embedding provider.
#[axum::debug_handler]
async fn create_embedding(
    State(state): State<AppState>,
    Json(mut req): Json<CreateEmbeddingProviderRequest>,
) -> Result<Json<EmbeddingProviderResponse>> {
    // Validate provider name
    let valid_names = ["gemini", "openai", "openrouter", "ollama"];
    if !valid_names.contains(&req.name.as_str()) {
        return Err(Error::Validation(format!(
            "Invalid embedding provider name '{}'. Must be one of: {:?}",
            req.name, valid_names
        )));
    }

    if req.name == "gemini" {
        validate_gemini_embedding_config(&mut req.config)?;
    }

    let provider = create_embedding_provider(
        &state.db,
        CreateEmbeddingProvider {
            name: req.name,
            enabled: req.enabled,
            priority: req.priority,
            search_priority: req.search_priority,
            auth_type: req.auth_type,
            api_key: req.api_key,
            config: req.config,
        },
    )
    .await?;

    info!(provider_id = %provider.id, name = %provider.name, "Created embedding provider");

    // Refresh in-memory provider cache so next indexing uses new provider
    if let Err(e) = state.embeddings.refresh_providers().await {
        warn!(error = %e, "Failed to refresh embedding provider cache");
    }
    state.index_guard.invalidate_embedding_probe().await;

    // Capture borrowed values before moving
    let enabled = provider.is_enabled();
    let has_api_key = provider.api_key.is_some();
    let has_oauth_token = provider.oauth_access_token.is_some();
    let oauth_token_expired = provider.is_oauth_token_expired();
    let search_priority = provider.search_priority();
    let config_json = serde_json::from_str(&provider.config).unwrap_or(json!({}));

    Ok(Json(EmbeddingProviderResponse {
        id: provider.id,
        name: provider.name,
        enabled,
        priority: provider.priority,
        search_priority,
        auth_type: provider.auth_type,
        has_api_key,
        has_oauth_token,
        oauth_token_expired,
        config: config_json,
        request_count: provider.request_count,
        token_count: provider.token_count,
        error_count: provider.error_count,
        last_error: provider.last_error,
        last_error_at: provider.last_error_at,
        created_at: provider.created_at,
        updated_at: provider.updated_at,
        last_used_at: provider.last_used_at,
    }))
}

/// Get an embedding provider by ID.
#[axum::debug_handler]
async fn get_embedding(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<EmbeddingProviderResponse>> {
    let provider = get_embedding_provider(&state.db, &id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Embedding provider not found: {}", id)))?;

    // Capture borrowed values before moving
    let enabled = provider.is_enabled();
    let has_api_key = provider.api_key.is_some();
    let has_oauth_token = provider.oauth_access_token.is_some();
    let oauth_token_expired = provider.is_oauth_token_expired();
    let search_priority = provider.search_priority();
    let config_json = serde_json::from_str(&provider.config).unwrap_or(json!({}));

    Ok(Json(EmbeddingProviderResponse {
        id: provider.id,
        name: provider.name,
        enabled,
        priority: provider.priority,
        search_priority,
        auth_type: provider.auth_type,
        has_api_key,
        has_oauth_token,
        oauth_token_expired,
        config: config_json,
        request_count: provider.request_count,
        token_count: provider.token_count,
        error_count: provider.error_count,
        last_error: provider.last_error,
        last_error_at: provider.last_error_at,
        created_at: provider.created_at,
        updated_at: provider.updated_at,
        last_used_at: provider.last_used_at,
    }))
}

/// Update an embedding provider.
#[axum::debug_handler]
async fn update_embedding(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(mut req): Json<UpdateEmbeddingProviderRequest>,
) -> Result<Json<EmbeddingProviderResponse>> {
    let existing = get_embedding_provider(&state.db, &id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Embedding provider not found: {}", id)))?;

    if existing.name == "gemini" {
        if let Some(ref mut cfg) = req.config {
            validate_gemini_embedding_config(cfg)?;
        }
    }

    let provider = update_embedding_provider(
        &state.db,
        &id,
        UpdateEmbeddingProvider {
            enabled: req.enabled,
            priority: req.priority,
            search_priority: req.search_priority,
            api_key: req.api_key,
            config: req.config,
            ..Default::default()
        },
    )
    .await?;

    info!(provider_id = %provider.id, "Updated embedding provider");

    // Refresh in-memory provider cache so next indexing uses updated config
    if let Err(e) = state.embeddings.refresh_providers().await {
        warn!(error = %e, "Failed to refresh embedding provider cache");
    }
    state.index_guard.invalidate_embedding_probe().await;

    // Capture borrowed values before moving
    let enabled = provider.is_enabled();
    let has_api_key = provider.api_key.is_some();
    let has_oauth_token = provider.oauth_access_token.is_some();
    let oauth_token_expired = provider.is_oauth_token_expired();
    let search_priority = provider.search_priority();
    let config_json = serde_json::from_str(&provider.config).unwrap_or(json!({}));

    Ok(Json(EmbeddingProviderResponse {
        id: provider.id,
        name: provider.name,
        enabled,
        priority: provider.priority,
        search_priority,
        auth_type: provider.auth_type,
        has_api_key,
        has_oauth_token,
        oauth_token_expired,
        config: config_json,
        request_count: provider.request_count,
        token_count: provider.token_count,
        error_count: provider.error_count,
        last_error: provider.last_error,
        last_error_at: provider.last_error_at,
        created_at: provider.created_at,
        updated_at: provider.updated_at,
        last_used_at: provider.last_used_at,
    }))
}

/// Delete an embedding provider.
#[axum::debug_handler]
async fn delete_embedding(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<JsonValue>> {
    delete_embedding_provider(&state.db, &id).await?;
    info!(provider_id = %id, "Deleted embedding provider");

    // Refresh in-memory provider cache so deleted provider is no longer used
    if let Err(e) = state.embeddings.refresh_providers().await {
        warn!(error = %e, "Failed to refresh embedding provider cache");
    }
    state.index_guard.invalidate_embedding_probe().await;

    Ok(Json(json!({ "deleted": true })))
}

/// Test an embedding provider connection by making a real API call.
#[axum::debug_handler]
async fn test_embedding(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProviderTestResponse>> {
    let provider = get_embedding_provider(&state.db, &id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Embedding provider not found: {}", id)))?;

    // Check if provider has credentials (Ollama doesn't need credentials)
    let api_key = provider
        .api_key
        .as_ref()
        .or(provider.oauth_access_token.as_ref());
    if api_key.is_none() && provider.name != "ollama" {
        return Ok(Json(ProviderTestResponse {
            success: false,
            message: "No credentials configured".to_string(),
            latency_ms: None,
            model: None,
            response_preview: None,
            error_code: Some("NO_CREDENTIALS".to_string()),
            error_details: Some("Provider has no API key or OAuth token configured".to_string()),
            usage: None,
        }));
    }
    let api_key = api_key.map(|s| s.as_str()).unwrap_or("");

    // Get model and dimension with defaults
    let model = provider
        .model()
        .unwrap_or_else(|| default_embedding_model_for_provider(&provider.name));
    let dimension = provider
        .dimension()
        .unwrap_or_else(|| default_dimension_for_provider(&provider.name));

    let client = reqwest::Client::new();
    let start = Instant::now();

    // Test based on provider type
    let result = match provider.name.as_str() {
        "gemini" => {
            let base_url = provider
                .endpoint()
                .map(|e| e.trim().trim_end_matches('/').to_string())
                .filter(|e| !e.is_empty())
                .unwrap_or_else(|| crate::config::DEFAULT_GEMINI_EMBEDDING_BASE_URL.to_string());
            test_gemini_embedding(&client, &base_url, api_key, &model).await
        }
        "openai" => test_openai_embedding(&client, api_key, &model).await,
        "openrouter" => test_openrouter_embedding(&client, api_key, &model).await,
        "ollama" => {
            let base_url = provider
                .config_json()
                .ok()
                .and_then(|c| c.get("endpoint").and_then(|e| e.as_str()).map(String::from))
                .unwrap_or_else(|| "http://localhost:11434".to_string());
            test_ollama_embedding(&client, &base_url, &model).await
        }
        _ => Err((
            "UNSUPPORTED_PROVIDER".to_string(),
            format!("Unknown provider: {}", provider.name),
        )),
    };

    let latency_ms = start.elapsed().as_millis() as u64;

    match result {
        Ok((embedding_dim, usage)) => {
            let dimension_match = embedding_dim == dimension;
            let preview = format!(
                "Embedding dimension: {} (expected: {}){}",
                embedding_dim,
                dimension,
                if dimension_match {
                    " ✓"
                } else {
                    " ✗ MISMATCH"
                }
            );

            Ok(Json(ProviderTestResponse {
                success: dimension_match,
                message: if dimension_match {
                    format!("Provider '{}' is working correctly", provider.name)
                } else {
                    format!(
                        "Provider '{}' returned dimension {} but expected {}",
                        provider.name, embedding_dim, dimension
                    )
                },
                latency_ms: Some(latency_ms),
                model: Some(model),
                response_preview: Some(preview),
                error_code: if dimension_match {
                    None
                } else {
                    Some("DIMENSION_MISMATCH".to_string())
                },
                error_details: None,
                usage: Some(usage),
            }))
        }
        Err((error_code, error_details)) => Ok(Json(ProviderTestResponse {
            success: false,
            message: format!("Provider '{}' test failed", provider.name),
            latency_ms: Some(latency_ms),
            model: Some(model),
            response_preview: None,
            error_code: Some(error_code),
            error_details: Some(error_details),
            usage: None,
        })),
    }
}

/// Test Gemini Embedding API.
async fn test_gemini_embedding(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    model: &str,
) -> std::result::Result<(usize, ProviderTestUsage), (String, String)> {
    let url = format!(
        "{}/models/{}:embedContent",
        base_url.trim_end_matches('/'),
        model
    );

    let body = json!({
        "model": format!("models/{}", model),
        "content": {
            "parts": [{"text": "Hello"}]
        },
        "outputDimensionality": 768
    });

    let response = client
        .post(&url)
        .header("x-goog-api-key", api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| ("REQUEST_FAILED".to_string(), e.without_url().to_string()))?;

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let error_text = response.text().await.unwrap_or_default();
        return Err((format!("HTTP_{}", status), error_text));
    }

    let json: JsonValue = response
        .json()
        .await
        .map_err(|e| ("PARSE_ERROR".to_string(), e.without_url().to_string()))?;

    let embedding = json["embedding"]["values"].as_array().ok_or_else(|| {
        (
            "INVALID_RESPONSE".to_string(),
            "No embedding values in response".to_string(),
        )
    })?;

    let usage = ProviderTestUsage {
        input_tokens: Some(1), // Gemini doesn't return token count for embeddings
        output_tokens: None,
        total_tokens: Some(1),
    };

    Ok((embedding.len(), usage))
}

/// Test OpenAI Embedding API.
async fn test_openai_embedding(
    client: &reqwest::Client,
    api_key: &str,
    model: &str,
) -> std::result::Result<(usize, ProviderTestUsage), (String, String)> {
    let body = json!({
        "model": model,
        "input": "Hello"
    });

    let response = client
        .post("https://api.openai.com/v1/embeddings")
        .header("Authorization", format!("Bearer {}", api_key))
        .json(&body)
        .send()
        .await
        .map_err(|e| ("REQUEST_FAILED".to_string(), e.to_string()))?;

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let error_text = response.text().await.unwrap_or_default();
        return Err((format!("HTTP_{}", status), error_text));
    }

    let json: JsonValue = response
        .json()
        .await
        .map_err(|e| ("PARSE_ERROR".to_string(), e.to_string()))?;

    let embedding = json["data"][0]["embedding"].as_array().ok_or_else(|| {
        (
            "INVALID_RESPONSE".to_string(),
            "No embedding in response".to_string(),
        )
    })?;

    let usage = ProviderTestUsage {
        input_tokens: json["usage"]["prompt_tokens"].as_i64(),
        output_tokens: None,
        total_tokens: json["usage"]["total_tokens"].as_i64(),
    };

    Ok((embedding.len(), usage))
}

/// Test OpenRouter Embedding API (OpenAI-compatible).
async fn test_openrouter_embedding(
    client: &reqwest::Client,
    api_key: &str,
    model: &str,
) -> std::result::Result<(usize, ProviderTestUsage), (String, String)> {
    let body = json!({
        "model": model,
        "input": "Hello",
        "dimensions": 768,
        "provider": { "require_parameters": true }
    });

    let response = client
        .post("https://openrouter.ai/api/v1/embeddings")
        .header("Authorization", format!("Bearer {}", api_key))
        .header("HTTP-Referer", "https://fold.dev")
        .json(&body)
        .send()
        .await
        .map_err(|e| ("REQUEST_FAILED".to_string(), e.to_string()))?;

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let error_text = response.text().await.unwrap_or_default();
        return Err((format!("HTTP_{}", status), error_text));
    }

    let json: JsonValue = response
        .json()
        .await
        .map_err(|e| ("PARSE_ERROR".to_string(), e.to_string()))?;

    let embedding = json["data"][0]["embedding"].as_array().ok_or_else(|| {
        (
            "INVALID_RESPONSE".to_string(),
            "No embedding in response".to_string(),
        )
    })?;

    let usage = ProviderTestUsage {
        input_tokens: json["usage"]["prompt_tokens"].as_i64(),
        output_tokens: None,
        total_tokens: json["usage"]["total_tokens"].as_i64(),
    };

    Ok((embedding.len(), usage))
}

/// Test Ollama Embedding API.
async fn test_ollama_embedding(
    client: &reqwest::Client,
    base_url: &str,
    model: &str,
) -> std::result::Result<(usize, ProviderTestUsage), (String, String)> {
    let url = format!("{}/api/embeddings", base_url);

    let body = json!({
        "model": model,
        "prompt": "Hello world"
    });

    let response = client
        .post(&url)
        .json(&body)
        .send()
        .await
        .map_err(|e| ("REQUEST_FAILED".to_string(), e.to_string()))?;

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let error_text = response.text().await.unwrap_or_default();
        return Err((format!("HTTP_{}", status), error_text));
    }

    let json: JsonValue = response
        .json()
        .await
        .map_err(|e| ("PARSE_ERROR".to_string(), e.to_string()))?;

    // Try batch format first
    if let Some(embeddings) = json.get("embeddings").and_then(|e| e.as_array()) {
        if let Some(first) = embeddings.first().and_then(|e| e.as_array()) {
            return Ok((
                first.len(),
                ProviderTestUsage {
                    input_tokens: None,
                    output_tokens: None,
                    total_tokens: None,
                },
            ));
        }
    }

    // Try single format
    if let Some(embedding) = json.get("embedding").and_then(|e| e.as_array()) {
        return Ok((
            embedding.len(),
            ProviderTestUsage {
                input_tokens: None,
                output_tokens: None,
                total_tokens: None,
            },
        ));
    }

    Err((
        "INVALID_RESPONSE".to_string(),
        "No embedding in response".to_string(),
    ))
}

// ============================================================================
// OAuth Handlers
// ============================================================================

/// Generate PKCE code verifier and challenge.
fn generate_pkce() -> (String, String) {
    use rand::Rng;

    // Generate 32 random bytes for verifier
    let verifier_bytes: [u8; 32] = rand::thread_rng().gen();
    let verifier = base64_url_encode(&verifier_bytes);

    // Generate challenge using SHA256
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    let challenge_bytes = hasher.finalize();
    let challenge = base64_url_encode(&challenge_bytes);

    (verifier, challenge)
}

/// Base64 URL-safe encoding without padding.
fn base64_url_encode(data: &[u8]) -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    URL_SAFE_NO_PAD.encode(data)
}

/// Resolve an authenticated global admin for the provider OAuth authorize route.
///
/// Mirrors `require_auth` + `require_admin`, with a query-parameter API key
/// fallback for browser redirects:
/// 1. Explicit `Authorization` header (authoritative -- never silently falls back)
/// 2. Explicit `?token=` query parameter (authoritative -- never silently falls back)
/// 3. `fold_session` cookie
///
/// Project-scoped and read-only API tokens and non-admin users are rejected with
/// 403 Forbidden.
async fn resolve_admin_user(
    state: &AppState,
    headers: &HeaderMap,
    jar: &CookieJar,
    query_token: Option<&str>,
    route: &str,
    client_ip: Option<IpAddr>,
) -> Result<AuthUser> {
    if let Some(auth_header) = headers.get(AUTHORIZATION) {
        let auth_str = auth_header.to_str().map_err(|_| Error::Unauthenticated)?;
        let token = auth_str
            .strip_prefix("Bearer ")
            .ok_or(Error::Unauthenticated)?;
        let ctx =
            crate::middleware::validate_token_with_logging(state, token, route, client_ip).await?;
        if ctx.is_restricted() {
            return Err(Error::Forbidden);
        }
        let user = crate::db::get_user(&state.db, &ctx.user_id)
            .await
            .map_err(|_| Error::Unauthenticated)?;
        let auth_user = AuthUser {
            user_id: user.id,
            email: user.email,
            name: user.display_name,
            role: user.role,
        };
        if !auth_user.is_admin() {
            return Err(Error::Forbidden);
        }
        return Ok(auth_user);
    }

    if let Some(token) = query_token {
        let ctx =
            crate::middleware::validate_token_with_logging(state, token, route, client_ip).await?;
        if ctx.is_restricted() {
            return Err(Error::Forbidden);
        }
        let user = crate::db::get_user(&state.db, &ctx.user_id)
            .await
            .map_err(|_| Error::Unauthenticated)?;
        let auth_user = AuthUser {
            user_id: user.id,
            email: user.email,
            name: user.display_name,
            role: user.role,
        };
        if !auth_user.is_admin() {
            return Err(Error::Forbidden);
        }
        return Ok(auth_user);
    }

    if let Some(session_cookie) = jar.get(crate::middleware::SESSION_COOKIE_NAME) {
        #[derive(sqlx::FromRow)]
        struct SessionRow {
            user_id: String,
            expires_at: chrono::DateTime<Utc>,
        }

        let session: Option<SessionRow> =
            sqlx::query_as("SELECT user_id, expires_at FROM sessions WHERE id = ?")
                .bind(session_cookie.value())
                .fetch_optional(&state.db)
                .await?;

        if let Some(session) = session {
            if session.expires_at > Utc::now() {
                if let Ok(user) = crate::db::get_user(&state.db, &session.user_id).await {
                    let auth_user = AuthUser {
                        user_id: user.id,
                        email: user.email,
                        name: user.display_name,
                        role: user.role,
                    };
                    if !auth_user.is_admin() {
                        return Err(Error::Forbidden);
                    }
                    return Ok(auth_user);
                }
            }
        }
    }

    Err(Error::Unauthenticated)
}

/// Start OAuth authorization flow (admin-only).
#[axum::debug_handler]
async fn oauth_authorize(
    State(state): State<AppState>,
    original_uri: OriginalUri,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    jar: CookieJar,
    Path((provider_type, provider_name)): Path<(String, String)>,
    Query(query): Query<OAuthAuthorizeQuery>,
) -> Result<Redirect> {
    let client_ip = connect_info.map(|ci| ci.0.ip());
    let admin = resolve_admin_user(
        &state,
        &headers,
        &jar,
        query.token.as_deref(),
        original_uri.0.path(),
        client_ip,
    )
    .await?;

    if provider_type != "llm" && provider_type != "embedding" {
        return Err(Error::Validation(format!(
            "Unsupported provider type '{}'",
            provider_type
        )));
    }

    // Currently only Anthropic supports OAuth
    if provider_name != "anthropic" {
        return Err(Error::Validation(format!(
            "OAuth not supported for provider '{}'",
            provider_name
        )));
    }

    if query.mode != "console" && query.mode != "max" {
        return Err(Error::Validation(format!(
            "Unsupported OAuth mode '{}'",
            query.mode
        )));
    }

    // Drop arbitrary caller-controlled redirect URIs: allow only the fixed Anthropic callback URI.
    if let Some(ref requested_uri) = query.redirect_uri {
        if requested_uri != ANTHROPIC_REDIRECT_URI {
            return Err(Error::Validation("Unsupported redirect_uri".to_string()));
        }
    }

    // Generate PKCE verifier and challenge
    let (pkce_verifier, pkce_challenge) = generate_pkce();

    // Generate state token for CSRF protection
    let state_token = nanoid::nanoid!(32);

    // Store OAuth state in database, recording which admin started the flow
    create_provider_oauth_state(
        &state.db,
        CreateProviderOAuthState {
            id: nanoid::nanoid!(),
            state: state_token.clone(),
            provider_type: provider_type.clone(),
            provider_name: provider_name.clone(),
            pkce_verifier: Some(pkce_verifier),
            redirect_uri: Some(ANTHROPIC_REDIRECT_URI.to_string()),
            user_id: Some(admin.user_id.clone()),
            expires_at: Utc::now() + chrono::Duration::minutes(10),
        },
    )
    .await?;

    // Determine authorization URL based on mode
    let auth_url = if query.mode == "console" {
        ANTHROPIC_AUTH_URL_CONSOLE
    } else {
        ANTHROPIC_AUTH_URL_MAX
    };

    // Build authorization URL with the fixed Anthropic redirect URI
    let scopes = ANTHROPIC_SCOPES.join(" ");
    let authorize_url = format!(
        "{}?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256",
        auth_url,
        ANTHROPIC_CLIENT_ID,
        urlencoding::encode(ANTHROPIC_REDIRECT_URI),
        urlencoding::encode(&scopes),
        state_token,
        pkce_challenge
    );

    info!(
        admin_user_id = %admin.user_id,
        provider = %provider_name,
        mode = %query.mode,
        "Starting admin provider OAuth flow"
    );

    Ok(Redirect::to(&authorize_url))
}

// ============================================================================
// Claude Code Handlers
// ============================================================================

/// Response for Claude Code status check.
#[derive(Debug, Serialize)]
pub struct ClaudeCodeStatusResponse {
    /// Whether Claude Code credentials are detected on this machine
    pub detected: bool,
    /// Info about the detected credentials (if any)
    pub info: Option<ClaudeCodeInfo>,
    /// Whether a claudecode provider exists in the database
    pub provider_exists: bool,
    /// The provider ID if it exists
    pub provider_id: Option<String>,
}

/// Check Claude Code credentials status.
/// Returns whether credentials are auto-detected and if a provider exists.
#[axum::debug_handler]
async fn claudecode_status(
    State(state): State<AppState>,
) -> Result<Json<ClaudeCodeStatusResponse>> {
    let claudecode_service = ClaudeCodeService::new();
    let detected = claudecode_service.is_available();
    let info = claudecode_service.get_info();

    // Check if provider exists in database
    let provider = get_llm_provider_by_name(&state.db, "claudecode").await?;

    Ok(Json(ClaudeCodeStatusResponse {
        detected,
        info,
        provider_exists: provider.is_some(),
        provider_id: provider.map(|p| p.id),
    }))
}

/// Import a Claude Code OAuth token manually.
/// Users can paste their token from `~/.claude/.credentials.json` or
/// obtain it via `claude code setup-token`.
#[axum::debug_handler]
async fn import_claudecode_token(
    State(state): State<AppState>,
    Json(req): Json<ImportClaudeCodeTokenRequest>,
) -> Result<Json<LlmProviderResponse>> {
    info!(
        subscription_type = ?req.subscription_type,
        "Importing Claude Code token"
    );

    // Create or update the claudecode provider with the imported token
    let provider = seed_claudecode_provider_async(
        &state.db,
        &req.access_token,
        req.subscription_type.as_deref(),
    )
    .await?;

    info!(
        provider_id = %provider.id,
        "Claude Code provider created/updated with imported token"
    );

    // Refresh in-memory provider cache with new Claude Code credentials
    if let Err(e) = state.llm.refresh_providers().await {
        warn!(error = %e, "Failed to refresh LLM provider cache after Claude Code import");
    }

    Ok(Json(build_llm_provider_response(provider)))
}

/// Auto-import Claude Code credentials from the local machine.
/// Reads from `~/.claude/.credentials.json` if available.
#[axum::debug_handler]
async fn auto_import_claudecode_token(
    State(state): State<AppState>,
) -> Result<Json<LlmProviderResponse>> {
    let claudecode_service = ClaudeCodeService::new();

    // Check if credentials exist
    if !claudecode_service.is_available() {
        return Err(Error::NotFound(
            "No Claude Code credentials found. Please run 'claude login' first.".to_string(),
        ));
    }

    // Read credentials
    let creds = claudecode_service
        .read_credentials()
        .map_err(|e| Error::Internal(format!("Failed to read Claude Code credentials: {}", e)))?;

    // Get access token
    let access_token = creds.access_token().ok_or_else(|| {
        Error::Validation(
            "Claude Code token is expired. Please run 'claude login' again.".to_string(),
        )
    })?;

    info!(
        subscription_type = ?creds.subscription_type(),
        "Auto-importing Claude Code token from local credentials"
    );

    // Create or update the claudecode provider
    let provider =
        seed_claudecode_provider_async(&state.db, access_token, creds.subscription_type()).await?;

    info!(
        provider_id = %provider.id,
        "Claude Code provider auto-imported successfully"
    );

    // Refresh in-memory provider cache with new Claude Code credentials
    if let Err(e) = state.llm.refresh_providers().await {
        warn!(error = %e, "Failed to refresh LLM provider cache after Claude Code auto-import");
    }

    Ok(Json(build_llm_provider_response(provider)))
}

/// Helper to build LlmProviderResponse from a database row.
fn build_llm_provider_response(provider: LlmProviderRow) -> LlmProviderResponse {
    let enabled = provider.is_enabled();
    let has_api_key = provider.api_key.is_some();
    let has_oauth_token = provider.oauth_access_token.is_some();
    let oauth_token_expired = provider.is_oauth_token_expired();
    let config_json = serde_json::from_str(&provider.config).unwrap_or(json!({}));

    LlmProviderResponse {
        id: provider.id,
        name: provider.name,
        enabled,
        projects_only: provider.projects_only != 0,
        priority: provider.priority,
        auth_type: provider.auth_type,
        has_api_key,
        has_oauth_token,
        oauth_token_expired,
        config: config_json,
        request_count: provider.request_count,
        token_count: provider.token_count,
        error_count: provider.error_count,
        last_error: provider.last_error,
        last_error_at: provider.last_error_at,
        created_at: provider.created_at,
        updated_at: provider.updated_at,
        last_used_at: provider.last_used_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::Uri, routing::post, Router};
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn test_gemini_embedding_uses_configured_base_url_and_header_key() {
        type SeenRequest = (String, Option<String>, Option<String>);

        let seen: Arc<Mutex<Option<SeenRequest>>> = Arc::new(Mutex::new(None));
        let app = Router::new().fallback(post({
            let seen = seen.clone();
            move |uri: Uri, headers: HeaderMap| {
                let seen = seen.clone();
                async move {
                    let key_header = headers
                        .get("x-goog-api-key")
                        .and_then(|v| v.to_str().ok())
                        .map(ToString::to_string);
                    *seen.lock().unwrap() = Some((
                        uri.path().to_string(),
                        uri.query().map(ToString::to_string),
                        key_header,
                    ));
                    Json(json!({
                        "embedding": { "values": vec![0.25_f32; 768] }
                    }))
                }
            }
        }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = reqwest::Client::new();
        let base_url = format!("http://{addr}/gemini/v1beta/");
        let (dim, _usage) =
            test_gemini_embedding(&client, &base_url, "p1m_probe_key", "gemini-embedding-001")
                .await
                .unwrap();

        assert_eq!(dim, 768);
        assert_eq!(
            seen.lock().unwrap().as_ref(),
            Some(&(
                "/gemini/v1beta/models/gemini-embedding-001:embedContent".to_string(),
                None,
                Some("p1m_probe_key".to_string())
            ))
        );

        handle.abort();
    }

    #[tokio::test]
    async fn test_gemini_embedding_failed_call_never_leaks_api_key() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);

        let client = reqwest::Client::new();
        let base_url = format!("http://{closed_addr}/gemini/v1beta");
        let secret = "p1m_test_secret_never_leak";
        let (code, details) =
            test_gemini_embedding(&client, &base_url, secret, "gemini-embedding-001")
                .await
                .unwrap_err();
        assert_eq!(code, "REQUEST_FAILED");
        assert!(
            !details.contains(secret),
            "test_gemini_embedding error leaked key: {details}"
        );
    }

    #[test]
    fn validate_gemini_embedding_config_enforces_env_rules() {
        let mut ok_https = json!({ "endpoint": " https://proxy.example.com/gemini/v1beta/// " });
        validate_gemini_embedding_config(&mut ok_https).unwrap();
        assert_eq!(
            ok_https["endpoint"],
            "https://proxy.example.com/gemini/v1beta"
        );

        let mut ok_loopback = json!({ "endpoint": "http://127.0.0.1:8080/gemini/v1beta/" });
        validate_gemini_embedding_config(&mut ok_loopback).unwrap();
        assert_eq!(
            ok_loopback["endpoint"],
            "http://127.0.0.1:8080/gemini/v1beta"
        );

        let mut ok_null = json!({ "endpoint": null });
        validate_gemini_embedding_config(&mut ok_null).unwrap();

        let with_userinfo = format!("https://{}:{}@proxy.example.com/v1beta", "user", "pass");
        for bad in [
            json!({ "endpoint": "http://proxy.example.com/gemini/v1beta" }),
            json!({ "endpoint": "http://10.0.0.5:8080/gemini/v1beta" }),
            json!({ "endpoint": "ftp://proxy.example.com/gemini/v1beta" }),
            json!({ "endpoint": "https://proxy.example.com/gemini/v1beta?extra=1" }),
            json!({ "endpoint": "https://proxy.example.com/gemini/v1beta#frag" }),
            json!({ "endpoint": with_userinfo }),
            json!({ "endpoint": 12345 }),
        ] {
            let mut candidate = bad.clone();
            assert!(
                validate_gemini_embedding_config(&mut candidate).is_err(),
                "expected invalid config {bad} to fail"
            );
        }
    }

    #[test]
    fn a_new_provider_is_named_by_type_or_labelled_with_one() {
        let resolve = |name: &str, provider_type: Option<&str>, mut config: JsonValue| {
            resolve_llm_provider_type(name, provider_type, &mut config).map(|()| config)
        };

        for config in [json!({}), json!({"provider_type": "openai_compat"})] {
            assert_eq!(resolve("openai", None, config.clone()).unwrap(), config);
        }
        assert_eq!(
            resolve("team-a", Some("openai_compat"), json!({"model": "m"})).unwrap(),
            json!({"model": "m", "provider_type": "openai_compat"})
        );
        assert_eq!(
            resolve("team_a", None, json!({"provider_type": "gemini"})).unwrap(),
            json!({"provider_type": "gemini"})
        );

        for (name, provider_type, config) in [
            ("team-a", None, json!({})),
            ("team-a", Some("unknown"), json!({})),
            ("team-a", None, json!({"provider_type": 7})),
            // Environment keys are matched by name, so a type's name can't
            // stand for another vendor.
            ("gemini", Some("anthropic"), json!({})),
            ("", Some("openai"), json!({})),
            ("team a", Some("openai"), json!({})),
            ("team-a", Some("openai"), json!("not an object")),
        ] {
            assert!(
                resolve(name, provider_type, config).is_err(),
                "accepted {name:?} as {provider_type:?}"
            );
        }
        assert!(resolve(&"a".repeat(65), Some("openai"), json!({})).is_err());
    }
}
