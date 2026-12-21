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
    extract::{ConnectInfo, OriginalUri, Request, State},
    http::header::AUTHORIZATION,
    middleware::Next,
    response::Response,
};
use sha2::{Digest, Sha256};
use sqlx::FromRow;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::{error::Error, AppState};

/// Outcome of inspecting a request for an API token.
enum ExtractedToken {
    /// No Authorization header and no `token=` query parameter were present.
    Missing,
    /// An Authorization header (or empty `token=` parameter) was present but malformed.
    MalformedHeader,
    /// A raw token string was extracted and should be validated.
    Present(String),
}

/// Extract token from Authorization header or query string.
///
/// Priority:
/// 1. Authorization: Bearer {token} header (non-empty)
/// 2. ?token={token} query parameter (fallback when Authorization is absent or non-Bearer,
///    e.g. basic-auth reverse proxies or Claude custom connectors)
fn extract_token_from_request(req: &Request<Body>) -> ExtractedToken {
    let mut saw_malformed_header = false;

    // Try Authorization: Bearer <non-empty> header first.
    if let Some(auth_header) = req.headers().get(AUTHORIZATION) {
        match auth_header.to_str() {
            Ok(auth_str) => {
                if let Some(token) = auth_str.strip_prefix("Bearer ") {
                    if !token.is_empty() {
                        return ExtractedToken::Present(token.to_string());
                    }
                }
                saw_malformed_header = true;
            }
            Err(_) => saw_malformed_header = true,
        }
    }

    // Fall back to query parameter when no usable Bearer header was present.
    if let Some(query) = req.uri().query() {
        for part in query.split('&') {
            if let Some(token) = part.strip_prefix("token=") {
                if token.is_empty() {
                    return ExtractedToken::MalformedHeader;
                }
                // URL decode the token
                if let Ok(decoded) = urlencoding::decode(token) {
                    return ExtractedToken::Present(decoded.into_owned());
                }
                return ExtractedToken::Present(token.to_string());
            }
        }
    }

    if saw_malformed_header {
        ExtractedToken::MalformedHeader
    } else {
        ExtractedToken::Missing
    }
}

/// Return the peer IP from the TCP socket (`ConnectInfo<SocketAddr>`), if present.
///
/// Never reads `X-Forwarded-For` or `X-Real-IP`: without a configured trusted
/// proxy those headers are attacker-controlled.
pub(crate) fn extract_socket_ip(req: &Request<Body>) -> Option<IpAddr> {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip())
}

/// Return the request path without any query string, preferring `OriginalUri`
/// so nested routers (like `/projects`) log the full route rather than `/`.
pub(crate) fn extract_route_path(req: &Request<Body>) -> String {
    req.extensions()
        .get::<OriginalUri>()
        .map(|u| u.0.path())
        .unwrap_or_else(|| req.uri().path())
        .to_string()
}

/// Reason an API token was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RejectionReason {
    Malformed,
    Unknown,
    Revoked,
    Expired,
}

impl RejectionReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::Unknown => "unknown",
            Self::Revoked => "revoked",
            Self::Expired => "expired",
        }
    }

    /// True when the rejection matched a real token row's hash in the database.
    fn is_known_token(self) -> bool {
        matches!(self, Self::Revoked | Self::Expired)
    }
}

struct TokenRejection {
    reason: RejectionReason,
    token_id: Option<String>,
    token_prefix: String,
    error: Error,
}

const REJECTION_LOG_WINDOW: Duration = Duration::from_secs(60);
const REJECTION_LOG_MAX_PER_PREFIX: u64 = 3;
const REJECTION_LOG_MAX_NEW_UNKNOWN_PREFIXES: usize = 32;
const REJECTION_LOG_MAX_TRACKED_KEYS: usize = 512;
const REJECTION_LOG_OVERFLOW_KEY: &str = "_overflow";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogDecision {
    Emit { suppressed: u64, overflowed: bool },
    Suppress,
}

struct BucketState {
    window_start: Instant,
    emitted: u64,
    suppressed: u64,
    known_token: bool,
}

/// Bounded per-token-prefix rate limiter for rejected-token warn logs.
///
/// Limits each token prefix to `max_per_prefix` warn lines per window and caps
/// both the number of distinct new unknown prefixes logged per window and the
/// total map size so neither a tight retry loop nor a flood of random junk
/// prefixes can flood logs or grow memory without bound. Known tokens (revoked
/// or expired rows whose hash matched) always get their own slot so junk floods
/// cannot silence real token failures.
struct RejectionLogLimiter {
    window: Duration,
    max_per_prefix: u64,
    max_new_unknown_prefixes: usize,
    max_tracked_keys: usize,
    new_unknown_window_start: Option<Instant>,
    new_unknown_prefixes_in_window: usize,
    buckets: HashMap<String, BucketState>,
}

impl RejectionLogLimiter {
    fn new(
        window: Duration,
        max_per_prefix: u64,
        max_new_unknown_prefixes: usize,
        max_tracked_keys: usize,
    ) -> Self {
        Self {
            window,
            max_per_prefix,
            max_new_unknown_prefixes,
            max_tracked_keys,
            new_unknown_window_start: None,
            new_unknown_prefixes_in_window: 0,
            buckets: HashMap::new(),
        }
    }

    fn check_at(&mut self, prefix_key: &str, known_token: bool, now: Instant) -> LogDecision {
        // Reset the per-window cap on newly seen unknown prefixes when the window rolls over.
        if self
            .new_unknown_window_start
            .is_none_or(|start| now.saturating_duration_since(start) >= self.window)
        {
            self.new_unknown_window_start = Some(now);
            self.new_unknown_prefixes_in_window = 0;
        }

        // Existing bucket for this prefix?
        if let Some(bucket) = self.buckets.get_mut(prefix_key) {
            if known_token {
                bucket.known_token = true;
            }
            return Self::update_bucket(bucket, self.window, self.max_per_prefix, now, false);
        }

        // Sweep expired buckets before considering capacity limits.
        if self.buckets.len() >= self.max_tracked_keys {
            self.buckets
                .retain(|_, b| now.saturating_duration_since(b.window_start) < self.window);
        }

        // For unknown/malformed prefixes, enforce the distinct-prefix flood cap and map bound.
        if !known_token {
            if self.new_unknown_prefixes_in_window >= self.max_new_unknown_prefixes
                || self.buckets.len() >= self.max_tracked_keys
            {
                let overflow = self
                    .buckets
                    .entry(REJECTION_LOG_OVERFLOW_KEY.to_string())
                    .or_insert(BucketState {
                        window_start: now,
                        emitted: 0,
                        suppressed: 0,
                        known_token: false,
                    });
                return Self::update_bucket(overflow, self.window, 1, now, true);
            }
            self.new_unknown_prefixes_in_window += 1;
        } else if self.buckets.len() >= self.max_tracked_keys {
            // Known token (revoked/expired) when full: evict the oldest unknown bucket if any.
            if let Some(evict_key) = self
                .buckets
                .iter()
                .filter(|(k, b)| !b.known_token && k.as_str() != REJECTION_LOG_OVERFLOW_KEY)
                .min_by_key(|(_, b)| b.window_start)
                .map(|(k, _)| k.clone())
            {
                self.buckets.remove(&evict_key);
            }
        }

        self.buckets.insert(
            prefix_key.to_string(),
            BucketState {
                window_start: now,
                emitted: 1,
                suppressed: 0,
                known_token,
            },
        );
        LogDecision::Emit {
            suppressed: 0,
            overflowed: false,
        }
    }

    fn update_bucket(
        bucket: &mut BucketState,
        window: Duration,
        limit: u64,
        now: Instant,
        overflowed: bool,
    ) -> LogDecision {
        if now.saturating_duration_since(bucket.window_start) >= window {
            let suppressed = bucket.suppressed;
            bucket.window_start = now;
            bucket.emitted = 1;
            bucket.suppressed = 0;
            return LogDecision::Emit {
                suppressed,
                overflowed,
            };
        }

        if bucket.emitted < limit {
            bucket.emitted += 1;
            LogDecision::Emit {
                suppressed: 0,
                overflowed,
            }
        } else {
            bucket.suppressed += 1;
            LogDecision::Suppress
        }
    }
}

fn global_rejection_limiter() -> &'static Mutex<RejectionLogLimiter> {
    static LIMITER: OnceLock<Mutex<RejectionLogLimiter>> = OnceLock::new();
    LIMITER.get_or_init(|| {
        Mutex::new(RejectionLogLimiter::new(
            REJECTION_LOG_WINDOW,
            REJECTION_LOG_MAX_PER_PREFIX,
            REJECTION_LOG_MAX_NEW_UNKNOWN_PREFIXES,
            REJECTION_LOG_MAX_TRACKED_KEYS,
        ))
    })
}

/// Sanitize a candidate 8-char `fold_` prefix so only safe ASCII identifier
/// characters reach the log. Returns `"malformed"` if it contains anything else.
fn safe_log_prefix(prefix: &str) -> String {
    if prefix.len() == 8
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        prefix.to_string()
    } else {
        "malformed".to_string()
    }
}

/// Emit a rate-limited `warn!` log line for a rejected API token.
///
/// Logs only safe metadata: reason, token ID (for known revoked/expired rows)
/// or 8-char `fold_` prefix (never the secret or an arbitrary malformed string),
/// request path without query string, and socket peer IP when available.
pub(crate) fn log_rejected_token(
    reason: RejectionReason,
    token_id: Option<&str>,
    token_prefix: &str,
    route: &str,
    client_ip: Option<IpAddr>,
) {
    let limiter = global_rejection_limiter();
    let decision = {
        let mut guard = limiter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.check_at(token_prefix, reason.is_known_token(), Instant::now())
    };
    emit_rejection_warn(decision, reason, token_id, token_prefix, route, client_ip);
}

fn emit_rejection_warn(
    decision: LogDecision,
    reason: RejectionReason,
    token_id: Option<&str>,
    token_prefix: &str,
    route: &str,
    client_ip: Option<IpAddr>,
) {
    let LogDecision::Emit {
        suppressed,
        overflowed,
    } = decision
    else {
        return;
    };

    let logged_prefix = if overflowed { "other" } else { token_prefix };
    match (client_ip, token_id) {
        (Some(ip), Some(id)) => tracing::warn!(
            reason = reason.as_str(),
            token_id = %id,
            token_prefix = %logged_prefix,
            route = %route,
            client_ip = %ip,
            suppressed,
            rate_limited_prefixes = overflowed,
            "API token rejected"
        ),
        (Some(ip), None) => tracing::warn!(
            reason = reason.as_str(),
            token_prefix = %logged_prefix,
            route = %route,
            client_ip = %ip,
            suppressed,
            rate_limited_prefixes = overflowed,
            "API token rejected"
        ),
        (None, Some(id)) => tracing::warn!(
            reason = reason.as_str(),
            token_id = %id,
            token_prefix = %logged_prefix,
            route = %route,
            suppressed,
            rate_limited_prefixes = overflowed,
            "API token rejected"
        ),
        (None, None) => tracing::warn!(
            reason = reason.as_str(),
            token_prefix = %logged_prefix,
            route = %route,
            suppressed,
            rate_limited_prefixes = overflowed,
            "API token rejected"
        ),
    }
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
    let route = extract_route_path(&req);
    let client_ip = extract_socket_ip(&req);

    // Extract token from Authorization header or query string
    let token = match extract_token_from_request(&req) {
        ExtractedToken::Present(token) => token,
        ExtractedToken::Missing => return Err(Error::Unauthenticated),
        ExtractedToken::MalformedHeader => {
            log_rejected_token(
                RejectionReason::Malformed,
                None,
                "malformed",
                &route,
                client_ip,
            );
            return Err(Error::Unauthenticated);
        }
    };

    // Validate token and get context (logging a rate-limited warn on rejection)
    let auth_context = validate_token_with_logging(&state, &token, &route, client_ip).await?;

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

/// Validate a token string and emit a rate-limited warn log if rejected.
pub(crate) async fn validate_token_with_logging(
    state: &AppState,
    token: &str,
    route: &str,
    client_ip: Option<IpAddr>,
) -> Result<AuthContext, Error> {
    match validate_token_detailed(state, token).await? {
        Ok(ctx) => Ok(ctx),
        Err(rejection) => {
            log_rejected_token(
                rejection.reason,
                rejection.token_id.as_deref(),
                &rejection.token_prefix,
                route,
                client_ip,
            );
            Err(rejection.error)
        }
    }
}

/// Validate a token string and return the auth context.
///
/// Public so other modules (e.g. the connect endpoint) can validate tokens
/// outside of the middleware layer.
pub async fn validate_token(state: &AppState, token: &str) -> Result<AuthContext, Error> {
    match validate_token_detailed(state, token).await? {
        Ok(ctx) => Ok(ctx),
        Err(rejection) => Err(rejection.error),
    }
}

async fn validate_token_detailed(
    state: &AppState,
    token: &str,
) -> Result<Result<AuthContext, TokenRejection>, Error> {
    // Token format: fold_{prefix}_{secret}
    // Prefix is first 8 chars after "fold_", used for lookup
    // Full token is hashed and compared

    // Basic format validation
    if !token.starts_with("fold_") {
        return Ok(Err(TokenRejection {
            reason: RejectionReason::Malformed,
            token_id: None,
            token_prefix: "malformed".to_string(),
            error: Error::InvalidToken,
        }));
    }

    let token_body = &token[5..]; // Skip "fold_"
    if token_body.len() < 9 {
        // At least 8 char prefix + 1 char separator/secret
        return Ok(Err(TokenRejection {
            reason: RejectionReason::Malformed,
            token_id: None,
            token_prefix: "malformed".to_string(),
            error: Error::InvalidToken,
        }));
    }

    // get() rather than indexing: a non-ASCII token could put byte 8 inside
    // a multi-byte character, and slicing would panic on attacker input.
    let Some(prefix) = token_body.get(..8) else {
        return Ok(Err(TokenRejection {
            reason: RejectionReason::Malformed,
            token_id: None,
            token_prefix: "malformed".to_string(),
            error: Error::InvalidToken,
        }));
    };
    let log_prefix = safe_log_prefix(prefix);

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

    let Some(token_row) = token_row else {
        return Ok(Err(TokenRejection {
            reason: RejectionReason::Unknown,
            token_id: None,
            token_prefix: log_prefix,
            error: Error::InvalidToken,
        }));
    };

    // Verify hash (timing-safe comparison)
    if !constant_time_eq(&token_hash, &token_row.token_hash) {
        return Ok(Err(TokenRejection {
            reason: RejectionReason::Unknown,
            token_id: None,
            token_prefix: safe_log_prefix(&token_row.token_prefix),
            error: Error::InvalidToken,
        }));
    }

    // Check if revoked
    if token_row.revoked_at.is_some() {
        return Ok(Err(TokenRejection {
            reason: RejectionReason::Revoked,
            token_id: Some(token_row.id),
            token_prefix: safe_log_prefix(&token_row.token_prefix),
            error: Error::InvalidToken,
        }));
    }

    // Check if expired
    if let Some(expires_at) = token_row.expires_at {
        if expires_at < chrono::Utc::now() {
            return Ok(Err(TokenRejection {
                reason: RejectionReason::Expired,
                token_id: Some(token_row.id),
                token_prefix: safe_log_prefix(&token_row.token_prefix),
                error: Error::TokenExpired,
            }));
        }
    }

    // Look up user to get role
    let user = match crate::db::get_user(&state.db, &token_row.user_id).await {
        Ok(user) => user,
        Err(err @ Error::NotFound(_)) => {
            return Ok(Err(TokenRejection {
                reason: RejectionReason::Unknown,
                token_id: Some(token_row.id),
                token_prefix: safe_log_prefix(&token_row.token_prefix),
                error: err,
            }));
        }
        Err(err) => return Err(err),
    };

    Ok(Ok(AuthContext {
        token_id: token_row.id,
        user_id: token_row.user_id,
        is_admin: user.is_admin(),
        project_ids: parse_project_ids(token_row.project_ids.as_deref()),
        raw_token: token.to_string(),
    }))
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

    #[test]
    fn rejection_limiter_rate_limits_per_prefix_and_reports_suppressed_on_rollover() {
        let mut limiter = RejectionLogLimiter::new(Duration::from_secs(60), 3, 32, 64);
        let t0 = Instant::now();

        for _ in 0..3 {
            assert_eq!(
                limiter.check_at("pfx00001", false, t0),
                LogDecision::Emit {
                    suppressed: 0,
                    overflowed: false
                }
            );
        }
        // 4th..10th in same window are suppressed.
        for _ in 0..7 {
            assert_eq!(
                limiter.check_at("pfx00001", false, t0),
                LogDecision::Suppress
            );
        }
        // A different prefix still gets its own budget.
        assert_eq!(
            limiter.check_at("pfx00002", false, t0),
            LogDecision::Emit {
                suppressed: 0,
                overflowed: false
            }
        );

        // After the window elapses, next rejection emits with the suppressed count.
        let t1 = t0 + Duration::from_secs(61);
        assert_eq!(
            limiter.check_at("pfx00001", false, t1),
            LogDecision::Emit {
                suppressed: 7,
                overflowed: false
            }
        );
    }

    #[test]
    fn rejection_limiter_caps_random_prefix_flood_without_silencing_known_tokens() {
        let mut limiter = RejectionLogLimiter::new(Duration::from_secs(60), 3, 4, 8);
        let t0 = Instant::now();

        // First 4 distinct unknown prefixes emit individually.
        for i in 0..4 {
            let pfx = format!("junk{i:04}");
            assert_eq!(
                limiter.check_at(&pfx, false, t0),
                LogDecision::Emit {
                    suppressed: 0,
                    overflowed: false
                }
            );
        }

        // 5th distinct unknown prefix trips the overflow summary bucket (emits once).
        assert_eq!(
            limiter.check_at("junk0004", false, t0),
            LogDecision::Emit {
                suppressed: 0,
                overflowed: true
            }
        );
        // Subsequent distinct junk prefixes in the same window are suppressed.
        for i in 5..50 {
            let pfx = format!("junk{i:04}");
            assert_eq!(limiter.check_at(&pfx, false, t0), LogDecision::Suppress);
        }
        assert!(limiter.buckets.len() <= 8);

        // A known revoked/expired token still emits in its own slot despite the flood.
        assert_eq!(
            limiter.check_at("real0001", true, t0),
            LogDecision::Emit {
                suppressed: 0,
                overflowed: false
            }
        );
    }

    #[test]
    fn safe_log_prefix_rejects_control_chars_and_short_strings() {
        assert_eq!(safe_log_prefix("abCD12_-"), "abCD12_-");
        assert_eq!(safe_log_prefix("short"), "malformed");
        assert_eq!(safe_log_prefix("bad\nline"), "malformed");
        assert_eq!(safe_log_prefix("bad char"), "malformed");
    }
}
