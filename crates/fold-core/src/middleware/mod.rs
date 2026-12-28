//! Middleware for Fold.
//!
//! Provides authentication and authorization middleware:
//! - `token_auth` - API token validation for programmatic access (MCP, CLI, webhooks)
//! - `session_auth` - Session/cookie validation for web UI access
//! - `project_auth` - Project-level access control based on user/group membership

mod project_auth;
mod session_auth;
mod token_auth;

pub use project_auth::{
    require_admin, require_project_read, require_project_write, require_unscoped_auth,
    ProjectAccessContext, ProjectIdParams,
};
pub use session_auth::{require_session, SessionUser, SESSION_COOKIE_NAME};
pub use token_auth::{require_token, validate_token as validate_token_public, AuthContext};
pub(crate) use token_auth::{
    hash_token, is_known_public_token, is_known_public_token_hash, log_rejected_token,
    parse_project_ids, validate_token_with_logging, warn_if_known_public_bootstrap_token,
    RejectionReason, KNOWN_PUBLIC_TOKEN_REFUSAL_MESSAGE, READ_ONLY_TOKEN_REFUSAL_MESSAGE,
};

use crate::{error::Error, AppState};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderMap, Method},
    middleware::Next,
    response::Response,
};
use axum_extra::extract::CookieJar;

/// User context that supports both session and token authentication.
///
/// This can be created from either a SessionUser (from session middleware)
/// or from an AuthContext (from token middleware), allowing endpoints to
/// accept either authentication method.
#[derive(Clone, Debug)]
pub struct AuthUser {
    pub user_id: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub role: String,
}

impl From<SessionUser> for AuthUser {
    fn from(user: SessionUser) -> Self {
        AuthUser {
            user_id: user.user_id,
            email: user.email,
            name: user.name,
            role: user.role,
        }
    }
}

impl AuthUser {
    pub fn is_admin(&self) -> bool {
        self.role == "admin"
    }
}

/// Middleware that requires authentication via either session or token.
///
/// Uses an already-validated or explicit bearer token first, then falls back
/// to session authentication only when no bearer identity is present. This
/// prevents combining a token's scope with a different cookie principal.
/// Injects `AuthUser` into request extensions.
///
/// # Errors
///
/// Returns 401 Unauthorized if neither session nor token authentication succeeds.
/// Returns 403 Forbidden if a read-only token is used for a request that could
/// change something.
///
/// # Example
///
/// ```rust,ignore
/// use axum::{Router, middleware};
/// use fold::middleware::require_auth;
///
/// let app = Router::new()
///     .route("/auth/me", get(get_user))
///     .layer(middleware::from_fn_with_state(state.clone(), require_auth));
/// ```
pub async fn require_auth(
    State(state): State<AppState>,
    jar: CookieJar,
    mut req: Request<Body>,
    next: Next,
) -> Result<Response, Error> {
    // An outer require_token layer may already have validated this request.
    // Keep the token identity and its scope together rather than consulting a
    // cookie belonging to a potentially different user.
    if let Some(auth_context) = req.extensions().get::<AuthContext>().cloned() {
        let auth_user = auth_user_for_token(&state, &auth_context).await?;
        let allow_raw_provider = crate::api::status::caller_sees_raw_provider_detail(
            auth_user.is_admin(),
            Some(&auth_context),
        );
        req.extensions_mut().insert(auth_user);
        return Ok(crate::error::maybe_restore_raw_provider_error(
            next.run(req).await,
            allow_raw_provider,
        ));
    }

    // An explicit Authorization header is authoritative. Invalid bearer
    // credentials must not silently fall back to a valid browser session.
    if let Some(auth_header) = req.headers().get(axum::http::header::AUTHORIZATION) {
        let route = token_auth::extract_route_path(&req);
        let client_ip = token_auth::extract_socket_ip(&req);
        let auth_str = match auth_header.to_str() {
            Ok(s) => s,
            Err(_) => {
                token_auth::log_rejected_token(
                    token_auth::RejectionReason::Malformed,
                    None,
                    "malformed",
                    &route,
                    client_ip,
                );
                return Err(Error::Unauthenticated);
            }
        };
        let token = match auth_str.strip_prefix("Bearer ") {
            Some(t) if !t.is_empty() => t,
            _ => {
                token_auth::log_rejected_token(
                    token_auth::RejectionReason::Malformed,
                    None,
                    "malformed",
                    &route,
                    client_ip,
                );
                return Err(Error::Unauthenticated);
            }
        };
        let auth_context =
            token_auth::validate_token_with_logging(&state, token, &route, client_ip).await?;
        auth_context.enforce_read_only(req.method(), &route)?;
        let auth_user = auth_user_for_token(&state, &auth_context).await?;
        let allow_raw_provider = crate::api::status::caller_sees_raw_provider_detail(
            auth_user.is_admin(),
            Some(&auth_context),
        );
        req.extensions_mut().insert(auth_context);
        req.extensions_mut().insert(auth_user);
        return Ok(crate::error::maybe_restore_raw_provider_error(
            next.run(req).await,
            allow_raw_provider,
        ));
    }

    // Browser sessions are used only when the request has no bearer identity.
    if let Some(session_id) = jar.get(SESSION_COOKIE_NAME).map(|c| c.value().to_string()) {
        if requires_same_origin_check(req.method()) {
            verify_same_origin(req.headers(), &crate::config::config().server.public_url)?;
        }
        if let Ok(session_user) = validate_session_internal(&state, &session_id).await {
            let auth_user: AuthUser = session_user.into();
            let allow_raw_provider =
                crate::api::status::caller_sees_raw_provider_detail(auth_user.is_admin(), None);
            req.extensions_mut().insert(auth_user);
            return Ok(crate::error::maybe_restore_raw_provider_error(
                next.run(req).await,
                allow_raw_provider,
            ));
        }
    }

    Err(Error::Unauthenticated)
}

fn requires_same_origin_check(method: &Method) -> bool {
    !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

fn verify_same_origin(headers: &HeaderMap, public_url: &str) -> Result<(), Error> {
    let reject = || Error::PermissionDenied("Cross-origin cookie request rejected".into());
    let expected = parse_url_origin(public_url).ok_or_else(reject)?;

    // Check Origin first; when present it is authoritative and must not fall
    // back to Referer on mismatch, parse failure, or duplicate headers.
    let mut origins = headers.get_all(header::ORIGIN).iter();
    if let Some(first) = origins.next() {
        if origins.next().is_some() {
            return Err(reject());
        }
        let actual = first
            .to_str()
            .ok()
            .and_then(parse_origin_header)
            .ok_or_else(reject)?;
        return if actual == expected {
            Ok(())
        } else {
            Err(reject())
        };
    }

    // Fall back to Referer only when Origin is absent.
    let mut referers = headers.get_all(header::REFERER).iter();
    if let Some(first) = referers.next() {
        if referers.next().is_some() {
            return Err(reject());
        }
        let actual = first
            .to_str()
            .ok()
            .and_then(parse_url_origin)
            .ok_or_else(reject)?;
        return if actual == expected {
            Ok(())
        } else {
            Err(reject())
        };
    }

    Err(reject())
}

fn parse_url_origin(raw: &str) -> Option<url::Origin> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    match parsed.origin() {
        origin @ url::Origin::Tuple(_, _, _) => Some(origin),
        url::Origin::Opaque(_) => None,
    }
}

fn parse_origin_header(raw: &str) -> Option<url::Origin> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || (parsed.path() != "/" && !parsed.path().is_empty())
        || trimmed.ends_with('/')
    {
        return None;
    }
    match parsed.origin() {
        origin @ url::Origin::Tuple(_, _, _) => Some(origin),
        url::Origin::Opaque(_) => None,
    }
}

async fn auth_user_for_token(state: &AppState, auth: &AuthContext) -> Result<AuthUser, Error> {
    let user: Option<(String, Option<String>, Option<String>, String)> = sqlx::query_as(
        r#"
        SELECT id, email, display_name, role
        FROM users
        WHERE id = ?
        "#,
    )
    .bind(&auth.user_id)
    .fetch_optional(&state.db)
    .await?;

    user.map(|(user_id, email, name, role)| AuthUser {
        user_id,
        email,
        name,
        role,
    })
    .ok_or(Error::Unauthenticated)
}

async fn validate_session_internal(
    state: &AppState,
    session_id: &str,
) -> Result<SessionUser, Error> {
    let _config = crate::config::config();

    #[derive(sqlx::FromRow)]
    struct SessionRow {
        id: String,
        user_id: String,
        expires_at: chrono::DateTime<chrono::Utc>,
    }

    #[derive(sqlx::FromRow)]
    struct UserRow {
        id: String,
        email: Option<String>,
        display_name: Option<String>,
        role: String,
    }

    let session: Option<SessionRow> = sqlx::query_as(
        r#"
        SELECT id, user_id, expires_at
        FROM sessions
        WHERE id = ?
        "#,
    )
    .bind(session_id)
    .fetch_optional(&state.db)
    .await?;

    let session = session.ok_or(Error::Unauthenticated)?;

    if session.expires_at < chrono::Utc::now() {
        if let Some(permit) = state.embeddings.background_write_gate().try_acquire_owned() {
            let db = state.db.clone();
            let sid = session_id.to_string();
            tokio::spawn(async move {
                let _permit = permit;
                if let Err(error) = sqlx::query("DELETE FROM sessions WHERE id = ?")
                    .bind(&sid)
                    .execute(&db)
                    .await
                {
                    tracing::warn!(%error, session_id = %sid, "Failed to delete expired session");
                }
            });
        }
        return Err(Error::Unauthenticated);
    }

    let user: Option<UserRow> = sqlx::query_as(
        r#"
        SELECT id, email, display_name, role
        FROM users
        WHERE id = ?
        "#,
    )
    .bind(&session.user_id)
    .fetch_optional(&state.db)
    .await?;

    let user = user.ok_or(Error::Unauthenticated)?;

    Ok(SessionUser {
        user_id: user.id,
        email: user.email,
        name: user.display_name,
        role: user.role,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn requires_same_origin_check_covers_unsafe_methods_only() {
        assert!(!requires_same_origin_check(&Method::GET));
        assert!(!requires_same_origin_check(&Method::HEAD));
        assert!(!requires_same_origin_check(&Method::OPTIONS));

        assert!(requires_same_origin_check(&Method::POST));
        assert!(requires_same_origin_check(&Method::PUT));
        assert!(requires_same_origin_check(&Method::PATCH));
        assert!(requires_same_origin_check(&Method::DELETE));
    }

    #[test]
    fn verify_same_origin_allows_matching_origin_and_referer_fallback() {
        let mut h = HeaderMap::new();
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://fold.example.com"),
        );
        assert!(verify_same_origin(&h, "https://fold.example.com").is_ok());
        assert!(verify_same_origin(&h, "https://fold.example.com/subpath").is_ok());

        let mut default_port = HeaderMap::new();
        default_port.insert(
            header::ORIGIN,
            HeaderValue::from_static("HTTPS://FOLD.EXAMPLE.COM:443"),
        );
        assert!(verify_same_origin(&default_port, "https://fold.example.com").is_ok());

        let mut referer_only = HeaderMap::new();
        referer_only.insert(
            header::REFERER,
            HeaderValue::from_static("https://fold.example.com/settings/tokens?tab=1"),
        );
        assert!(verify_same_origin(&referer_only, "https://fold.example.com").is_ok());
    }

    #[test]
    fn verify_same_origin_refuses_cross_origin_missing_malformed_and_duplicate() {
        let public_url = "https://fold.example.com";

        for bad_origin in [
            "https://evil.example.com",
            "https://sub.fold.example.com",
            "https://fold.example.com.evil.com",
            "http://fold.example.com",
            "https://fold.example.com:8443",
            "null",
            "file:///etc/passwd",
            "https://fold.example.com/path",
            "https://fold.example.com/",
            "https://user@fold.example.com",
        ] {
            let mut h = HeaderMap::new();
            h.insert(header::ORIGIN, HeaderValue::from_str(bad_origin).unwrap());
            assert!(
                verify_same_origin(&h, public_url).is_err(),
                "expected Origin {bad_origin:?} to be refused"
            );
        }

        // Mismatched or null Origin must not fall back to a matching Referer.
        for bad_origin in ["https://evil.example.com", "null"] {
            let mut h = HeaderMap::new();
            h.insert(header::ORIGIN, HeaderValue::from_str(bad_origin).unwrap());
            h.insert(
                header::REFERER,
                HeaderValue::from_static("https://fold.example.com/page"),
            );
            assert!(verify_same_origin(&h, public_url).is_err());
        }

        // Duplicate Origin headers are refused even if the first matches.
        let mut dup_origin = HeaderMap::new();
        dup_origin.append(
            header::ORIGIN,
            HeaderValue::from_static("https://fold.example.com"),
        );
        dup_origin.append(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example.com"),
        );
        assert!(verify_same_origin(&dup_origin, public_url).is_err());

        // Cross-origin Referer without Origin is refused.
        let mut bad_referer = HeaderMap::new();
        bad_referer.insert(
            header::REFERER,
            HeaderValue::from_static("https://evil.example.com/https://fold.example.com"),
        );
        assert!(verify_same_origin(&bad_referer, public_url).is_err());

        // Duplicate Referer headers are refused.
        let mut dup_referer = HeaderMap::new();
        dup_referer.append(
            header::REFERER,
            HeaderValue::from_static("https://fold.example.com/a"),
        );
        dup_referer.append(
            header::REFERER,
            HeaderValue::from_static("https://evil.example.com/b"),
        );
        assert!(verify_same_origin(&dup_referer, public_url).is_err());

        // Missing both Origin and Referer is refused.
        assert!(verify_same_origin(&HeaderMap::new(), public_url).is_err());

        // Malformed PUBLIC_URL fails closed.
        let mut valid_origin = HeaderMap::new();
        valid_origin.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://fold.example.com"),
        );
        assert!(verify_same_origin(&valid_origin, "not-a-url").is_err());
        assert!(verify_same_origin(&valid_origin, "").is_err());
    }
}
