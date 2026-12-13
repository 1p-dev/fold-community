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

use crate::{error::Error, AppState};
use axum::{
    body::Body,
    extract::{Request, State},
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
        req.extensions_mut().insert(auth_user);
        return Ok(next.run(req).await);
    }

    // An explicit Authorization header is authoritative. Invalid bearer
    // credentials must not silently fall back to a valid browser session.
    if let Some(auth_header) = req.headers().get(axum::http::header::AUTHORIZATION) {
        let auth_str = auth_header.to_str().map_err(|_| Error::Unauthenticated)?;
        let token = auth_str
            .strip_prefix("Bearer ")
            .ok_or(Error::Unauthenticated)?;
        let auth_context = token_auth::validate_token(&state, token).await?;
        let auth_user = auth_user_for_token(&state, &auth_context).await?;
        req.extensions_mut().insert(auth_context);
        req.extensions_mut().insert(auth_user);
        return Ok(next.run(req).await);
    }

    // Browser sessions are used only when the request has no bearer identity.
    if let Some(session_id) = jar.get(SESSION_COOKIE_NAME).map(|c| c.value().to_string()) {
        if let Ok(session_user) = validate_session_internal(&state, &session_id).await {
            let auth_user: AuthUser = session_user.into();
            req.extensions_mut().insert(auth_user);
            return Ok(next.run(req).await);
        }
    }

    Err(Error::Unauthenticated)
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
