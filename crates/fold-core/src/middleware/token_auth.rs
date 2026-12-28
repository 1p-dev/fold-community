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
//! - A token can be read-only, which refuses every request that could change something
//! - Tokens can be revoked or expired
//! - Query string tokens are URL-decoded before validation

use axum::{
    body::Body,
    extract::{ConnectInfo, OriginalUri, Request, State},
    http::{header::AUTHORIZATION, Method},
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
    PublicKey,
}

impl RejectionReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::Unknown => "unknown",
            Self::Revoked => "revoked",
            Self::Expired => "expired",
            Self::PublicKey => "public_key",
        }
    }

    /// True when the rejection matched a real token row's hash in the database
    /// or a known-public blocklisted key.
    fn is_known_token(self) -> bool {
        matches!(self, Self::Revoked | Self::Expired | Self::PublicKey)
    }
}

/// Caller-facing message returned (HTTP 401) when a known-public API or
/// bootstrap key is presented. Never repeats the key value.
pub(crate) const KNOWN_PUBLIC_TOKEN_REFUSAL_MESSAGE: &str =
    "This API key is publicly known from an older documentation example and is refused. Generate a new key and replace it following docs/deployment.md (\"Manual Token Creation\") or skills/fold-users-keys/SKILL.md (\"Rotation playbook\").";

/// SHA-256 hex digests of keys known to have been published in older
/// documentation. Only the hashes live here; raw key values never appear in
/// code, tests, logs, or responses.
const KNOWN_PUBLIC_TOKEN_HASHES: &[&str] = &[
    // Sample admin token previously shown in docs/deployment.md.
    "84db8b22b9b740b8b0fd0577199ff5779dacedd28658fff0d96d5c26c5c914db",
    #[cfg(test)]
    TEST_ONLY_KNOWN_PUBLIC_TOKEN_HASH,
];

/// Test-only synthetic token hash compiled exclusively into unit tests.
#[cfg(test)]
const TEST_ONLY_KNOWN_PUBLIC_TOKEN_HASH: &str =
    "24d63dee4d6611841a1500a8cb8b6ca01e88df262d1e61b47ea6261a7ba2c57e";

/// Return `true` when `token_hash` (hex-encoded SHA-256) matches a known
/// publicly disclosed key. Compares every entry in constant time.
pub(crate) fn is_known_public_token_hash(token_hash: &str) -> bool {
    let normalized = token_hash.to_ascii_lowercase();
    let mut matched = false;
    for known_hash in KNOWN_PUBLIC_TOKEN_HASHES {
        if constant_time_eq(&normalized, known_hash) {
            matched = true;
        }
    }
    matched
}

/// Return `true` when `token` (either verbatim or after trimming leading or
/// trailing whitespace and surrounding `"` / `'` quote marks) hashes to a known
/// publicly disclosed key.
///
/// Used only for refusal checks so stray whitespace or literal quotes in
/// `ADMIN_API_KEY`, `ADMIN_BOOTSTRAP_TOKEN`, or a URL-decoded `?token=` cannot
/// bypass the blocklist.
pub(crate) fn is_known_public_token(token: &str) -> bool {
    let raw_matched = is_known_public_token_hash(&hash_token(token));
    let trimmed = crate::config::trim_setting_wrappers(token);
    let trimmed_matched = trimmed != token && is_known_public_token_hash(&hash_token(trimmed));
    raw_matched || trimmed_matched
}

/// Log a clear startup error if `ADMIN_BOOTSTRAP_TOKEN` is set to a known
/// publicly disclosed key. Returns `true` when the key was refused; Fold
/// continues starting and `POST /auth/bootstrap` refuses that key.
pub(crate) fn warn_if_known_public_bootstrap_token(bootstrap_token: &str) -> bool {
    if is_known_public_token(bootstrap_token) {
        tracing::error!(
            "ADMIN_BOOTSTRAP_TOKEN is a publicly known key from an older documentation example and will not be accepted. Fold will continue starting, and POST /auth/bootstrap will refuse it. Generate a new key and restart following docs/deployment.md (\"Manual Token Creation\") or skills/fold-users-keys/SKILL.md (\"Rotation playbook\")."
        );
        true
    } else {
        false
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
    /// Whether this token can only read, whatever its owner may do.
    pub read_only: bool,
    /// The raw API token used for this request (for periodic re-validation on long-lived streams)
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

    /// Whether this token carries less than its owner's full authority: it is
    /// limited to named projects, read-only, or both.
    ///
    /// Restricted tokens are refused on account, credential, user, group and
    /// provider surfaces, which belong to no project.
    pub fn is_restricted(&self) -> bool {
        self.read_only || self.is_project_scoped()
    }

    /// Refuse a request that could change something when the token is read-only.
    ///
    /// Runs where a token is accepted, before any handler, so a new route that
    /// writes is closed to read-only tokens without having to opt in.
    pub(crate) fn enforce_read_only(&self, method: &Method, path: &str) -> Result<(), Error> {
        if self.read_only && !is_read_request(method, path) {
            return Err(Error::PermissionDenied(
                READ_ONLY_TOKEN_REFUSAL_MESSAGE.into(),
            ));
        }
        Ok(())
    }
}

/// Caller-facing message returned (HTTP 403) when a read-only token is used
/// for something that could change data.
pub(crate) const READ_ONLY_TOKEN_REFUSAL_MESSAGE: &str = "This API token is read-only";

/// Whether a request only reads.
///
/// `GET`, `HEAD` and `OPTIONS` do. The only other requests that count as reads
/// are the searches, which use `POST` to carry a body, and `/mcp`, where each
/// tool call is checked on its own. `path` is the full request path; anything
/// that does not match exactly is treated as a write.
fn is_read_request(method: &Method, path: &str) -> bool {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return true;
    }
    if *method != Method::POST {
        return false;
    }
    let segments: Vec<&str> = path.split('/').skip(1).collect();
    matches!(
        segments.as_slice(),
        ["mcp"]
            | ["mcp", ""]
            | ["projects", _, "search"]
            | ["projects", _, "context"]
            | ["projects", _, "memories", "search"]
    )
}

/// Database row for API tokens.
#[derive(Debug, FromRow)]
struct ApiTokenRow {
    id: String,
    user_id: String,
    token_prefix: String,
    token_hash: String,
    project_ids: Option<String>, // JSON array or comma-separated
    read_only: bool,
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
/// Returns 403 Forbidden if a read-only token is used for a request that could
/// change something.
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
    auth_context.enforce_read_only(req.method(), &route)?;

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

    let allow_raw_provider = crate::api::status::caller_sees_raw_provider_detail(
        auth_context.is_admin,
        Some(&auth_context),
    );

    // Inject AuthContext into request extensions
    req.extensions_mut().insert(auth_context);

    let response = next.run(req).await;
    Ok(crate::error::maybe_restore_raw_provider_error(
        response,
        allow_raw_provider,
    ))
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

    // Check the known-public blocklist (including trimmed whitespace) before
    // format or database checks so a leaked key is refused even when a valid
    // row exists (including rows created with stray whitespace).
    if is_known_public_token(token) {
        return Ok(Err(TokenRejection {
            reason: RejectionReason::PublicKey,
            token_id: None,
            token_prefix: "public_key".to_string(),
            error: Error::PublicTokenRefused(KNOWN_PUBLIC_TOKEN_REFUSAL_MESSAGE.to_string()),
        }));
    }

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
        SELECT id, user_id, token_prefix, token_hash, project_ids, read_only, expires_at, revoked_at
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
        read_only: token_row.read_only,
        raw_token: token.to_string(),
    }))
}

/// Hash a token using SHA-256.
pub(crate) fn hash_token(token: &str) -> String {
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
pub(crate) fn parse_project_ids(raw: Option<&str>) -> Option<Vec<String>> {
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
            read_only: false,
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
            read_only: false,
            raw_token: "secret".into(),
        };

        assert!(auth.is_project_scoped());
        assert!(auth.is_restricted());
        assert!(auth.allows_project("project-a"));
        assert!(!auth.allows_project("project-b"));
    }

    #[test]
    fn only_reads_searches_and_mcp_count_as_read_requests() {
        for path in ["/projects", "/projects/p/webhook", "/auth/me", "/anything"] {
            assert!(is_read_request(&Method::GET, path), "GET {path}");
            assert!(is_read_request(&Method::HEAD, path), "HEAD {path}");
        }
        for path in [
            "/mcp",
            "/mcp/",
            "/projects/p/search",
            "/projects/p/context",
            "/projects/p/memories/search",
        ] {
            assert!(is_read_request(&Method::POST, path), "POST {path}");
            for method in [Method::PUT, Method::PATCH, Method::DELETE] {
                assert!(!is_read_request(&method, path), "{method} {path}");
            }
        }
        for path in [
            "",
            "/",
            "/projects",
            "/projects/search",
            "/projects/p/reindex",
            "/projects/p/memories",
            "/projects/p/memories/flush",
            "/projects/p/search/",
            "/projects/p/search/extra",
            "/projects/p/q/search",
            "/projects/p/memories/search/extra",
            "/projects/p/%73earch",
            "//projects/p/search",
            "/x/mcp",
            "/mcp/other",
            "/auth/tokens",
            "/status/jobs/j/cancel",
        ] {
            assert!(!is_read_request(&Method::POST, path), "POST {path}");
        }
    }

    #[test]
    fn enforce_read_only_leaves_ordinary_tokens_alone() {
        let mut auth = AuthContext {
            token_id: "token".into(),
            user_id: "user".into(),
            is_admin: true,
            project_ids: None,
            read_only: false,
            raw_token: "secret".into(),
        };
        assert!(!auth.is_restricted());
        assert!(auth
            .enforce_read_only(&Method::DELETE, "/projects/p")
            .is_ok());

        auth.read_only = true;
        assert!(auth.is_restricted());
        assert!(!auth.is_project_scoped());
        assert!(auth
            .enforce_read_only(&Method::DELETE, "/projects/p")
            .is_err());
        assert!(auth.enforce_read_only(&Method::GET, "/projects/p").is_ok());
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

    const TEST_ONLY_KNOWN_PUBLIC_SECRET: &str = "test_public_key_only";

    fn test_only_known_public_token() -> String {
        format!("fold_testpub0_{TEST_ONLY_KNOWN_PUBLIC_SECRET}")
    }

    /// Serialise unit tests that share `global_rejection_limiter()` so concurrent
    /// tests cannot interfere with per-bucket rate-limit counts.
    fn rejection_limiter_test_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    #[test]
    fn known_public_token_blocklist_contains_docs_hash_and_matches_case_insensitively() {
        assert!(KNOWN_PUBLIC_TOKEN_HASHES
            .contains(&"84db8b22b9b740b8b0fd0577199ff5779dacedd28658fff0d96d5c26c5c914db"));

        let fake_public = test_only_known_public_token();
        assert_eq!(hash_token(&fake_public), TEST_ONLY_KNOWN_PUBLIC_TOKEN_HASH);
        assert!(is_known_public_token(&fake_public));
        assert!(is_known_public_token_hash(
            &TEST_ONLY_KNOWN_PUBLIC_TOKEN_HASH.to_ascii_uppercase()
        ));
        assert!(!is_known_public_token("fold_other123_some_other_secret"));
        assert!(RejectionReason::PublicKey.is_known_token());
    }

    #[derive(Clone)]
    struct TestLogBuffer(std::sync::Arc<Mutex<Vec<u8>>>);

    struct TestLogWriter(std::sync::Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for TestLogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TestLogBuffer {
        type Writer = TestLogWriter;

        fn make_writer(&'a self) -> Self::Writer {
            TestLogWriter(self.0.clone())
        }
    }

    async fn build_unit_test_state(pool: crate::db::DbPool) -> AppState {
        use crate::config::{AuthConfig, EmbeddingConfig, LlmConfig};
        use crate::services::{
            AuthService, ContentResolverService, EmbeddingService, EventBroadcaster,
            FoldStorageService, GitHubService, GitLabService, GitLocalService, GitService,
            GraphService, IndexGuard, IndexerService, LinkerService, LlmService, MemoryService,
            MetaStorageService, ProjectService, ProviderRegistry, QdrantService,
        };
        use std::sync::Arc;

        let qdrant = Arc::new(
            QdrantService::new_unchecked(&fold_qdrant::QdrantConfig {
                url: "http://localhost:6334".to_string(),
                collection_prefix: "test_".to_string(),
            })
            .expect("qdrant client"),
        );
        let embeddings = Arc::new(
            EmbeddingService::new(
                pool.clone(),
                &EmbeddingConfig {
                    providers: vec![],
                    dimension: 768,
                },
            )
            .await
            .expect("embedding service"),
        );
        let llm = Arc::new(LlmService::from_config(&LlmConfig { providers: vec![] }));
        let github = Arc::new(GitHubService::new());
        let gitlab = Arc::new(GitLabService::new());
        let git_local = Arc::new(GitLocalService::new());
        let meta_storage = Arc::new(MetaStorageService::new(std::path::PathBuf::from(
            "./test_fold",
        )));
        let fold_storage = Arc::new(FoldStorageService::new());
        let content_resolver = Arc::new(ContentResolverService::new(
            pool.clone(),
            meta_storage.clone(),
        ));
        let memory = MemoryService::new(
            pool.clone(),
            qdrant.clone(),
            embeddings.clone(),
            llm.clone(),
            fold_storage.clone(),
        );
        let project = ProjectService::new(pool.clone(), qdrant.clone(), embeddings.clone());
        let git_service = Arc::new(GitService::new(
            pool.clone(),
            memory.clone(),
            fold_storage.clone(),
            qdrant.clone(),
            embeddings.clone(),
        ));
        let indexer = IndexerService::new(memory.clone(), llm.clone());
        let graph = GraphService::new(pool.clone());
        let linker = LinkerService::new(
            pool.clone(),
            memory.clone(),
            llm.clone(),
            qdrant.clone(),
            embeddings.clone(),
        );
        let auth = AuthService::new(
            pool.clone(),
            AuthConfig {
                providers: HashMap::new(),
                bootstrap_token: None,
                admin_api_key: None,
            },
        );
        let providers = Arc::new(ProviderRegistry::with_defaults());
        let index_guard = IndexGuard::new(llm.clone(), embeddings.clone());

        AppState {
            db: pool,
            qdrant,
            embeddings,
            llm,
            github,
            gitlab,
            git_local,
            git_service,
            providers,
            memory,
            project,
            indexer,
            graph,
            linker: Arc::new(linker),
            auth,
            content_resolver,
            fold_storage,
            events: Arc::new(EventBroadcaster::new()),
            index_guard,
        }
    }

    #[tokio::test]
    async fn known_public_token_refused_at_boot_across_all_routes_and_recovers_with_new_key() {
        use axum::http::{Method, StatusCode};
        use axum::Router;
        use tower::ServiceExt;
        use tracing::instrument::WithSubscriber;

        let _limiter_guard = rejection_limiter_test_lock().lock().await;

        let log_buf = std::sync::Arc::new(Mutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(TestLogBuffer(log_buf.clone()))
            .finish();

        async {
            let pool = crate::db::init_pool(":memory:").await.unwrap();
            crate::db::migrate(&pool).await.unwrap();

            let fake_public = test_only_known_public_token();

            // 1. At boot as ADMIN_API_KEY: refused, no user/token rows made, returns Ok so Fold still starts.
            crate::db::ensure_admin_api_key(&pool, &fake_public)
                .await
                .expect("known-public ADMIN_API_KEY must not prevent server startup");

            let user_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
                .fetch_one(&pool)
                .await
                .unwrap();
            let token_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM api_tokens")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(user_count.0, 0, "no admin user row may be created");
            assert_eq!(token_count.0, 0, "no api_tokens row may be created");

            let boot_log = String::from_utf8_lossy(&log_buf.lock().unwrap()).into_owned();
            assert!(boot_log.contains("ADMIN_API_KEY"), "{boot_log}");
            assert!(boot_log.contains("publicly known"), "{boot_log}");
            assert!(boot_log.contains("Manual Token Creation"), "{boot_log}");
            assert!(boot_log.contains("Rotation playbook"), "{boot_log}");
            assert!(
                !boot_log.contains(TEST_ONLY_KNOWN_PUBLIC_SECRET),
                "boot log must never repeat the key: {boot_log}"
            );

            // 2. At boot as ADMIN_BOOTSTRAP_TOKEN: clearly logged, server still starts.
            log_buf.lock().unwrap().clear();
            assert!(warn_if_known_public_bootstrap_token(&fake_public));
            assert!(!warn_if_known_public_bootstrap_token(
                "fold_goodboot_SomeFreshBootstrapSecret"
            ));
            let bootstrap_boot_log =
                String::from_utf8_lossy(&log_buf.lock().unwrap()).into_owned();
            assert!(
                bootstrap_boot_log.contains("ADMIN_BOOTSTRAP_TOKEN"),
                "{bootstrap_boot_log}"
            );
            assert!(
                bootstrap_boot_log.contains("publicly known"),
                "{bootstrap_boot_log}"
            );
            assert!(
                bootstrap_boot_log.contains("Rotation playbook"),
                "{bootstrap_boot_log}"
            );
            assert!(
                !bootstrap_boot_log.contains(TEST_ONLY_KNOWN_PUBLIC_SECRET),
                "bootstrap boot log must never repeat the key: {bootstrap_boot_log}"
            );

            // 3. POST /auth/bootstrap refuses the known-public key even when configured as ADMIN_BOOTSTRAP_TOKEN.
            let state = build_unit_test_state(pool.clone()).await;
            log_buf.lock().unwrap().clear();
            let bootstrap_err = crate::api::auth::bootstrap_with_token(
                &state,
                Some(&fake_public),
                "/auth/bootstrap",
                Some(IpAddr::from([127, 0, 0, 1])),
                crate::api::auth::BootstrapRequest {
                    token: fake_public.clone(),
                    email: "attacker@example.invalid".to_string(),
                    name: "Attacker".to_string(),
                },
            )
            .await
            .expect_err("bootstrap must refuse known-public token");
            assert_eq!(bootstrap_err.status_code(), StatusCode::UNAUTHORIZED);
            let msg = bootstrap_err.to_string();
            assert!(msg.contains("publicly known"), "{msg}");
            assert!(msg.contains("refused"), "{msg}");
            assert!(msg.contains("Manual Token Creation"), "{msg}");
            assert!(msg.contains("Rotation playbook"), "{msg}");
            assert!(!msg.contains(TEST_ONLY_KNOWN_PUBLIC_SECRET), "{msg}");

            // A stranger sending an unrelated token when ADMIN_BOOTSTRAP_TOKEN is the
            // known-public key must get 403 InvalidCredentials (not 401 PublicTokenRefused)
            // so we neither reveal server config nor consume the public_key log budget.
            let bootstrap_err_other = crate::api::auth::bootstrap_with_token(
                &state,
                Some(&fake_public),
                "/auth/bootstrap",
                Some(IpAddr::from([127, 0, 0, 1])),
                crate::api::auth::BootstrapRequest {
                    token: "some-other-token".to_string(),
                    email: "attacker@example.invalid".to_string(),
                    name: "Attacker".to_string(),
                },
            )
            .await
            .expect_err("unrelated token must fail bootstrap comparison");
            assert_eq!(bootstrap_err_other.status_code(), StatusCode::FORBIDDEN);
            assert!(matches!(bootstrap_err_other, Error::InvalidCredentials));

            let admin_count: (i64,) =
                sqlx::query_as("SELECT COUNT(*) FROM users WHERE role = 'admin'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(admin_count.0, 0, "bootstrap must not create any admin user");

            // 4. Seed a pre-existing valid admin user + active api_tokens row + valid session cookie
            //    to simulate an install whose only admin key was the leaked one.
            sqlx::query(
                "INSERT INTO users (id, provider, subject, email, display_name, role, created_at) \
                 VALUES ('legacy-admin', 'injected', 'admin_api_key', 'admin@fold.local', 'Admin (API Key)', 'admin', datetime('now'))",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO api_tokens (id, user_id, name, token_prefix, token_hash, project_ids, created_at) \
                 VALUES ('legacy-tok', 'legacy-admin', 'Injected Admin Key', 'testpub0', ?, '[]', datetime('now'))",
            )
            .bind(TEST_ONLY_KNOWN_PUBLIC_TOKEN_HASH)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO sessions (id, user_id, expires_at, created_at) \
                 VALUES ('valid-session-id', 'legacy-admin', datetime('now', '+1 day'), datetime('now'))",
            )
            .execute(&pool)
            .await
            .unwrap();

            // Defense-in-depth library checks also refuse the active row.
            assert!(matches!(
                crate::db::verify_api_token(&pool, TEST_ONLY_KNOWN_PUBLIC_TOKEN_HASH).await,
                Err(Error::PublicTokenRefused(_))
            ));
            assert!(matches!(
                state.auth.validate_api_token(&fake_public).await,
                Err(Error::PublicTokenRefused(_))
            ));

            let app = Router::new()
                .merge(crate::api::routes(state.clone()))
                .with_state(state.clone());

            let assert_refused = |status: StatusCode, body: &str, label: &str| {
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{label}: body={body}");
                assert!(body.contains("publicly known"), "{label}: {body}");
                assert!(body.contains("refused"), "{label}: {body}");
                assert!(body.contains("Manual Token Creation"), "{label}: {body}");
                assert!(body.contains("Rotation playbook"), "{label}: {body}");
                assert!(
                    !body.contains(TEST_ONLY_KNOWN_PUBLIC_SECRET),
                    "{label}: leaked key in body: {body}"
                );
            };

            let send_req = |req: Request<Body>| {
                let app = app.clone();
                async move {
                    let resp = app.oneshot(req).await.unwrap();
                    let status = resp.status();
                    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    (status, String::from_utf8_lossy(&bytes).into_owned())
                }
            };

            // Every route that accepts a token must refuse with 401 + clear message:
            let routes: Vec<(&str, Request<Body>)> = vec![
                (
                    "GET /projects (Bearer)",
                    Request::builder()
                        .method(Method::GET)
                        .uri("/projects")
                        .header("Authorization", format!("Bearer {fake_public}"))
                        .body(Body::empty())
                        .unwrap(),
                ),
                (
                    "GET /projects (?token=)",
                    Request::builder()
                        .method(Method::GET)
                        .uri(format!("/projects?token={fake_public}"))
                        .body(Body::empty())
                        .unwrap(),
                ),
                (
                    "GET /projects (Basic + ?token=)",
                    Request::builder()
                        .method(Method::GET)
                        .uri(format!("/projects?token={fake_public}"))
                        .header("Authorization", "Basic dXNlcjpwYXNz")
                        .body(Body::empty())
                        .unwrap(),
                ),
                (
                    "POST /mcp (Bearer)",
                    Request::builder()
                        .method(Method::POST)
                        .uri("/mcp")
                        .header("Authorization", format!("Bearer {fake_public}"))
                        .body(Body::empty())
                        .unwrap(),
                ),
                (
                    "POST /mcp (?token=)",
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!("/mcp?token={fake_public}"))
                        .body(Body::empty())
                        .unwrap(),
                ),
                (
                    "GET /events (?token=)",
                    Request::builder()
                        .method(Method::GET)
                        .uri(format!("/events?token={fake_public}"))
                        .body(Body::empty())
                        .unwrap(),
                ),
                (
                    "GET /status (require_auth Bearer)",
                    Request::builder()
                        .method(Method::GET)
                        .uri("/status")
                        .header("Authorization", format!("Bearer {fake_public}"))
                        .body(Body::empty())
                        .unwrap(),
                ),
                (
                    "GET /auth/tokens (require_auth Bearer)",
                    Request::builder()
                        .method(Method::GET)
                        .uri("/auth/tokens")
                        .header("Authorization", format!("Bearer {fake_public}"))
                        .body(Body::empty())
                        .unwrap(),
                ),
                (
                    "GET /auth/connect/github (?token= without cookie)",
                    Request::builder()
                        .method(Method::GET)
                        .uri(format!("/auth/connect/github?token={fake_public}"))
                        .body(Body::empty())
                        .unwrap(),
                ),
                (
                    "GET /auth/connect/github (?token= with valid cookie must not fall back)",
                    Request::builder()
                        .method(Method::GET)
                        .uri(format!("/auth/connect/github?token={fake_public}"))
                        .header("Cookie", "fold_session=valid-session-id")
                        .body(Body::empty())
                        .unwrap(),
                ),
                (
                    "GET /providers/llm/anthropic/oauth/authorize (Bearer)",
                    Request::builder()
                        .method(Method::GET)
                        .uri("/providers/llm/anthropic/oauth/authorize")
                        .header("Authorization", format!("Bearer {fake_public}"))
                        .body(Body::empty())
                        .unwrap(),
                ),
                (
                    "GET /providers/llm/anthropic/oauth/authorize (?token=)",
                    Request::builder()
                        .method(Method::GET)
                        .uri(format!(
                            "/providers/llm/anthropic/oauth/authorize?token={fake_public}"
                        ))
                        .body(Body::empty())
                        .unwrap(),
                ),
            ];

            // Verify rate-limited logging across all these rejections.
            log_buf.lock().unwrap().clear();
            // Reset global limiter window for the public_key bucket if earlier bootstrap calls hit it.
            {
                let mut guard = global_rejection_limiter()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                guard.buckets.remove("public_key");
            }

            for (label, mut req) in routes {
                req.extensions_mut()
                    .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 45678))));
                let (status, body) = send_req(req).await;
                assert_refused(status, &body, label);
            }

            let route_log = String::from_utf8_lossy(&log_buf.lock().unwrap()).into_owned();
            assert!(
                route_log.contains("reason=\"public_key\"") || route_log.contains("reason=public_key"),
                "expected reason=public_key in rejection warn: {route_log}"
            );
            assert!(
                route_log.contains("127.0.0.1"),
                "expected socket IP in rejection warn: {route_log}"
            );
            assert!(
                !route_log.contains(TEST_ONLY_KNOWN_PUBLIC_SECRET),
                "rejection warn must never leak the key: {route_log}"
            );
            let warn_count = route_log.matches("API token rejected").count();
            assert_eq!(
                warn_count, REJECTION_LOG_MAX_PER_PREFIX as usize,
                "repeated public_key rejections must be rate-limited to {REJECTION_LOG_MAX_PER_PREFIX}, got {warn_count}: {route_log}"
            );

            // 5. Recovery: owner sets a new fresh ADMIN_API_KEY and restarts Fold.
            let recovery_key = "fold_recov123_FreshRecoverySecret0001";
            crate::db::ensure_admin_api_key(&pool, recovery_key)
                .await
                .expect("new ADMIN_API_KEY must be provisioned cleanly");

            // New key works immediately as admin on /auth/tokens and /projects.
            let (status, body) = send_req(
                Request::builder()
                    .method(Method::GET)
                    .uri("/auth/tokens")
                    .header("Authorization", format!("Bearer {recovery_key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "recovery key must work on /auth/tokens: {body}");
            assert!(body.contains("recov123"), "{body}");

            let (status, body) = send_req(
                Request::builder()
                    .method(Method::GET)
                    .uri("/projects")
                    .header("Authorization", format!("Bearer {recovery_key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "recovery key must work on /projects: {body}");

            // The old known-public key is STILL refused even while its legacy row exists.
            let (status, body) = send_req(
                Request::builder()
                    .method(Method::GET)
                    .uri("/auth/tokens")
                    .header("Authorization", format!("Bearer {fake_public}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_refused(status, &body, "legacy public key after recovery");
        }
        .with_subscriber(subscriber)
        .await;
    }

    #[tokio::test]
    async fn startup_succeeds_and_keeps_serving_other_valid_keys_for_all_three_public_key_env_cases()
    {
        use axum::http::{Method, StatusCode};
        use axum::Router;
        use tower::ServiceExt;
        use tracing::instrument::WithSubscriber;

        let _limiter_guard = rejection_limiter_test_lock().lock().await;

        let fake_public = test_only_known_public_token();
        let existing_admin_key = "fold_valid999_ExistingValidAdminKey0001";

        let cases: [(&str, Option<&str>, Option<&str>, bool, bool); 3] = [
            (
                "ADMIN_BOOTSTRAP_TOKEN only",
                None,
                Some(fake_public.as_str()),
                false,
                true,
            ),
            (
                "ADMIN_API_KEY only",
                Some(fake_public.as_str()),
                None,
                true,
                false,
            ),
            (
                "both ADMIN_API_KEY and ADMIN_BOOTSTRAP_TOKEN",
                Some(fake_public.as_str()),
                Some(fake_public.as_str()),
                true,
                true,
            ),
        ];

        for (label, admin_env, bootstrap_env, expect_admin_log, expect_bootstrap_log) in cases {
            let log_buf = std::sync::Arc::new(Mutex::new(Vec::<u8>::new()));
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_ansi(false)
                .with_writer(TestLogBuffer(log_buf.clone()))
                .finish();

            async {
                let pool = crate::db::init_pool(":memory:").await.unwrap();
                crate::db::migrate(&pool).await.unwrap();

                // Another valid admin key already exists in the database.
                crate::db::ensure_admin_api_key(&pool, existing_admin_key)
                    .await
                    .expect("existing valid admin key must provision");

                // Startup must succeed (never fail to start) for all three env combinations.
                crate::db::apply_startup_admin_keys(&pool, admin_env, bootstrap_env)
                    .await
                    .unwrap_or_else(|e| panic!("{label}: startup failed: {e}"));

                // Only the existing valid admin key row exists (no row created for the public key).
                let token_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM api_tokens")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                assert_eq!(
                    token_count.0, 1,
                    "{label}: public key must not create an api_tokens row"
                );
                let public_row: Option<(String,)> =
                    sqlx::query_as("SELECT id FROM api_tokens WHERE token_hash = ?")
                        .bind(TEST_ONLY_KNOWN_PUBLIC_TOKEN_HASH)
                        .fetch_optional(&pool)
                        .await
                        .unwrap();
                assert!(
                    public_row.is_none(),
                    "{label}: public key hash must not be stored"
                );

                // Startup logs clearly explain the refusal and recovery guide, never repeating the key.
                let boot_log = String::from_utf8_lossy(&log_buf.lock().unwrap()).into_owned();
                if expect_admin_log {
                    assert!(
                        boot_log.contains("ADMIN_API_KEY"),
                        "{label}: missing ADMIN_API_KEY boot error: {boot_log}"
                    );
                }
                if expect_bootstrap_log {
                    assert!(
                        boot_log.contains("ADMIN_BOOTSTRAP_TOKEN"),
                        "{label}: missing ADMIN_BOOTSTRAP_TOKEN boot error: {boot_log}"
                    );
                }
                assert!(
                    boot_log.contains("publicly known"),
                    "{label}: missing publicly known text: {boot_log}"
                );
                assert!(
                    boot_log.contains("Manual Token Creation")
                        && boot_log.contains("Rotation playbook"),
                    "{label}: missing guide pointers: {boot_log}"
                );
                assert!(
                    !boot_log.contains(TEST_ONLY_KNOWN_PUBLIC_SECRET),
                    "{label}: boot log leaked key: {boot_log}"
                );

                // Fold keeps serving the existing valid admin key normally.
                let state = build_unit_test_state(pool.clone()).await;
                let app = Router::new()
                    .merge(crate::api::routes(state.clone()))
                    .with_state(state.clone());

                for uri in ["/auth/tokens", "/projects"] {
                    let resp = app
                        .clone()
                        .oneshot(
                            Request::builder()
                                .method(Method::GET)
                                .uri(uri)
                                .header("Authorization", format!("Bearer {existing_admin_key}"))
                                .body(Body::empty())
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    assert_eq!(
                        resp.status(),
                        StatusCode::OK,
                        "{label}: existing valid admin key must still work on {uri}"
                    );
                }

                // And the public key itself is refused on both API routes and /auth/bootstrap.
                let resp = app
                    .oneshot(
                        Request::builder()
                            .method(Method::GET)
                            .uri("/projects")
                            .header("Authorization", format!("Bearer {fake_public}"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    resp.status(),
                    StatusCode::UNAUTHORIZED,
                    "{label}: public key must still be refused on /projects"
                );

                let boot_err = crate::api::auth::bootstrap_with_token(
                    &state,
                    bootstrap_env,
                    "/auth/bootstrap",
                    None,
                    crate::api::auth::BootstrapRequest {
                        token: fake_public.clone(),
                        email: "attacker@example.invalid".to_string(),
                        name: "Attacker".to_string(),
                    },
                )
                .await
                .expect_err("bootstrap must refuse the public key");
                assert_eq!(boot_err.status_code(), StatusCode::UNAUTHORIZED);
            }
            .with_subscriber(subscriber)
            .await;
        }
    }

    #[tokio::test]
    async fn known_public_token_whitespace_refused_at_startup_without_creating_rows() {
        use tracing::instrument::WithSubscriber;

        let _limiter_guard = rejection_limiter_test_lock().lock().await;
        let fake_public = test_only_known_public_token();
        let variants = [
            ("trailing LF", format!("{fake_public}\n")),
            ("trailing CR", format!("{fake_public}\r")),
            ("trailing space", format!("{fake_public} ")),
            ("leading space", format!(" {fake_public}")),
            ("double quoted", format!("\"{fake_public}\"")),
            ("single quoted", format!("'{fake_public}'")),
        ];

        let log_buf = std::sync::Arc::new(Mutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(TestLogBuffer(log_buf.clone()))
            .finish();

        async {
            let pool = crate::db::init_pool(":memory:").await.unwrap();
            crate::db::migrate(&pool).await.unwrap();

            for (label, variant) in &variants {
                log_buf.lock().unwrap().clear();
                crate::db::apply_startup_admin_keys(&pool, Some(variant), Some(variant))
                    .await
                    .unwrap_or_else(|e| panic!("{label}: startup failed: {e}"));

                let token_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM api_tokens")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                assert_eq!(token_count.0, 0, "{label}: must not create api_tokens row");

                let boot_log = String::from_utf8_lossy(&log_buf.lock().unwrap()).into_owned();
                assert!(
                    boot_log.contains("ADMIN_API_KEY") && boot_log.contains("ADMIN_BOOTSTRAP_TOKEN"),
                    "{label}: expected both startup refusal logs, got: {boot_log}"
                );
                assert!(
                    !boot_log.contains(TEST_ONLY_KNOWN_PUBLIC_SECRET),
                    "{label}: startup log leaked key: {boot_log}"
                );
            }
        }
        .with_subscriber(subscriber)
        .await;
    }

    #[tokio::test]
    async fn known_public_token_whitespace_refused_at_bootstrap() {
        use axum::http::StatusCode;

        let _limiter_guard = rejection_limiter_test_lock().lock().await;
        let fake_public = test_only_known_public_token();
        let variants = [
            ("trailing LF", format!("{fake_public}\n")),
            ("trailing CR", format!("{fake_public}\r")),
            ("trailing space", format!("{fake_public} ")),
            ("leading space", format!(" {fake_public}")),
            ("double quoted", format!("\"{fake_public}\"")),
            ("single quoted", format!("'{fake_public}'")),
        ];

        let pool = crate::db::init_pool(":memory:").await.unwrap();
        crate::db::migrate(&pool).await.unwrap();
        let state = build_unit_test_state(pool.clone()).await;

        for (label, variant) in &variants {
            let err = crate::api::auth::bootstrap_with_token(
                &state,
                Some(variant),
                "/auth/bootstrap",
                None,
                crate::api::auth::BootstrapRequest {
                    token: variant.clone(),
                    email: "attacker@example.invalid".to_string(),
                    name: "Attacker".to_string(),
                },
            )
            .await
            .expect_err("bootstrap must refuse whitespace-padded public key");
            assert_eq!(
                err.status_code(),
                StatusCode::UNAUTHORIZED,
                "{label}: expected 401"
            );
            assert!(matches!(err, Error::PublicTokenRefused(_)), "{label}: {err}");
        }

        let admin_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users WHERE role = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(admin_count.0, 0, "bootstrap must not create any admin user");
    }

    #[tokio::test]
    async fn known_public_token_whitespace_refused_in_query_with_active_row() {
        use axum::http::{Method, StatusCode};
        use axum::Router;
        use tower::ServiceExt;

        let _limiter_guard = rejection_limiter_test_lock().lock().await;
        let fake_public = test_only_known_public_token();

        let pool = crate::db::init_pool(":memory:").await.unwrap();
        crate::db::migrate(&pool).await.unwrap();

        // Active DB row created with trailing "\n" (e.g. by an older version reading a
        // secret with a trailing newline) must still be refused via ?token=<key>%0A
        // and AuthService::validate_api_token.
        let nl_token = format!("{fake_public}\n");
        let nl_hash = hash_token(&nl_token);
        sqlx::query(
            "INSERT INTO users (id, provider, subject, email, display_name, role, created_at) \
             VALUES ('ws-admin', 'injected', 'admin_api_key', 'admin@fold.local', 'Admin (API Key)', 'admin', datetime('now'))",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO api_tokens (id, user_id, name, token_prefix, token_hash, project_ids, created_at) \
             VALUES ('ws-tok', 'ws-admin', 'Injected Admin Key', 'testpub0', ?, '[]', datetime('now'))",
        )
        .bind(&nl_hash)
        .execute(&pool)
        .await
        .unwrap();

        let state = build_unit_test_state(pool).await;
        assert!(matches!(
            state.auth.validate_api_token(&nl_token).await,
            Err(Error::PublicTokenRefused(_))
        ));
        assert!(matches!(
            state
                .auth
                .validate_api_token(&format!(" {fake_public}"))
                .await,
            Err(Error::PublicTokenRefused(_))
        ));

        let app = Router::new()
            .merge(crate::api::routes(state.clone()))
            .with_state(state);

        for (label, uri) in [
            ("trailing LF", format!("/projects?token={fake_public}%0A")),
            ("trailing CR", format!("/projects?token={fake_public}%0D")),
            ("trailing space", format!("/projects?token={fake_public}%20")),
            ("leading space", format!("/projects?token=%20{fake_public}")),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{label}");
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = String::from_utf8_lossy(&bytes);
            assert!(body.contains("publicly known"), "{label}: {body}");
            assert!(
                !body.contains(TEST_ONLY_KNOWN_PUBLIC_SECRET),
                "{label}: leaked key: {body}"
            );
        }
    }

    #[tokio::test]
    async fn blank_or_whitespace_admin_settings_allow_startup_without_creating_rows() {
        let blanks = [
            ("empty", ""),
            ("spaces", "   "),
            ("newline", "\n"),
            ("double quotes", "\"\""),
            ("single quotes", "''"),
            ("quoted space", "\" \""),
        ];

        for (label, value) in blanks {
            for (case_label, admin_env, bootstrap_env) in [
                ("ADMIN_API_KEY only", Some(value), None),
                ("ADMIN_BOOTSTRAP_TOKEN only", None, Some(value)),
                ("both", Some(value), Some(value)),
            ] {
                let pool = crate::db::init_pool(":memory:").await.unwrap();
                crate::db::migrate(&pool).await.unwrap();

                crate::db::apply_startup_admin_keys(&pool, admin_env, bootstrap_env)
                    .await
                    .unwrap_or_else(|e| panic!("{label} ({case_label}): startup failed: {e}"));

                if let Some(admin_val) = admin_env {
                    crate::db::ensure_admin_api_key(&pool, admin_val)
                        .await
                        .unwrap_or_else(|e| {
                            panic!("{label} ({case_label}): ensure_admin_api_key failed: {e}")
                        });
                }

                let user_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                let token_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM api_tokens")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                assert_eq!(user_count.0, 0, "{label} ({case_label}): user row created");
                assert_eq!(token_count.0, 0, "{label} ({case_label}): token row created");
            }
        }
    }

    #[tokio::test]
    async fn blank_or_whitespace_bootstrap_token_refuses_all_callers_while_real_token_works_once() {
        use axum::http::{Method, StatusCode};
        use axum::Router;
        use tower::ServiceExt;

        let pool = crate::db::init_pool(":memory:").await.unwrap();
        crate::db::migrate(&pool).await.unwrap();
        let state = build_unit_test_state(pool.clone()).await;

        // Every blank/whitespace-only/quoted-blank configured bootstrap token refuses
        // empty, whitespace, matching quoted-blank, and random tokens without creating an admin.
        for (cfg_label, configured) in [
            ("empty", Some("")),
            ("spaces", Some("   ")),
            ("newline", Some("\n")),
            ("double quotes", Some("\"\"")),
            ("single quotes", Some("''")),
            ("quoted space", Some("\" \"")),
            ("unset", None),
        ] {
            for (req_label, presented) in [
                ("empty", ""),
                ("spaces", "   "),
                ("newline", "\n"),
                ("double quotes", "\"\""),
                ("single quotes", "''"),
                ("quoted space", "\" \""),
                ("random", "random-caller-token"),
            ] {
                let err = crate::api::auth::bootstrap_with_token(
                    &state,
                    configured,
                    "/auth/bootstrap",
                    None,
                    crate::api::auth::BootstrapRequest {
                        token: presented.to_string(),
                        email: "attacker@example.invalid".to_string(),
                        name: "Attacker".to_string(),
                    },
                )
                .await
                .unwrap_err();
                assert_eq!(
                    err.status_code(),
                    StatusCode::FORBIDDEN,
                    "configured={cfg_label}, presented={req_label}: expected 403, got {err}"
                );
            }
        }

        let admin_count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users WHERE role = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(admin_count.0, 0, "blank bootstrap must never create an admin");

        // A real non-blank bootstrap token still works once, and returns a working admin token.
        let real_bootstrap = "fold_realboot_RealBootstrapSecret0001";
        let resp = crate::api::auth::bootstrap_with_token(
            &state,
            Some(real_bootstrap),
            "/auth/bootstrap",
            None,
            crate::api::auth::BootstrapRequest {
                token: real_bootstrap.to_string(),
                email: "owner@example.invalid".to_string(),
                name: "Owner".to_string(),
            },
        )
        .await
        .expect("real bootstrap token must succeed once")
        .0;
        assert!(resp.api_token.starts_with("fold_"));

        let app = Router::new()
            .merge(crate::api::routes(state.clone()))
            .with_state(state.clone());
        let check = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/auth/tokens")
                    .header("Authorization", format!("Bearer {}", resp.api_token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(check.status(), StatusCode::OK);

        // Second bootstrap attempt with the same real token is refused.
        let second = crate::api::auth::bootstrap_with_token(
            &state,
            Some(real_bootstrap),
            "/auth/bootstrap",
            None,
            crate::api::auth::BootstrapRequest {
                token: real_bootstrap.to_string(),
                email: "second@example.invalid".to_string(),
                name: "Second".to_string(),
            },
        )
        .await
        .expect_err("bootstrap must only work once");
        assert_eq!(second.status_code(), StatusCode::BAD_REQUEST);
    }
}
