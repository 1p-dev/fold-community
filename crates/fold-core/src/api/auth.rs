//! Authentication Routes
//!
//! Handles OAuth2/OIDC authentication flows with support for multiple providers.
//!
//! Routes:
//! - GET /auth/providers - List available auth providers
//! - GET /auth/login/:provider - Redirect to provider login
//! - GET /auth/callback/:provider - Handle OAuth callback
//! - POST /auth/logout - End session
//! - GET /auth/me - Get current user info
//! - POST /auth/bootstrap - Create initial admin user with bootstrap token
//! - GET /auth/tokens - List user's API tokens
//! - POST /auth/tokens - Create new API token
//! - DELETE /auth/tokens/:id - Revoke an API token

use axum::{
    body::Body,
    extract::{ConnectInfo, Extension, OriginalUri, Path, Query, Request, State},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{delete, get, post},
    Json, Router,
};
use axum_extra::extract::cookie::{Cookie, SameSite};
use axum_extra::extract::CookieJar;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::OnceLock;
use tokio::sync::RwLock;

use crate::db;
use crate::middleware::{parse_project_ids, require_auth, require_session, AuthContext, AuthUser};
use crate::services::PermissionService;
use crate::{AppState, Error, Result};

// ============================================================================
// OIDC Discovery Cache
// ============================================================================

/// Cached OIDC discovery documents
static OIDC_DISCOVERY_CACHE: OnceLock<RwLock<HashMap<String, OidcDiscovery>>> = OnceLock::new();

fn discovery_cache() -> &'static RwLock<HashMap<String, OidcDiscovery>> {
    OIDC_DISCOVERY_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// OIDC Discovery document (subset of fields we need)
#[derive(Debug, Clone, Deserialize)]
struct OidcDiscovery {
    authorization_endpoint: String,
    token_endpoint: String,
    userinfo_endpoint: String,
}

/// Fetch OIDC discovery document for an issuer (with caching)
async fn get_oidc_discovery(issuer: &str) -> Result<OidcDiscovery> {
    // Check cache first
    {
        let cache = discovery_cache().read().await;
        if let Some(discovery) = cache.get(issuer) {
            return Ok(discovery.clone());
        }
    }

    // Fetch from well-known endpoint
    let discovery_url = format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    );

    let client = reqwest::Client::builder()
        .build()
        .map_err(|e| Error::Internal(format!("Failed to create HTTP client: {}", e)))?;

    let response = client
        .get(&discovery_url)
        .send()
        .await
        .map_err(|e| Error::Internal(format!("Failed to fetch OIDC discovery: {}", e)))?;

    if !response.status().is_success() {
        return Err(Error::Internal(format!(
            "OIDC discovery failed with status: {}",
            response.status()
        )));
    }

    let discovery: OidcDiscovery = response
        .json()
        .await
        .map_err(|e| Error::Internal(format!("Failed to parse OIDC discovery: {}", e)))?;

    // Cache it
    {
        let mut cache = discovery_cache().write().await;
        cache.insert(issuer.to_string(), discovery.clone());
    }

    Ok(discovery)
}

/// Build authentication routes.
pub fn routes(state: AppState) -> Router<AppState> {
    let token_list_route = Router::new()
        .route("/tokens", get(list_tokens))
        .layer(middleware::from_fn_with_state(state.clone(), require_auth));

    // Non-admin users may create API tokens only from a signed-in browser
    // session. Enforcing this gate here rejects disallowed token callers with
    // 403 Forbidden before JSON body extraction.
    let token_create_route = Router::new()
        .route("/tokens", post(create_token))
        .layer(middleware::from_fn(require_token_create_middleware))
        .layer(middleware::from_fn_with_state(state.clone(), require_auth));

    Router::new()
        // Public routes
        .route("/providers", get(list_providers))
        .route("/login/:provider", get(login_redirect))
        .route("/callback/:provider", get(oauth_callback))
        .route("/bootstrap", post(bootstrap))
        // Protected routes (require session)
        .route(
            "/logout",
            post(logout).layer(middleware::from_fn_with_state(
                state.clone(),
                require_session,
            )),
        )
        .route(
            "/me",
            get(get_current_user)
                .layer(middleware::from_fn_with_state(state.clone(), require_auth)),
        )
        // Connected accounts (require auth - supports both session and token)
        .route(
            "/connections",
            get(list_connections)
                .layer(middleware::from_fn_with_state(state.clone(), require_auth)),
        )
        .route(
            "/connections/:connection_id",
            delete(delete_connection)
                .layer(middleware::from_fn_with_state(state.clone(), require_auth)),
        )
        // Connected account repo/branch listing (require auth)
        .route(
            "/connections/:connection_id/repos",
            get(list_connection_repos)
                .layer(middleware::from_fn_with_state(state.clone(), require_auth)),
        )
        .route(
            "/connections/:connection_id/repos/:owner/:repo/branches",
            get(list_connection_repo_branches)
                .layer(middleware::from_fn_with_state(state.clone(), require_auth)),
        )
        // Connect flow handles its own auth (requires a signed-in browser session cookie)
        .route("/connect/:provider", get(connect_redirect))
        // API token management (GET/POST /tokens are mounted via token_list_route
        // and token_create_route below)
        .route(
            "/tokens/:token_id",
            delete(revoke_token).layer(middleware::from_fn_with_state(state.clone(), require_auth)),
        )
        // Admin token management (admin only)
        .route(
            "/admin/users/:user_id/tokens",
            get(admin_list_user_tokens)
                .layer(middleware::from_fn_with_state(state.clone(), require_auth)),
        )
        .route(
            "/admin/users/:user_id/tokens/:token_id",
            delete(admin_revoke_user_token)
                .layer(middleware::from_fn_with_state(state, require_auth)),
        )
        .merge(token_list_route)
        .merge(token_create_route)
}

// ============================================================================
// Request/Response Types
// ============================================================================

/// Auth provider info returned to clients.
#[derive(Debug, Serialize)]
pub struct AuthProviderInfo {
    pub id: String,
    pub display_name: String,
    pub icon: Option<String>,
    #[serde(rename = "type")]
    pub provider_type: String,
    /// OAuth client ID (public, not secret).
    pub client_id: Option<String>,
    /// GitHub App slug (for building installation management links).
    pub app_slug: Option<String>,
}

/// Response containing list of available providers.
#[derive(Debug, Serialize)]
pub struct ProvidersResponse {
    pub providers: Vec<AuthProviderInfo>,
}

/// Query params for OAuth callback.
#[derive(Debug, Deserialize)]
pub struct OAuthCallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
    /// GitHub App installation ID (present when "Request user authorization during installation" is enabled)
    pub installation_id: Option<i64>,
    /// GitHub App setup action ("install" or "update")
    pub setup_action: Option<String>,
}

/// Request body for bootstrap endpoint.
#[derive(Debug, Deserialize)]
pub struct BootstrapRequest {
    pub token: String,
    pub email: String,
    pub name: String,
}

/// Response from bootstrap endpoint.
#[derive(Debug, Serialize)]
pub struct BootstrapResponse {
    pub user_id: String,
    pub api_token: String,
    pub message: String,
}

/// Current user information.
#[derive(Debug, Serialize)]
pub struct UserInfo {
    pub id: String,
    pub email: String,
    pub name: String,
    pub avatar_url: Option<String>,
    pub provider: String,
    pub roles: Vec<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Request to create an API token.
#[derive(Debug, Deserialize)]
pub struct CreateTokenRequest {
    pub name: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub scopes: Vec<String>,
    /// Optional expiry in days from now
    pub expires_in_days: Option<i64>,
    /// Optional user_id for admin to create tokens for other users
    pub user_id: Option<String>,
    /// Project IDs or slugs to limit the token to. Left out, the token reaches
    /// every project its user can.
    pub project_ids: Option<Vec<String>>,
    /// Whether the token can only read.
    #[serde(default)]
    pub read_only: bool,
}

/// Response containing a newly created API token.
/// The token value is only returned once at creation time.
#[derive(Debug, Serialize)]
pub struct CreateTokenResponse {
    pub id: String,
    pub name: String,
    pub token: String,
    pub token_prefix: String,
    pub created_at: String,
    pub expires_at: Option<String>,
    /// IDs of the projects the token is limited to; `null` means no limit.
    pub project_ids: Option<Vec<String>>,
    pub read_only: bool,
}

/// API token info (without the secret).
#[derive(Debug, Serialize)]
pub struct ApiTokenInfo {
    pub id: String,
    pub name: String,
    pub token_prefix: String,
    pub created_at: String,
    pub last_used: Option<String>,
    pub expires_at: Option<String>,
    pub revoked_at: Option<String>,
    /// IDs of the projects the token is limited to; `null` means no limit.
    pub project_ids: Option<Vec<String>>,
    pub read_only: bool,
}

/// Database row behind `ApiTokenInfo`.
#[derive(Debug, sqlx::FromRow)]
struct ApiTokenRow {
    id: String,
    name: String,
    token_prefix: String,
    created_at: String,
    last_used: Option<String>,
    expires_at: Option<String>,
    revoked_at: Option<String>,
    project_ids: Option<String>,
    read_only: bool,
}

impl From<ApiTokenRow> for ApiTokenInfo {
    fn from(row: ApiTokenRow) -> Self {
        ApiTokenInfo {
            id: row.id,
            name: row.name,
            token_prefix: row.token_prefix,
            created_at: row.created_at,
            last_used: row.last_used,
            expires_at: row.expires_at,
            revoked_at: row.revoked_at,
            project_ids: parse_project_ids(row.project_ids.as_deref()),
            read_only: row.read_only,
        }
    }
}

/// Response containing list of API tokens.
#[derive(Debug, Serialize)]
pub struct ListTokensResponse {
    pub tokens: Vec<ApiTokenInfo>,
}

/// OAuth state for CSRF protection
#[derive(Debug, sqlx::FromRow)]
struct OAuthState {
    id: String,
    #[allow(dead_code)]
    state: String,
    provider: String,
    /// If set, this is a "connect account" flow -- store token on this user instead of logging in.
    connect_user_id: Option<String>,
    #[allow(dead_code)]
    created_at: String,
    expires_at: String,
}

// ============================================================================
// Handlers
// ============================================================================

/// List available authentication providers.
///
/// GET /auth/providers
///
/// Returns all enabled auth providers that can be used for login.
#[axum::debug_handler]
async fn list_providers(State(_state): State<AppState>) -> Result<Json<ProvidersResponse>> {
    let config = crate::config();

    let providers: Vec<AuthProviderInfo> = config
        .auth
        .providers
        .iter()
        .filter(|(_, p)| p.enabled)
        .map(|(_, p)| AuthProviderInfo {
            id: p.id.clone(),
            display_name: p.display_name.clone(),
            icon: p.icon.clone(),
            provider_type: format!("{:?}", p.provider_type).to_lowercase(),
            client_id: Some(p.client_id.clone()),
            app_slug: p.app_slug.clone(),
        })
        .collect();

    Ok(Json(ProvidersResponse { providers }))
}

const OAUTH_STATE_COOKIE_PREFIX: &str = "fold_oauth_state_";
const OAUTH_STATE_TTL_MINUTES: i64 = 10;

/// Compute the lowercase hex SHA-256 digest stored in the OAuth state binding cookie.
pub fn oauth_state_cookie_value(state: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(state.as_bytes());
    hex::encode(hasher.finalize())
}

/// Per-flow cookie name (`fold_oauth_state_<first 8 hex chars of sha256(state)>`)
/// so concurrent login and connect flows in the same browser do not overwrite each other.
pub fn oauth_state_cookie_name(state: &str) -> String {
    let digest = oauth_state_cookie_value(state);
    format!("{}{}", OAUTH_STATE_COOKIE_PREFIX, &digest[..8])
}

/// Constant-time byte-slice equality check for comparing state cookie digests.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= std::hint::black_box(x ^ y);
    }
    diff == 0
}

fn build_oauth_state_cookie(state: &str, config: &crate::config::Config) -> Cookie<'static> {
    Cookie::build((
        oauth_state_cookie_name(state),
        oauth_state_cookie_value(state),
    ))
    .path("/auth/callback")
    .http_only(true)
    .secure(config.server.public_url.starts_with("https"))
    .same_site(SameSite::Lax)
    .max_age(time::Duration::minutes(OAUTH_STATE_TTL_MINUTES))
    .build()
}

fn clear_oauth_state_cookie(state: &str, config: &crate::config::Config) -> Cookie<'static> {
    Cookie::build((oauth_state_cookie_name(state), String::new()))
        .path("/auth/callback")
        .http_only(true)
        .secure(config.server.public_url.starts_with("https"))
        .same_site(SameSite::Lax)
        .max_age(time::Duration::seconds(0))
        .build()
}

/// Redirect to OAuth provider login page.
///
/// GET /auth/login/:provider
///
/// Initiates the OAuth flow by redirecting the user to the provider's
/// authorization endpoint. Stores state in the database and binds it to the
/// originating browser via an HttpOnly SameSite=Lax cookie.
#[axum::debug_handler]
async fn login_redirect(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(provider): Path<String>,
) -> Result<Response> {
    login_redirect_with_config(state, jar, provider, crate::config()).await
}

fn oauth_public_url<'a>(p: &crate::config::AuthProvider, url: &'a str) -> &'a str {
    match (&p.provider_type, &p.app_slug) {
        (crate::config::AuthProviderType::GitHub, Some(_)) => url.trim_end_matches('/'),
        _ => url,
    }
}

/// Core login redirect handler parameterized by config for offline testing.
pub async fn login_redirect_with_config(
    app_state: AppState,
    jar: CookieJar,
    provider: String,
    config: &crate::config::Config,
) -> Result<Response> {
    let provider_config = config
        .auth
        .providers
        .get(&provider)
        .ok_or_else(|| Error::NotFound(format!("Auth provider: {}", provider)))?;

    if !provider_config.enabled {
        return Err(Error::NotFound(format!("Auth provider: {}", provider)));
    }

    // Generate state for CSRF protection
    let csrf_state = nanoid::nanoid!(32);

    // Build authorization URL based on provider type
    let auth_url = match provider_config.provider_type {
        crate::config::AuthProviderType::GitHub => {
            if let Some(ref slug) = provider_config.app_slug {
                // Once installed, use OAuth authorise so returning sign-ins skip the install page.
                let (installed_count,): (i64,) = sqlx::query_as(
                    "SELECT COUNT(*) FROM connected_accounts WHERE provider = ? AND installation_id IS NOT NULL",
                )
                .bind(&provider)
                .fetch_one(&app_state.db)
                .await?;
                if installed_count > 0 {
                    let public_url = config.server.public_url.trim_end_matches('/');
                    format!(
                        "https://github.com/login/oauth/authorize?client_id={}&redirect_uri={public_url}/auth/callback/{provider}&state={csrf_state}",
                        provider_config.client_id,
                    )
                } else {
                    format!("https://github.com/apps/{slug}/installations/new?state={csrf_state}")
                }
            } else {
                // Legacy OAuth App fallback
                format!(
                    "https://github.com/login/oauth/authorize?client_id={}&redirect_uri={}/auth/callback/{}&scope={}&state={}",
                    provider_config.client_id,
                    config.server.public_url,
                    provider,
                    provider_config.scopes.join(" "),
                    csrf_state
                )
            }
        }
        crate::config::AuthProviderType::GitLab => {
            let issuer = provider_config
                .issuer
                .as_deref()
                .unwrap_or("https://gitlab.com");
            format!(
                "{}/oauth/authorize?client_id={}&redirect_uri={}/auth/callback/{}&response_type=code&scope={}&state={}",
                issuer,
                provider_config.client_id,
                config.server.public_url,
                provider,
                provider_config.scopes.join(" "),
                csrf_state
            )
        }
        crate::config::AuthProviderType::Oidc => {
            let issuer = provider_config
                .issuer
                .as_ref()
                .ok_or_else(|| Error::InvalidInput("OIDC provider requires issuer".into()))?;

            // Use OIDC discovery to get the correct authorization endpoint
            let discovery = get_oidc_discovery(issuer).await?;

            format!(
                "{}?client_id={}&redirect_uri={}/auth/callback/{}&response_type=code&scope={}&state={}",
                discovery.authorization_endpoint,
                provider_config.client_id,
                config.server.public_url,
                provider,
                provider_config.scopes.join(" "),
                csrf_state
            )
        }
    };

    // Store state in database for CSRF verification
    let state_id = uuid::Uuid::new_v4().to_string();
    let now = Utc::now();
    let expires = now + chrono::Duration::minutes(OAUTH_STATE_TTL_MINUTES);

    sqlx::query(
        r#"
        INSERT INTO oauth_states (id, state, provider, created_at, expires_at)
        VALUES (?, ?, ?, ?, ?)
        "#,
    )
    .bind(&state_id)
    .bind(&csrf_state)
    .bind(&provider)
    .bind(now.to_rfc3339())
    .bind(expires.to_rfc3339())
    .execute(&app_state.db)
    .await?;

    let jar = jar.add(build_oauth_state_cookie(&csrf_state, config));
    Ok((jar, Redirect::temporary(&auth_url)).into_response())
}

/// Optional endpoint overrides used by integration tests to point OAuth calls
/// at a local mock HTTP server instead of live GitHub endpoints.
#[derive(Debug, Default, Clone)]
pub struct OAuthEndpointOverrides {
    pub github_token_url: Option<String>,
    pub github_userinfo_url: Option<String>,
}

/// Handle OAuth callback from provider.
///
/// GET /auth/callback/:provider?code=...&state=...
///
/// Exchanges the authorization code for tokens, fetches user info,
/// and creates or updates the user in our database.
#[axum::debug_handler]
async fn oauth_callback(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(provider): Path<String>,
    Query(query): Query<OAuthCallbackQuery>,
) -> Result<Response> {
    oauth_callback_with_config(state, jar, provider, query, crate::config(), None).await
}

/// Core OAuth callback handler parameterized by config and optional test
/// endpoints so integration tests can exercise the full callback flow offline.
pub async fn oauth_callback_with_config(
    state: AppState,
    jar: CookieJar,
    provider: String,
    query: OAuthCallbackQuery,
    config: &crate::config::Config,
    endpoints: Option<&OAuthEndpointOverrides>,
) -> Result<Response> {
    // Check for OAuth errors
    if let Some(_error) = query.error {
        let _description = query.error_description.unwrap_or_default();
        return Err(Error::InvalidCredentials);
    }

    let code = query
        .code
        .ok_or_else(|| Error::InvalidInput("Missing authorization code".into()))?;

    let state_param = query
        .state
        .ok_or_else(|| Error::InvalidInput("Missing state parameter".into()))?;

    // Verify state from database
    let oauth_state: Option<OAuthState> =
        sqlx::query_as("SELECT * FROM oauth_states WHERE state = ?")
            .bind(&state_param)
            .fetch_optional(&state.db)
            .await?;

    let oauth_state =
        oauth_state.ok_or_else(|| Error::InvalidInput("Invalid or expired state".into()))?;

    // Check expiry
    let expires = chrono::DateTime::parse_from_rfc3339(&oauth_state.expires_at)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|_| Error::Internal("Invalid timestamp".into()))?;

    if expires < Utc::now() {
        sqlx::query("DELETE FROM oauth_states WHERE id = ?")
            .bind(&oauth_state.id)
            .execute(&state.db)
            .await?;
        return Err(Error::InvalidInput("State expired".into()));
    }

    // Verify provider matches
    if oauth_state.provider != provider {
        return Err(Error::InvalidInput("Provider mismatch".into()));
    }

    let provider_config = config
        .auth
        .providers
        .get(&provider)
        .ok_or_else(|| Error::NotFound(format!("Auth provider: {}", provider)))?;

    // Honour AUTH_PROVIDER_{NAME}_ENABLED on the callback too so an in-flight
    // OAuth state cannot complete after the provider is switched off.
    if !provider_config.enabled {
        let _ = sqlx::query("DELETE FROM oauth_states WHERE id = ?")
            .bind(&oauth_state.id)
            .execute(&state.db)
            .await;
        tracing::warn!(
            provider = %provider,
            "OAuth callback rejected: auth provider is disabled"
        );
        return Err(Error::PermissionDenied(format!(
            "Sign-in provider '{}' is disabled",
            provider
        )));
    }

    // Bind the OAuth state to the browser that started the login/connect flow.
    let expected_cookie_name = oauth_state_cookie_name(&state_param);
    let expected_cookie_value = oauth_state_cookie_value(&state_param);
    let state_cookie_matches = jar
        .get(&expected_cookie_name)
        .map(|cookie| constant_time_eq(cookie.value().as_bytes(), expected_cookie_value.as_bytes()))
        .unwrap_or(false);

    if !state_cookie_matches {
        let _ = sqlx::query("DELETE FROM oauth_states WHERE id = ?")
            .bind(&oauth_state.id)
            .execute(&state.db)
            .await;
        tracing::warn!(
            provider = %provider,
            "OAuth callback rejected: state cookie missing or mismatched"
        );
        return Err(Error::PermissionDenied(
            "OAuth state verification failed; please restart sign-in from the same browser."
                .into(),
        ));
    }

    // Exchange code for tokens
    let public_url = oauth_public_url(provider_config, &config.server.public_url);
    let token_result = exchange_code_for_tokens(
        provider_config,
        &code,
        &format!("{public_url}/auth/callback/{provider}"),
        endpoints,
    )
    .await?;

    // Fetch user info from provider
    let user_info =
        fetch_user_info(provider_config, &token_result.access_token, endpoints).await?;

    // GitHub App: installation_id comes from the callback query
    let installation_id = query.installation_id;

    // Clean up OAuth state
    let connect_user_id = oauth_state.connect_user_id.clone();
    sqlx::query("DELETE FROM oauth_states WHERE id = ?")
        .bind(&oauth_state.id)
        .execute(&state.db)
        .await?;

    // Clear the one-time browser state-binding cookie on every completed outcome
    let jar = jar.add(clear_oauth_state_cookie(&state_param, config));

    // Check if this is a "connect account" flow (user already logged in, linking a provider)
    if let Some(ref target_user_id) = connect_user_id {
        // Store the connected account on the existing user
        store_connected_account(
            &state,
            target_user_id,
            &provider,
            &user_info,
            &token_result,
            installation_id,
            provider_config,
        )
        .await?;

        // Return a small page that auto-closes (the connect flow opens in a new tab)
        let html = r#"<!DOCTYPE html>
<html><head><title>Connected</title></head>
<body style="font-family:system-ui;display:flex;align-items:center;justify-content:center;height:100vh;margin:0;background:#111;color:#eee">
<div style="text-align:center">
<h2>Account connected</h2>
<p>You can close this tab and return to Fold.</p>
<script>window.close()</script>
</div>
</body></html>"#.to_string();
        return Ok((jar, axum::response::Html(html)).into_response());
    }

    // Standard login flow: find existing user or create one if allowed
    let user_id = upsert_user(&state, provider_config, &user_info).await?;

    // Also store as a connected account for repo access (GitHub/GitLab)
    if matches!(
        provider_config.provider_type,
        crate::config::AuthProviderType::GitHub | crate::config::AuthProviderType::GitLab
    ) {
        store_connected_account(
            &state,
            &user_id,
            &provider,
            &user_info,
            &token_result,
            installation_id,
            provider_config,
        )
        .await?;
    }

    // Create session
    let session_id = nanoid::nanoid!(32);
    let session_expires = Utc::now() + chrono::Duration::days(7);

    sqlx::query(
        r#"
        INSERT INTO sessions (id, user_id, expires_at)
        VALUES (?, ?, ?)
        "#,
    )
    .bind(&session_id)
    .bind(&user_id)
    .bind(session_expires.to_rfc3339())
    .execute(&state.db)
    .await?;

    // Set session cookie
    let cookie = Cookie::build(("fold_session", session_id))
        .path("/")
        .http_only(true)
        .secure(config.server.public_url.starts_with("https"))
        .same_site(SameSite::Lax)
        .max_age(time::Duration::days(7))
        .build();

    let jar = jar.add(cookie);

    // Redirect to frontend
    let redirect_url = format!("{}/?login=success", config.server.public_url);
    Ok((jar, Redirect::temporary(&redirect_url)).into_response())
}

/// End the current session.
///
/// POST /auth/logout
///
/// Clears the session cookie and invalidates the session server-side.
#[axum::debug_handler]
async fn logout(State(state): State<AppState>, jar: CookieJar) -> Result<impl IntoResponse> {
    // Get session ID from cookie
    if let Some(cookie) = jar.get("fold_session") {
        let session_id = cookie.value();

        // Delete from database
        sqlx::query("DELETE FROM sessions WHERE id = ?")
            .bind(session_id)
            .execute(&state.db)
            .await?;
    }

    // Clear cookie
    let cookie = Cookie::build(("fold_session", ""))
        .path("/")
        .max_age(time::Duration::seconds(0))
        .build();

    let jar = jar.add(cookie);

    Ok((
        jar,
        Json(serde_json::json!({
            "message": "Logged out successfully"
        })),
    ))
}

/// Get current authenticated user information.
///
/// GET /auth/me
///
/// Returns the profile information for the currently authenticated user.
/// Accepts authentication via either session cookie or Bearer token.
#[axum::debug_handler]
async fn get_current_user(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
) -> Result<Json<UserInfo>> {
    // Fetch full user details from database
    let db_user: (String, Option<String>, Option<String>, String) = sqlx::query_as(
        r#"
        SELECT email, display_name, avatar_url, provider
        FROM users
        WHERE id = ?
        "#,
    )
    .bind(&user.user_id)
    .fetch_one(&state.db)
    .await?;

    Ok(Json(UserInfo {
        id: user.user_id.clone(),
        email: db_user.0,
        name: db_user
            .1
            .unwrap_or_else(|| user.name.clone().unwrap_or_default()),
        avatar_url: db_user.2,
        provider: db_user.3,
        roles: vec![user.role.clone()],
        created_at: Utc::now(),
    }))
}

/// Bootstrap initial admin user.
///
/// POST /auth/bootstrap
///
/// Creates the initial admin user using a bootstrap token. This endpoint
/// only works when no admin users exist in the system and a valid bootstrap
/// token is provided.
#[axum::debug_handler]
async fn bootstrap(
    State(state): State<AppState>,
    original_uri: OriginalUri,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    Json(request): Json<BootstrapRequest>,
) -> Result<Json<BootstrapResponse>> {
    let config = crate::config();
    let client_ip = connect_info.map(|ci| ci.0.ip());
    bootstrap_with_token(
        &state,
        config.auth.bootstrap_token.as_deref(),
        original_uri.0.path(),
        client_ip,
        request,
    )
    .await
}

pub(crate) async fn bootstrap_with_token(
    state: &AppState,
    configured_bootstrap_token: Option<&str>,
    route: &str,
    client_ip: Option<IpAddr>,
    request: BootstrapRequest,
) -> Result<Json<BootstrapResponse>> {
    // Refuse known-public keys even when configured as ADMIN_BOOTSTRAP_TOKEN.
    if crate::middleware::is_known_public_token(&request.token) {
        crate::middleware::log_rejected_token(
            crate::middleware::RejectionReason::PublicKey,
            None,
            "public_key",
            route,
            client_ip,
        );
        return Err(Error::PublicTokenRefused(
            crate::middleware::KNOWN_PUBLIC_TOKEN_REFUSAL_MESSAGE.to_string(),
        ));
    }

    // Verify bootstrap token (refuse missing, empty, whitespace-only, or
    // quoted-blank configured tokens here as well so config parsing is not the only guard).
    let expected_token = configured_bootstrap_token
        .filter(|token| !crate::config::is_blank_setting(token))
        .ok_or(Error::Forbidden)?;

    // Constant-time comparison: prevents byte-by-byte timing oracle. The plain
    // `!=` short-circuits on first mismatch and leaks the matched prefix length
    // through response timing.
    fn constant_time_eq(a: &str, b: &str) -> bool {
        if a.len() != b.len() {
            return false;
        }
        let mut r = 0u8;
        for (x, y) in a.bytes().zip(b.bytes()) {
            r |= x ^ y;
        }
        r == 0
    }
    if !constant_time_eq(&request.token, expected_token) {
        return Err(Error::InvalidCredentials);
    }

    // Check if any admin users exist - only allow bootstrap if no admins
    let admin_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users WHERE role = 'admin'")
        .fetch_one(&state.db)
        .await?;

    if admin_count.0 > 0 {
        return Err(Error::InvalidInput(
            "Bootstrap not allowed: admin user already exists".into(),
        ));
    }

    // Create admin user in database
    let user_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES (?, 'bootstrap', ?, ?, ?, 'admin', datetime('now'))
        "#,
    )
    .bind(&user_id)
    .bind(&request.email) // Use email as subject for bootstrap users
    .bind(&request.email)
    .bind(&request.name)
    .execute(&state.db)
    .await?;

    // Generate API token in format: fold_{prefix}_{secret}
    let prefix = nanoid::nanoid!(8);
    let secret = nanoid::nanoid!(32);
    let api_token = format!("fold_{}_{}", prefix, secret);

    // Hash the full token for storage
    let mut hasher = Sha256::new();
    hasher.update(api_token.as_bytes());
    let token_hash = hex::encode(hasher.finalize());

    // Store API token in database
    let token_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        r#"
        INSERT INTO api_tokens (id, user_id, name, token_hash, token_prefix, project_ids, created_at)
        VALUES (?, ?, 'Bootstrap Token', ?, ?, '[]', datetime('now'))
        "#,
    )
    .bind(&token_id)
    .bind(&user_id)
    .bind(&token_hash)
    .bind(&prefix)
    .execute(&state.db)
    .await?;

    // Ensure admin group exists
    let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    sqlx::query(
        r#"
        INSERT OR IGNORE INTO groups (id, name, description, is_system, created_at, updated_at)
        VALUES (?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind("group_admin")
    .bind("Admins")
    .bind("System administrators with global access")
    .bind(1)
    .bind(&now)
    .bind(&now)
    .execute(&state.db)
    .await?;

    // Add user to admin group
    sqlx::query(
        r#"
        INSERT INTO group_members (group_id, user_id, created_at)
        VALUES (?, ?, ?)
        "#,
    )
    .bind("group_admin")
    .bind(&user_id)
    .bind(&now)
    .execute(&state.db)
    .await?;

    Ok(Json(BootstrapResponse {
        user_id,
        api_token,
        message: "Admin user created successfully".into(),
    }))
}

// ============================================================================
// API Token Management Handlers
// ============================================================================

/// Project-scoped and read-only tokens cannot inspect, create, or revoke
/// credentials. Otherwise they could escape their own limits by minting an
/// unrestricted token, or interfere with a more privileged sibling token.
fn require_unscoped_token_or_session(token: Option<&AuthContext>) -> Result<()> {
    if token.is_some_and(AuthContext::is_restricted) {
        Err(Error::Forbidden)
    } else {
        Ok(())
    }
}

/// Non-admin users may create API tokens only from a signed-in browser session,
/// never by presenting an API token. Admins may use either a browser session or
/// an unrestricted API token; project-scoped and read-only tokens stay refused
/// for everyone.
fn require_token_create_auth(user: &AuthUser, token: Option<&AuthContext>) -> Result<()> {
    require_unscoped_token_or_session(token)?;
    if token.is_some() && !user.is_admin() {
        return Err(Error::PermissionDenied(
            "Non-admin users can only create API tokens from a signed-in browser session".into(),
        ));
    }
    Ok(())
}

/// Route-level gate for `POST /auth/tokens` so disallowed token callers receive
/// `403 Forbidden` before JSON body extraction.
async fn require_token_create_middleware(req: Request<Body>, next: Next) -> Result<Response> {
    {
        let user = req
            .extensions()
            .get::<AuthUser>()
            .ok_or(Error::Unauthenticated)?;
        let token = req.extensions().get::<AuthContext>();
        require_token_create_auth(user, token)?;
    }
    Ok(next.run(req).await)
}

/// Turn requested project IDs or slugs into the canonical IDs a token stores.
///
/// Each one must be a project the token's user can read now. A project that
/// does not exist gets the same answer as one the user cannot read, so the
/// error never confirms that a project exists.
async fn resolve_token_projects(
    state: &AppState,
    user_id: &str,
    requested: &[String],
) -> Result<Vec<String>> {
    // An empty list is stored as "no limit", so a caller whose list came out
    // empty must not end up with a token that reaches every project.
    if requested.is_empty() {
        return Err(Error::InvalidInput(
            "project_ids is empty: name at least one project, or leave it out to reach all of the user's projects"
                .into(),
        ));
    }

    let user = db::get_user(&state.db, user_id).await?;
    let permissions = PermissionService::new(state.db.clone());
    let mut project_ids: Vec<String> = Vec::new();
    for reference in requested {
        let unavailable = || {
            Error::NotFound(format!(
                "Project not found, or the token's user cannot read it: {}",
                reference
            ))
        };
        let project = match db::get_project_by_id_or_slug(&state.db, reference).await {
            Ok(project) => project,
            Err(Error::NotFound(_)) => return Err(unavailable()),
            Err(error) => return Err(error),
        };
        if !permissions
            .can_read_project(&user.id, &project.id, &user.role)
            .await?
        {
            return Err(unavailable());
        }
        if !project_ids.contains(&project.id) {
            project_ids.push(project.id);
        }
    }
    Ok(project_ids)
}

/// List all API tokens for the authenticated user.
///
/// GET /auth/tokens
///
/// Returns all tokens (active, expired, and revoked) for the current user.
/// Token secrets are never returned - only metadata and prefix for identification.
#[axum::debug_handler]
async fn list_tokens(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    token_auth: Option<Extension<AuthContext>>,
) -> Result<Json<ListTokensResponse>> {
    require_unscoped_token_or_session(token_auth.as_ref().map(|extension| &extension.0))?;

    let rows: Vec<ApiTokenRow> = sqlx::query_as(
        r#"
        SELECT id, name, token_prefix, created_at, last_used, expires_at, revoked_at,
               project_ids, read_only
        FROM api_tokens
        WHERE user_id = ?
        ORDER BY created_at DESC
        "#,
    )
    .bind(&user.user_id)
    .fetch_all(&state.db)
    .await?;

    let tokens = rows.into_iter().map(ApiTokenInfo::from).collect();

    Ok(Json(ListTokensResponse { tokens }))
}

/// Create a new API token for the authenticated user or another user (admin only).
///
/// POST /auth/tokens
///
/// Creates a new API token with the specified name and optional expiry.
/// The full token value is returned only once in the response.
///
/// `project_ids` limits the token to those projects and `read_only` stops it
/// changing anything. Both only narrow what the token's user can do.
///
/// Non-admin users may create API tokens only from a signed-in browser session,
/// never by presenting an API token. Admins may create tokens from either a
/// browser session or an unrestricted API token (and may pass `user_id` to
/// create tokens for other users). Project-scoped and read-only tokens are
/// always refused.
#[axum::debug_handler]
async fn create_token(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    token_auth: Option<Extension<AuthContext>>,
    Json(request): Json<CreateTokenRequest>,
) -> Result<Json<CreateTokenResponse>> {
    require_token_create_auth(&user, token_auth.as_ref().map(|extension| &extension.0))?;

    // Validate name
    let name = request.name.trim();
    if name.is_empty() {
        return Err(Error::InvalidInput("Token name cannot be empty".into()));
    }
    if name.len() > 100 {
        return Err(Error::InvalidInput(
            "Token name too long (max 100 characters)".into(),
        ));
    }

    // Determine which user to create the token for
    eprintln!(
        "DEBUG create_token: request.user_id = {:?}, authenticated user = {}, is_admin = {}",
        request.user_id,
        user.user_id,
        user.is_admin()
    );
    let target_user_id = if let Some(user_id) = request.user_id {
        eprintln!("DEBUG: Creating token for specified user: {}", user_id);
        // Only admins can create tokens for other users
        if user_id != user.user_id && !user.is_admin() {
            return Err(Error::Forbidden);
        }
        user_id
    } else {
        eprintln!(
            "DEBUG: No user_id provided, using authenticated user: {}",
            user.user_id
        );
        user.user_id.clone()
    };
    eprintln!("DEBUG: Final target_user_id = {}", target_user_id);

    let project_ids = match request.project_ids.as_deref() {
        Some(requested) => Some(resolve_token_projects(&state, &target_user_id, requested).await?),
        None => None,
    };
    // Stored as a JSON array, where the empty array means no project limit.
    let stored_project_ids = serde_json::to_string(project_ids.as_deref().unwrap_or_default())?;

    // Generate API token in format: fold_{prefix}_{secret}
    let prefix = nanoid::nanoid!(8);
    let secret = nanoid::nanoid!(32);
    let api_token = format!("fold_{}_{}", prefix, secret);

    // Hash the full token for storage
    let mut hasher = Sha256::new();
    hasher.update(api_token.as_bytes());
    let token_hash = hex::encode(hasher.finalize());

    // Calculate expiry if specified
    let expires_at = request.expires_in_days.map(|days| {
        (Utc::now() + chrono::Duration::days(days))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string()
    });

    let created_at = Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let token_id = uuid::Uuid::new_v4().to_string();

    // Store token in database
    sqlx::query(
        r#"
        INSERT INTO api_tokens (id, user_id, name, token_hash, token_prefix, project_ids, read_only, created_at, expires_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(&token_id)
    .bind(&target_user_id)
    .bind(name)
    .bind(&token_hash)
    .bind(&prefix)
    .bind(&stored_project_ids)
    .bind(request.read_only)
    .bind(&created_at)
    .bind(&expires_at)
    .execute(&state.db)
    .await?;

    Ok(Json(CreateTokenResponse {
        id: token_id,
        name: name.to_string(),
        token: api_token,
        token_prefix: prefix,
        created_at,
        expires_at,
        project_ids,
        read_only: request.read_only,
    }))
}

/// Revoke an API token.
///
/// DELETE /auth/tokens/:token_id
///
/// Marks the token as revoked. Revoked tokens cannot be used for authentication.
#[axum::debug_handler]
async fn revoke_token(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    token_auth: Option<Extension<AuthContext>>,
    Path(token_id): Path<String>,
) -> Result<Json<serde_json::Value>> {
    require_unscoped_token_or_session(token_auth.as_ref().map(|extension| &extension.0))?;

    // Verify the token belongs to the user
    let token_exists: Option<(String,)> =
        sqlx::query_as("SELECT id FROM api_tokens WHERE id = ? AND user_id = ?")
            .bind(&token_id)
            .bind(&user.user_id)
            .fetch_optional(&state.db)
            .await?;

    if token_exists.is_none() {
        return Err(Error::NotFound(format!("Token {}", token_id)));
    }

    // Mark as revoked
    let revoked_at = Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    sqlx::query("UPDATE api_tokens SET revoked_at = ? WHERE id = ?")
        .bind(&revoked_at)
        .bind(&token_id)
        .execute(&state.db)
        .await?;

    Ok(Json(serde_json::json!({
        "message": "Token revoked successfully",
        "token_id": token_id
    })))
}

/// List API tokens for any user (admin only).
#[axum::debug_handler]
async fn admin_list_user_tokens(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthUser>,
    token_auth: Option<Extension<AuthContext>>,
    Path(user_id): Path<String>,
) -> Result<Json<ListTokensResponse>> {
    require_unscoped_token_or_session(token_auth.as_ref().map(|extension| &extension.0))?;

    // Only admins can list tokens for other users
    if !auth.is_admin() {
        return Err(Error::Forbidden);
    }

    let rows: Vec<ApiTokenRow> = sqlx::query_as(
        r#"
        SELECT id, name, token_prefix, created_at, last_used, expires_at, revoked_at,
               project_ids, read_only
        FROM api_tokens
        WHERE user_id = ? AND revoked_at IS NULL
        ORDER BY created_at DESC
        "#,
    )
    .bind(&user_id)
    .fetch_all(&state.db)
    .await?;

    let tokens = rows.into_iter().map(ApiTokenInfo::from).collect();

    Ok(Json(ListTokensResponse { tokens }))
}

/// Revoke an API token for any user (admin only).
#[axum::debug_handler]
async fn admin_revoke_user_token(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthUser>,
    token_auth: Option<Extension<AuthContext>>,
    Path((user_id, token_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>> {
    require_unscoped_token_or_session(token_auth.as_ref().map(|extension| &extension.0))?;

    // Only admins can revoke tokens for other users
    if !auth.is_admin() {
        return Err(Error::Forbidden);
    }

    // Verify the token belongs to the user
    let token_user: Option<(String,)> =
        sqlx::query_as("SELECT user_id FROM api_tokens WHERE id = ?")
            .bind(&token_id)
            .fetch_optional(&state.db)
            .await?;

    match token_user {
        None => return Err(Error::NotFound("Token not found".to_string())),
        Some((token_user_id,)) if token_user_id != user_id => {
            return Err(Error::InvalidInput(
                "Token does not belong to this user".to_string(),
            ))
        }
        _ => {}
    }

    // Mark as revoked
    let revoked_at = Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
    sqlx::query("UPDATE api_tokens SET revoked_at = ? WHERE id = ?")
        .bind(&revoked_at)
        .bind(&token_id)
        .execute(&state.db)
        .await?;

    Ok(Json(serde_json::json!({
        "message": "Token revoked successfully",
        "token_id": token_id
    })))
}

// ============================================================================
// Connected Accounts Handlers
// ============================================================================

/// List connected accounts for the current user.
///
/// GET /auth/connections
///
/// Returns all connected GitHub/GitLab accounts without exposing tokens.
#[axum::debug_handler]
async fn list_connections(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    token_auth: Option<Extension<AuthContext>>,
) -> Result<Json<serde_json::Value>> {
    require_unscoped_token_or_session(token_auth.as_ref().map(|extension| &extension.0))?;

    let accounts = db::list_user_connected_accounts(&state.db, &user.user_id).await?;

    let connections: Vec<serde_json::Value> = accounts
        .into_iter()
        .map(|a| {
            serde_json::json!({
                "id": a.id,
                "provider": a.provider,
                "username": a.provider_username,
                "scopes": a.scopes,
                "token_expires_at": a.token_expires_at,
                "installation_id": a.installation_id,
                "created_at": a.created_at,
                "updated_at": a.updated_at,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "connections": connections
    })))
}

/// Delete a connected account.
///
/// DELETE /auth/connections/:connection_id
///
/// Removes a connected GitHub/GitLab account. Projects that used this account's
/// token will retain the token they were created with.
#[axum::debug_handler]
async fn delete_connection(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    token_auth: Option<Extension<AuthContext>>,
    Path(connection_id): Path<String>,
) -> Result<Json<serde_json::Value>> {
    require_unscoped_token_or_session(token_auth.as_ref().map(|extension| &extension.0))?;

    let account = db::get_connected_account_for_user(&state.db, &connection_id, &user.user_id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Connection {}", connection_id)))?;

    // Drop the copied token on any project this account cannot be used with,
    // so removing the connection does not fall back to it. Matching GitHub
    // projects keep their token as before.
    for provider in ["github", "gitlab"] {
        if crate::services::check_account_provider(&account, provider).is_err() {
            sqlx::query(
                "UPDATE projects SET access_token = NULL, connected_account_id = NULL \
                 WHERE provider = ? AND connected_account_id = ?",
            )
            .bind(provider)
            .bind(&connection_id)
            .execute(&state.db)
            .await?;
        }
    }

    let deleted = db::delete_connected_account(&state.db, &connection_id, &user.user_id).await?;

    if !deleted {
        return Err(Error::NotFound(format!("Connection {}", connection_id)));
    }

    Ok(Json(serde_json::json!({
        "deleted": true,
        "connection_id": connection_id
    })))
}

/// List repositories accessible via a connected account.
///
/// GET /auth/connections/:connection_id/repos?search=...&page=1&per_page=50
///
/// Uses the connected account's token to list repos from GitHub/GitLab.
#[derive(Debug, Deserialize)]
struct ListReposQuery {
    search: Option<String>,
    #[serde(default = "default_page")]
    page: u32,
    #[serde(default = "default_per_page")]
    per_page: u32,
}

fn default_page() -> u32 {
    1
}
fn default_per_page() -> u32 {
    50
}

#[axum::debug_handler]
async fn list_connection_repos(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    token_auth: Option<Extension<AuthContext>>,
    Path(connection_id): Path<String>,
    Query(query): Query<ListReposQuery>,
) -> Result<Json<serde_json::Value>> {
    require_unscoped_token_or_session(token_auth.as_ref().map(|extension| &extension.0))?;

    // Get the full connected account (for token refresh + installation_id)
    let account = db::get_connected_account_for_user(&state.db, &connection_id, &user.user_id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Connection {}", connection_id)))?;

    // Get a valid (possibly refreshed) token
    let token = crate::services::get_token_for_provider(&state.db, &account, "github").await?;

    // Use installation-based listing for GitHub App accounts
    let repos = if account.provider == "github" && account.installation_id.is_some() {
        state
            .github
            .list_installation_repos(
                account.installation_id.unwrap(),
                query.per_page.min(100),
                query.page,
                &token,
            )
            .await?
    } else {
        // Fallback for legacy OAuth App tokens
        state
            .github
            .list_user_repos(query.per_page.min(100), query.page, &token)
            .await?
    };

    // Filter by search term if provided
    let filtered: Vec<_> = if let Some(ref search) = query.search {
        let search_lower = search.to_lowercase();
        repos
            .into_iter()
            .filter(|r| r.full_name.to_lowercase().contains(&search_lower))
            .collect()
    } else {
        repos
    };

    let repos_json: Vec<serde_json::Value> = filtered
        .into_iter()
        .map(|r| {
            serde_json::json!({
                "id": r.id,
                "name": r.name,
                "full_name": r.full_name,
                "description": r.description,
                "default_branch": r.default_branch,
                "private": r.private,
                "html_url": r.html_url,
                "clone_url": r.clone_url,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "repos": repos_json,
        "page": query.page,
        "per_page": query.per_page,
    })))
}

/// List branches for a repository via a connected account.
///
/// GET /auth/connections/:connection_id/repos/:owner/:repo/branches
#[axum::debug_handler]
async fn list_connection_repo_branches(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    token_auth: Option<Extension<AuthContext>>,
    Path((connection_id, owner, repo)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>> {
    require_unscoped_token_or_session(token_auth.as_ref().map(|extension| &extension.0))?;

    let account = db::get_connected_account_for_user(&state.db, &connection_id, &user.user_id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Connection {}", connection_id)))?;
    let token = crate::services::get_token_for_provider(&state.db, &account, "github").await?;

    let branches = state
        .github
        .list_branches(&owner, &repo, 100, &token)
        .await?;

    let branches_json: Vec<serde_json::Value> = branches
        .into_iter()
        .map(|b| {
            serde_json::json!({
                "name": b.name,
                "sha": b.commit.sha,
                "protected": b.is_protected,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "branches": branches_json,
    })))
}

/// Query parameters for the connect endpoint.
#[derive(Debug, Default, Deserialize)]
pub struct ConnectQuery {
    /// Legacy API token query parameter (always refused; account linking requires
    /// a signed-in browser session cookie).
    pub token: Option<String>,
    /// Redirect to the GitHub App installation page instead of OAuth authorise.
    #[serde(default)]
    pub install: bool,
}

/// Resolve the authenticated user for the connect endpoint.
///
/// Account linking requires a signed-in browser session cookie (`fold_session`).
/// API tokens (`?token=` query parameter or `Authorization` header) are refused
/// and never fall back to a session cookie.
async fn resolve_connect_user(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    jar: &CookieJar,
    query_token: Option<&str>,
    route: &str,
    client_ip: Option<IpAddr>,
) -> Result<AuthUser> {
    // 1. Refuse explicit API token credentials (never fall back to a cookie).
    // Check known-public keys first so they continue to log reason="public_key"
    // and return the 401 recovery message.
    if let Some(auth_header) = headers.get(axum::http::header::AUTHORIZATION) {
        if let Ok(auth_str) = auth_header.to_str() {
            if let Some(token) = auth_str.strip_prefix("Bearer ") {
                if crate::middleware::is_known_public_token(token) {
                    crate::middleware::log_rejected_token(
                        crate::middleware::RejectionReason::PublicKey,
                        None,
                        "public_key",
                        route,
                        client_ip,
                    );
                    return Err(Error::PublicTokenRefused(
                        crate::middleware::KNOWN_PUBLIC_TOKEN_REFUSAL_MESSAGE.to_string(),
                    ));
                }
            }
        }
        return Err(Error::PermissionDenied(
            "Linking an external account requires a signed-in browser session; API tokens cannot be used to connect accounts"
                .into(),
        ));
    }

    if let Some(token) = query_token {
        if crate::middleware::is_known_public_token(token) {
            crate::middleware::log_rejected_token(
                crate::middleware::RejectionReason::PublicKey,
                None,
                "public_key",
                route,
                client_ip,
            );
            return Err(Error::PublicTokenRefused(
                crate::middleware::KNOWN_PUBLIC_TOKEN_REFUSAL_MESSAGE.to_string(),
            ));
        }
        return Err(Error::PermissionDenied(
            "Linking an external account requires a signed-in browser session; API tokens cannot be used to connect accounts"
                .into(),
        ));
    }

    // 2. Require a valid signed-in browser session cookie.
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
                    return Ok(AuthUser {
                        user_id: user.id,
                        email: user.email,
                        name: user.display_name,
                        role: user.role,
                    });
                }
            }
        }
    }

    Err(Error::Unauthenticated)
}

/// Redirect to OAuth provider for connecting an account (not logging in).
///
/// GET /auth/connect/:provider
///
/// Requires a signed-in browser session cookie (`fold_session`); API tokens
/// (`?token=` or `Authorization` header) are refused. On completion the OAuth
/// callback stores the provider token on the current user without creating a
/// new session.
#[axum::debug_handler]
async fn connect_redirect(
    State(app_state): State<AppState>,
    original_uri: OriginalUri,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: axum::http::HeaderMap,
    jar: CookieJar,
    Path(provider): Path<String>,
    Query(query): Query<ConnectQuery>,
) -> Result<Response> {
    let client_ip = connect_info.map(|ci| ci.0.ip());
    connect_redirect_inner(
        app_state,
        &headers,
        jar,
        provider,
        query,
        crate::config(),
        original_uri.0.path(),
        client_ip,
    )
    .await
}

/// Core connect redirect handler parameterized by config for offline testing.
pub async fn connect_redirect_with_config(
    app_state: AppState,
    jar: CookieJar,
    provider: String,
    query: ConnectQuery,
    config: &crate::config::Config,
) -> Result<Response> {
    let route = format!("/auth/connect/{}", provider);
    let headers = axum::http::HeaderMap::new();
    connect_redirect_inner(
        app_state, &headers, jar, provider, query, config, &route, None,
    )
    .await
}

async fn connect_redirect_inner(
    app_state: AppState,
    headers: &axum::http::HeaderMap,
    jar: CookieJar,
    provider: String,
    query: ConnectQuery,
    config: &crate::config::Config,
    route: &str,
    client_ip: Option<IpAddr>,
) -> Result<Response> {
    // Authenticate: require a signed-in browser session cookie (refuse API tokens)
    let user = resolve_connect_user(
        &app_state,
        headers,
        &jar,
        query.token.as_deref(),
        route,
        client_ip,
    )
    .await?;

    let provider_config = config
        .auth
        .providers
        .get(&provider)
        .ok_or_else(|| Error::NotFound(format!("Auth provider: {}", provider)))?;

    if !provider_config.enabled {
        return Err(Error::NotFound(format!("Auth provider: {}", provider)));
    }

    // Generate state for CSRF protection
    let csrf_state = nanoid::nanoid!(32);

    // Build authorization URL -- force account picker so user can connect a different account.
    // Use /installations/new when install=true on a GitHub App; otherwise use OAuth authorise.
    let auth_url = match provider_config.provider_type {
        crate::config::AuthProviderType::GitHub
            if query.install && provider_config.app_slug.is_some() =>
        {
            let slug = provider_config.app_slug.as_deref().unwrap_or_default();
            format!("https://github.com/apps/{slug}/installations/new?state={csrf_state}")
        }
        crate::config::AuthProviderType::GitHub => {
            format!(
                "https://github.com/login/oauth/authorize?client_id={}&redirect_uri={}/auth/callback/{}&state={}",
                provider_config.client_id,
                oauth_public_url(provider_config, &config.server.public_url),
                provider,
                csrf_state
            )
        }
        crate::config::AuthProviderType::GitLab => {
            let issuer = provider_config
                .issuer
                .as_deref()
                .unwrap_or("https://gitlab.com");
            format!(
                "{}/oauth/authorize?client_id={}&redirect_uri={}/auth/callback/{}&response_type=code&scope={}&state={}",
                issuer,
                provider_config.client_id,
                config.server.public_url,
                provider,
                provider_config.scopes.join(" "),
                csrf_state
            )
        }
        crate::config::AuthProviderType::Oidc => {
            return Err(Error::InvalidInput(
                "OIDC providers do not support account connection".into(),
            ));
        }
    };

    // Store state with connect_user_id to flag this as a connect flow
    let state_id = uuid::Uuid::new_v4().to_string();
    let now = Utc::now();
    let expires = now + chrono::Duration::minutes(OAUTH_STATE_TTL_MINUTES);

    sqlx::query(
        r#"
        INSERT INTO oauth_states (id, state, provider, connect_user_id, created_at, expires_at)
        VALUES (?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(&state_id)
    .bind(&csrf_state)
    .bind(&provider)
    .bind(&user.user_id)
    .bind(now.to_rfc3339())
    .bind(expires.to_rfc3339())
    .execute(&app_state.db)
    .await?;

    let jar = jar.add(build_oauth_state_cookie(&csrf_state, config));
    Ok((jar, Redirect::temporary(&auth_url)).into_response())
}

/// Store a connected account after OAuth callback.
async fn store_connected_account(
    state: &AppState,
    user_id: &str,
    provider: &str,
    user_info: &OAuthUserInfo,
    token_result: &TokenExchangeResult,
    installation_id: Option<i64>,
    provider_config: &crate::config::AuthProvider,
) -> Result<()> {
    let account_id = uuid::Uuid::new_v4().to_string();

    db::create_or_update_connected_account(
        &state.db,
        db::CreateConnectedAccount {
            id: account_id,
            user_id: user_id.to_string(),
            provider: provider.to_string(),
            provider_user_id: user_info.provider_id.clone(),
            provider_username: user_info.name.clone(),
            access_token: token_result.access_token.clone(),
            refresh_token: token_result.refresh_token.clone(),
            token_expires_at: token_result.token_expires_at.map(|t| t.to_rfc3339()),
            refresh_token_expires_at: token_result
                .refresh_token_expires_at
                .map(|t| t.to_rfc3339()),
            installation_id,
            scopes: Some(provider_config.scopes.join(" ")),
        },
    )
    .await?;

    Ok(())
}

// ============================================================================
// Helper Functions
// ============================================================================

/// Result of exchanging an authorization code for tokens.
struct TokenExchangeResult {
    access_token: String,
    id_token: Option<String>,
    refresh_token: Option<String>,
    token_expires_at: Option<chrono::DateTime<chrono::Utc>>,
    refresh_token_expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Exchange authorization code for access/ID tokens.
async fn exchange_code_for_tokens(
    provider: &crate::config::AuthProvider,
    code: &str,
    redirect_uri: &str,
    endpoints: Option<&OAuthEndpointOverrides>,
) -> Result<TokenExchangeResult> {
    let client = reqwest::Client::builder()
        .build()
        .map_err(|e| Error::Internal(format!("Failed to create HTTP client: {}", e)))?;

    let token_url = match provider.provider_type {
        crate::config::AuthProviderType::GitHub => endpoints
            .and_then(|e| e.github_token_url.clone())
            .unwrap_or_else(|| "https://github.com/login/oauth/access_token".to_string()),
        crate::config::AuthProviderType::GitLab => {
            let issuer = provider.issuer.as_deref().unwrap_or("https://gitlab.com");
            format!("{}/oauth/token", issuer)
        }
        crate::config::AuthProviderType::Oidc => {
            let issuer = provider
                .issuer
                .as_ref()
                .ok_or_else(|| Error::InvalidInput("OIDC provider requires issuer".into()))?;

            // Use OIDC discovery to get the correct token endpoint
            let discovery = get_oidc_discovery(issuer).await?;
            discovery.token_endpoint
        }
    };

    let response = client
        .post(&token_url)
        .header("Accept", "application/json")
        .form(&[
            ("client_id", provider.client_id.as_str()),
            ("client_secret", provider.client_secret.as_str()),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("grant_type", "authorization_code"),
        ])
        .send()
        .await?;

    if !response.status().is_success() {
        let error_text = response.text().await.unwrap_or_default();
        tracing::error!("Token exchange failed: {}", error_text);
        return Err(Error::InvalidCredentials);
    }

    #[derive(Deserialize)]
    struct TokenResponse {
        access_token: Option<String>,
        id_token: Option<String>,
        refresh_token: Option<String>,
        expires_in: Option<i64>,
        refresh_token_expires_in: Option<i64>,
        error: Option<String>,
        error_description: Option<String>,
    }

    let tokens: TokenResponse = response.json().await?;

    // GitHub can return 200 with an error field instead of an access_token
    if let Some(ref err) = tokens.error {
        let desc = tokens.error_description.as_deref().unwrap_or("");
        tracing::error!("OAuth token exchange error: {} {}", err, desc);
        return Err(Error::Internal(format!("OAuth error: {} {}", err, desc)));
    }

    let access_token = tokens
        .access_token
        .ok_or_else(|| Error::Internal("Token exchange returned no access_token".into()))?;

    let now = Utc::now();
    let token_expires_at = tokens
        .expires_in
        .map(|s| now + chrono::Duration::seconds(s));
    let refresh_token_expires_at = tokens
        .refresh_token_expires_in
        .map(|s| now + chrono::Duration::seconds(s));

    Ok(TokenExchangeResult {
        access_token,
        id_token: tokens.id_token,
        refresh_token: tokens.refresh_token,
        token_expires_at,
        refresh_token_expires_at,
    })
}

/// Fetch user information from the OAuth provider.
async fn fetch_user_info(
    provider: &crate::config::AuthProvider,
    access_token: &str,
    endpoints: Option<&OAuthEndpointOverrides>,
) -> Result<OAuthUserInfo> {
    let client = reqwest::Client::builder()
        .build()
        .map_err(|e| Error::Internal(format!("Failed to create HTTP client: {}", e)))?;

    let (url, auth_header) = match provider.provider_type {
        crate::config::AuthProviderType::GitHub => (
            endpoints
                .and_then(|e| e.github_userinfo_url.clone())
                .unwrap_or_else(|| "https://api.github.com/user".to_string()),
            format!("token {}", access_token),
        ),
        crate::config::AuthProviderType::GitLab => {
            let issuer = provider.issuer.as_deref().unwrap_or("https://gitlab.com");
            (
                format!("{}/api/v4/user", issuer),
                format!("Bearer {}", access_token),
            )
        }
        crate::config::AuthProviderType::Oidc => {
            let issuer = provider
                .issuer
                .as_ref()
                .ok_or_else(|| Error::InvalidInput("OIDC provider requires issuer".into()))?;

            // Use OIDC discovery to get the correct userinfo endpoint
            let discovery = get_oidc_discovery(issuer).await?;
            (
                discovery.userinfo_endpoint,
                format!("Bearer {}", access_token),
            )
        }
    };

    let response = client
        .get(&url)
        .header("Authorization", auth_header)
        .header("User-Agent", "Fold/1.0")
        .send()
        .await?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        tracing::error!("Failed to fetch user info: {} {}", status, body);
        return Err(Error::Internal(format!(
            "Failed to fetch user info: {} {}",
            status, body
        )));
    }

    // Parse response based on provider type
    match provider.provider_type {
        crate::config::AuthProviderType::GitHub => {
            #[derive(Deserialize)]
            struct GitHubUser {
                id: i64,
                login: String,
                email: Option<String>,
                name: Option<String>,
                avatar_url: Option<String>,
            }

            let user: GitHubUser = response.json().await?;
            Ok(OAuthUserInfo {
                provider_id: user.id.to_string(),
                email: user
                    .email
                    .unwrap_or_else(|| format!("{}@github.local", user.login)),
                name: user.name.unwrap_or(user.login),
                avatar_url: user.avatar_url,
            })
        }
        crate::config::AuthProviderType::GitLab => {
            #[derive(Deserialize)]
            struct GitLabUser {
                id: i64,
                #[allow(dead_code)]
                username: String,
                email: String,
                name: String,
                avatar_url: Option<String>,
            }

            let user: GitLabUser = response.json().await?;
            Ok(OAuthUserInfo {
                provider_id: user.id.to_string(),
                email: user.email,
                name: user.name,
                avatar_url: user.avatar_url,
            })
        }
        crate::config::AuthProviderType::Oidc => {
            #[derive(Deserialize)]
            struct OidcUserInfo {
                sub: String,
                email: Option<String>,
                name: Option<String>,
                picture: Option<String>,
            }

            let user: OidcUserInfo = response.json().await?;
            Ok(OAuthUserInfo {
                provider_id: user.sub.clone(),
                email: user
                    .email
                    .unwrap_or_else(|| format!("{}@oidc.local", user.sub)),
                name: user.name.unwrap_or_else(|| user.sub.clone()),
                avatar_url: user.picture,
            })
        }
    }
}

/// User info extracted from OAuth provider.
struct OAuthUserInfo {
    provider_id: String,
    email: String,
    name: String,
    avatar_url: Option<String>,
}

/// Create or update user in database.
///
/// Existing users matched by `(provider, subject)` or by a unique linked
/// `connected_accounts` row are always allowed to sign in. When no matching
/// user exists, `provider.allow_new_users` must be `true`; otherwise sign-in
/// is refused with a clear `PermissionDenied` error.
async fn upsert_user(
    state: &AppState,
    provider: &crate::config::AuthProvider,
    user_info: &OAuthUserInfo,
) -> Result<String> {
    // Check if user exists by provider + subject
    let existing: Option<(String,)> =
        sqlx::query_as("SELECT id FROM users WHERE provider = ? AND subject = ?")
            .bind(&provider.id)
            .bind(&user_info.provider_id)
            .fetch_optional(&state.db)
            .await?;

    if let Some((user_id,)) = existing {
        // Update existing user
        sqlx::query(
            r#"
            UPDATE users
            SET email = ?, display_name = ?, avatar_url = ?, last_login = datetime('now')
            WHERE id = ?
            "#,
        )
        .bind(&user_info.email)
        .bind(&user_info.name)
        .bind(&user_info.avatar_url)
        .bind(&user_id)
        .execute(&state.db)
        .await?;

        return Ok(user_id);
    }

    // Check if an existing user has this provider account linked in connected_accounts.
    let connected: Vec<(String,)> = sqlx::query_as(
        r#"
        SELECT ca.user_id
        FROM connected_accounts ca
        INNER JOIN users u ON u.id = ca.user_id
        WHERE ca.provider = ? AND ca.provider_user_id = ?
        ORDER BY ca.updated_at DESC
        LIMIT 2
        "#,
    )
    .bind(&provider.id)
    .bind(&user_info.provider_id)
    .fetch_all(&state.db)
    .await?;

    if connected.len() == 1 {
        let user_id = connected[0].0.clone();
        sqlx::query("UPDATE users SET last_login = datetime('now') WHERE id = ?")
            .bind(&user_id)
            .execute(&state.db)
            .await?;
        return Ok(user_id);
    }

    if connected.len() > 1 {
        tracing::warn!(
            provider = %provider.id,
            subject = %user_info.provider_id,
            "OAuth sign-in refused: multiple Fold accounts linked to the same provider account"
        );
        return Err(Error::PermissionDenied(
            "Multiple Fold accounts are linked to this provider account; sign in with your primary method or contact an administrator."
                .into(),
        ));
    }

    if !provider.allow_new_users {
        tracing::warn!(
            provider = %provider.id,
            subject = %user_info.provider_id,
            "OAuth sign-in refused: new user sign-up is disabled for provider"
        );
        return Err(Error::PermissionDenied(format!(
            "New user sign-up via '{}' is disabled. Ask an administrator to create your account or set AUTH_PROVIDER_{}_ALLOW_NEW_USERS=true.",
            provider.id,
            provider.id.to_uppercase()
        )));
    }

    // Create new user
    let user_id = uuid::Uuid::new_v4().to_string();
    let role = "member"; // Default role

    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, avatar_url, role, created_at, last_login)
        VALUES (?, ?, ?, ?, ?, ?, ?, datetime('now'), datetime('now'))
        "#,
    )
    .bind(&user_id)
    .bind(&provider.id)
    .bind(&user_info.provider_id)
    .bind(&user_info.email)
    .bind(&user_info.name)
    .bind(&user_info.avatar_url)
    .bind(role)
    .execute(&state.db)
    .await?;

    Ok(user_id)
}
