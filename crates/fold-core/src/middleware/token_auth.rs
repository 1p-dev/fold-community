//! API token authentication middleware.
//!
//! Validates Bearer tokens for programmatic API access. Supports both:
//! - `Authorization: Bearer {token}` headers (recommended)
//! - `?token={token}` query string parameters (for Claude custom connectors and other clients with header limitations)
//! Used by MCP clients, CLI tools, webhooks, and other automated integrations.
//!
//! Token format: `fold_{prefix}_{random}` where:
//! - `fold_` is a fixed prefix for identification
//! - `{prefix}` is 8 chars used for database lookup (stored as `token_prefix`)
//! - `{random}` is the remaining secret (hashed and stored as `token_hash`)
//!
//! # Security Model
//!
//! - Tokens are looked up by prefix (fast index lookup)
//! - Full token is verified against stored hash (timing-safe comparison)
//! - Each token can be scoped to specific projects
//! - Tokens can be revoked or expired
//! - Query string tokens are URL-decoded before validation

use axum::{
    body::Body,
    extract::{Request, State},
    http::header::AUTHORIZATION,
    middleware::Next,
    response::Response,
};
use sha2::{Digest, Sha256};
use sqlx::FromRow;

use crate::{error::Error, AppState};

/// Extract token from Authorization header or query string.
///
/// Priority:
/// 1. Authorization: Bearer {token} header
/// 2. ?token={token} query parameter
fn extract_token_from_request(req: &Request<Body>) -> Option<String> {
    // Try Authorization header first
    if let Some(auth_header) = req.headers().get(AUTHORIZATION) {
        if let Ok(auth_str) = auth_header.to_str() {
            if let Some(token) = auth_str.strip_prefix("Bearer ") {
                return Some(token.to_string());
            }
        }
    }

    // Fall back to query parameter
    if let Some(query) = req.uri().query() {
        for part in query.split('&') {
            if let Some(token) = part.strip_prefix("token=") {
                // URL decode the token
                if let Ok(decoded) = urlencoding::decode(token) {
                    return Some(decoded.into_owned());
                }
                return Some(token.to_string());
            }
        }
    }

    None
}

/// Authentication context injected into request extensions after successful token validation.
#[derive(Clone, Debug)]
pub struct AuthContext {
    /// Unique identifier for the token (for audit logging)
    pub token_id: String,
    /// User ID that owns this token
    pub user_id: String,
    /// Whether the user has admin role
    pub is_admin: bool,
    /// Project IDs this token is restricted to. `None` is unrestricted.
    /// `Some([])` is retained as a deny-all scope for malformed stored data.
    pub project_ids: Option<Vec<String>>,
    /// The raw API token used for this request (for generating connect URLs etc.)
    pub raw_token: String,
}

impl AuthContext {
    /// Whether this token has an explicit project restriction.
    pub fn is_project_scoped(&self) -> bool {
        self.project_ids.is_some()
    }

    /// Whether this token permits access to the canonical project ID.
    ///
    /// This is only the token half of the authorisation decision. Callers must
    /// also enforce the owning user's current project permissions.
    pub fn allows_project(&self, project_id: &str) -> bool {
        self.project_ids
            .as_ref()
            .is_none_or(|ids| ids.iter().any(|id| id == project_id))
    }
}

/// Database row for API tokens.
#[derive(Debug, FromRow)]
struct ApiTokenRow {
    id: String,
    user_id: String,
    token_prefix: String,
    token_hash: String,
    project_ids: Option<String>, // JSON array or comma-separated
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
    revoked_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Middleware that requires a valid API token.
///
/// Extracts Bearer token from either Authorization header or query string parameter,
/// validates it against the database, and injects `AuthContext` into request extensions.
///
/// Token extraction priority:
/// 1. `Authorization: Bearer {token}` header (recommended)
/// 2. `?token={token}` query parameter (for clients with header limitations like Claude custom connectors)
///
/// # Errors
///
/// Returns 401 Unauthorized if:
/// - No Authorization header or token query parameter present
/// - Authorization header is not a Bearer token
/// - Token prefix not found in database
/// - Token hash doesn't match
/// - Token is expired or revoked
///
/// # Example
///
/// ```rust,ignore
/// use axum::{Router, middleware};
/// use fold::middleware::require_token;
///
/// let app = Router::new()
///     .route("/api/memories", post(create_memory))
///     .layer(middleware::from_fn_with_state(state.clone(), require_token));
/// ```
///
/// # Usage Examples
///
/// With Authorization header:
/// ```text
/// GET /mcp HTTP/1.1
/// Authorization: Bearer fold_abcd1234_secretpart
/// ```
///
/// With query string (e.g., for Claude custom connectors):
/// ```text
/// GET /mcp?token=fold_abcd1234_secretpart HTTP/1.1
/// ```
pub async fn require_token(
    State(state): State<AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Result<Response, Error> {
    // Extract token from Authorization header or query string
    let token = extract_token_from_request(&req).ok_or(Error::Unauthenticated)?;

    // Validate token and get context
    let auth_context = validate_token(&state, &token).await?;

    // Update last_used in the background; drop if the write gate is busy so
    // concurrent searches never occupy extra SQLite pool connections.
    if let Some(permit) = state.embeddings.background_write_gate().try_acquire_owned() {
        let db = state.db.clone();
        let token_id = auth_context.token_id.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = crate::db::update_api_token_last_used(&db, &token_id).await {
                tracing::warn!(%error, token_id = %token_id, "Failed to update api_token last_used");
            }
        });
    }

    // Inject AuthContext into request extensions
    req.extensions_mut().insert(auth_context);

    Ok(next.run(req).await)
}

/// Validate a token string and return the auth context.
///
/// Public so other modules (e.g. the connect endpoint) can validate tokens
/// outside of the middleware layer.
pub async fn validate_token(state: &AppState, token: &str) -> Result<AuthContext, Error> {
    // Token format: fold_{prefix}_{secret}
    // Prefix is first 8 chars after "fold_", used for lookup
    // Full token is hashed and compared

    // Basic format validation
    if !token.starts_with("fold_") {
        return Err(Error::InvalidToken);
    }

    let token_body = &token[5..]; // Skip "fold_"
    if token_body.len() < 9 {
        // At least 8 char prefix + 1 char separator/secret
        return Err(Error::InvalidToken);
    }

    // get() rather than indexing: a non-ASCII token could put byte 8 inside
    // a multi-byte character, and slicing would panic on attacker input.
    let Some(prefix) = token_body.get(..8) else {
        return Err(Error::InvalidToken);
    };

    // Hash the full token for comparison
    let token_hash = hash_token(token);

    // Look up token by prefix
    let token_row: Option<ApiTokenRow> = sqlx::query_as(
        r#"
        SELECT id, user_id, token_prefix, token_hash, project_ids, expires_at, revoked_at
        FROM api_tokens
        WHERE token_prefix = ?
        "#,
    )
    .bind(prefix)
    .fetch_optional(&state.db)
    .await?;

    let token_row = token_row.ok_or(Error::InvalidToken)?;

    // Verify hash (timing-safe comparison)
    if !constant_time_eq(&token_hash, &token_row.token_hash) {
        return Err(Error::InvalidToken);
    }

    // Check if revoked
    if token_row.revoked_at.is_some() {
        return Err(Error::InvalidToken);
    }

    // Check if expired
    if let Some(expires_at) = token_row.expires_at {
        if expires_at < chrono::Utc::now() {
            return Err(Error::TokenExpired);
        }
    }

    // Look up user to get role
    let user = crate::db::get_user(&state.db, &token_row.user_id).await?;

    Ok(AuthContext {
        token_id: token_row.id,
        user_id: token_row.user_id,
        is_admin: user.is_admin(),
        project_ids: parse_project_ids(token_row.project_ids.as_deref()),
        raw_token: token.to_string(),
    })
}

/// Hash a token using SHA-256.
fn hash_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hex::encode(hasher.finalize())
}

/// Constant-time string comparison to prevent timing attacks.
fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }

    let mut result = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        result |= x ^ y;
    }
    result == 0
}

/// Parse project IDs from the stored JSON or legacy comma-separated format.
///
/// The canonical empty JSON array means unrestricted for compatibility with
/// existing tokens. Missing or malformed data is a deny-all scope, so corrupt
/// rows cannot accidentally broaden a token's authority.
fn parse_project_ids(raw: Option<&str>) -> Option<Vec<String>> {
    let Some(raw) = raw else {
        return Some(Vec::new());
    };
    let trimmed = raw.trim();

    if trimmed.starts_with('[') {
        return match serde_json::from_str::<Vec<String>>(trimmed) {
            Ok(ids) if ids.is_empty() => None,
            Ok(ids) if ids.iter().all(|id| !id.trim().is_empty()) => Some(ids),
            _ => Some(Vec::new()),
        };
    }

    if trimmed.is_empty() {
        return Some(Vec::new());
    }

    let ids: Vec<String> = trimmed
        .split(',')
        .map(str::trim)
        .map(str::to_owned)
        .collect();
    if ids.iter().any(String::is_empty) {
        Some(Vec::new())
    } else {
        Some(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hash_token() {
        let token = "fold_abc12345_secretpart";
        let hash = hash_token(token);

        // Hash should be consistent
        assert_eq!(hash, hash_token(token));

        // Hash should be 64 hex chars (256 bits)
        assert_eq!(hash.len(), 64);

        // Different tokens should have different hashes
        assert_ne!(hash, hash_token("fold_abc12345_different"));
    }

    #[test]
    fn test_constant_time_eq() {
        assert!(constant_time_eq("hello", "hello"));
        assert!(!constant_time_eq("hello", "world"));
        assert!(!constant_time_eq("hello", "hello!"));
        assert!(!constant_time_eq("", "a"));
        assert!(constant_time_eq("", ""));
    }

    #[test]
    fn test_parse_project_ids_json() {
        let ids = parse_project_ids(Some(r#"["proj1", "proj2", "proj3"]"#));
        assert_eq!(
            ids,
            Some(vec!["proj1".into(), "proj2".into(), "proj3".into()])
        );
    }

    #[test]
    fn test_parse_project_ids_csv() {
        let ids = parse_project_ids(Some("proj1, proj2, proj3"));
        assert_eq!(
            ids,
            Some(vec!["proj1".into(), "proj2".into(), "proj3".into()])
        );
    }

    #[test]
    fn test_parse_project_ids_empty() {
        assert_eq!(parse_project_ids(Some("[]")), None);
    }

    #[test]
    fn malformed_project_scope_fails_closed() {
        assert_eq!(parse_project_ids(None), Some(vec![]));
        assert_eq!(parse_project_ids(Some("")), Some(vec![]));
        assert_eq!(parse_project_ids(Some(",")), Some(vec![]));
        assert_eq!(parse_project_ids(Some("[not-json")), Some(vec![]));
        assert_eq!(parse_project_ids(Some(r#"[""]"#)), Some(vec![]));
    }

    #[test]
    fn auth_context_allows_every_project_when_unscoped() {
        let auth = AuthContext {
            token_id: "token".into(),
            user_id: "user".into(),
            is_admin: false,
            project_ids: None,
            raw_token: "secret".into(),
        };

        assert!(!auth.is_project_scoped());
        assert!(auth.allows_project("project-a"));
        assert!(auth.allows_project("project-b"));
    }

    #[test]
    fn auth_context_only_allows_projects_in_its_scope() {
        let auth = AuthContext {
            token_id: "token".into(),
            user_id: "user".into(),
            is_admin: true,
            project_ids: Some(vec!["project-a".into()]),
            raw_token: "secret".into(),
        };

        assert!(auth.is_project_scoped());
        assert!(auth.allows_project("project-a"));
        assert!(!auth.allows_project("project-b"));
    }
}
