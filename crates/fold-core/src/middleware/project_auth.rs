//! Project-level access control middleware.
//!
//! Provides middleware for checking if users have access to specific projects
//! based on direct membership, group membership, or admin role.

use axum::{
    body::Body,
    extract::{Path, Request, State},
    middleware::Next,
    response::Response,
};
use serde::Deserialize;
use sqlx::FromRow;
use tracing::{debug, warn};

use crate::{error::Error, middleware::token_auth, services::PermissionService, AppState};

/// Context injected into requests for project-scoped operations.
#[derive(Clone, Debug)]
pub struct ProjectAccessContext {
    pub project_id: String,
    pub user_id: String,
    pub user_role: String,
}

/// Extract project_id from path parameters.
#[derive(Deserialize)]
pub struct ProjectIdParams {
    #[serde(alias = "id")]
    pub project_id: String,
}

/// Middleware that requires read access to a specific project.
///
/// Extracts project ID from path params (supports both `project_id` and `id`)
/// and checks if the user has read access via the permission service.
///
/// Injects `ProjectAccessContext` into request extensions.
///
/// # Errors
///
/// Returns 403 Forbidden if the user lacks read access to the project.
/// Returns 400 Bad Request if project_id cannot be extracted from path.
pub async fn require_project_read(
    State(state): State<AppState>,
    Path(params): Path<ProjectIdParams>,
    mut req: Request<Body>,
    next: Next,
) -> Result<Response, Error> {
    // Try to get AuthUser first (from session auth)
    let auth_user = if let Some(user) = req.extensions().get::<crate::middleware::AuthUser>() {
        user.clone()
    } else if let Some(auth_context) = req.extensions().get::<token_auth::AuthContext>().cloned() {
        // Convert AuthContext to AuthUser by looking up the user in the database
        #[derive(FromRow)]
        struct UserRow {
            id: String,
            email: Option<String>,
            display_name: Option<String>,
            role: String,
        }

        let user_row: Option<UserRow> = sqlx::query_as(
            r#"
            SELECT id, email, display_name, role
            FROM users
            WHERE id = ?
            "#,
        )
        .bind(&auth_context.user_id)
        .fetch_optional(&state.db)
        .await?;

        let user_row = user_row.ok_or(Error::Unauthenticated)?;

        crate::middleware::AuthUser {
            user_id: user_row.id,
            email: user_row.email,
            name: user_row.display_name,
            role: user_row.role,
        }
    } else {
        return Err(Error::Unauthenticated);
    };

    // Membership rows key on the project UUID, but these routes accept the
    // UUID or the slug. Resolve before checking: the raw path value never
    // matches a membership row when it is a slug, which denied every
    // non-admin on slug-addressed requests regardless of their memberships.
    let project = crate::db::get_project_by_id_or_slug(&state.db, &params.project_id).await?;

    // A token scope is a hard intersection with the owning user's authority,
    // including for administrators. Compare only after resolving a slug to the
    // canonical project ID and mask out-of-scope projects as not found.
    if req
        .extensions()
        .get::<token_auth::AuthContext>()
        .is_some_and(|token| !token.allows_project(&project.id))
    {
        warn!(
            user_id = %auth_user.user_id,
            project_id = %project.id,
            project_slug = %project.slug,
            "Access denied: API token does not include project"
        );
        return Err(Error::NotFound(format!(
            "Project not found: {}",
            params.project_id
        )));
    }

    let perm_service = PermissionService::new(state.db.clone());

    if !perm_service
        .can_read_project(&auth_user.user_id, &project.id, &auth_user.role)
        .await?
    {
        warn!(
            user_id = %auth_user.user_id,
            project_id = %project.id,
            project_slug = %project.slug,
            "Access denied: user lacks read permission"
        );
        // Same error as a nonexistent project: a caller without read access
        // must not be able to confirm the project exists.
        return Err(Error::NotFound(format!(
            "Project not found: {}",
            params.project_id
        )));
    }

    let ctx = ProjectAccessContext {
        project_id: project.id,
        user_id: auth_user.user_id,
        user_role: auth_user.role,
    };

    debug!(project_id = %ctx.project_id, user_id = %ctx.user_id, "Project read access granted");

    req.extensions_mut().insert(ctx);
    Ok(next.run(req).await)
}

/// Middleware that requires write access to a specific project.
///
/// Extracts project ID from path params (supports both `project_id` and `id`)
/// and checks if the user has write access via the permission service.
///
/// Injects `ProjectAccessContext` into request extensions.
///
/// # Errors
///
/// Returns 403 Forbidden if the user lacks write access to the project or the
/// API token is read-only.
/// Returns 400 Bad Request if project_id cannot be extracted from path.
pub async fn require_project_write(
    State(state): State<AppState>,
    Path(params): Path<ProjectIdParams>,
    mut req: Request<Body>,
    next: Next,
) -> Result<Response, Error> {
    // Try to get AuthUser first (from session auth)
    let auth_user = if let Some(user) = req.extensions().get::<crate::middleware::AuthUser>() {
        user.clone()
    } else if let Some(auth_context) = req.extensions().get::<token_auth::AuthContext>().cloned() {
        // Convert AuthContext to AuthUser by looking up the user in the database
        #[derive(FromRow)]
        struct UserRow {
            id: String,
            email: Option<String>,
            display_name: Option<String>,
            role: String,
        }

        let user_row: Option<UserRow> = sqlx::query_as(
            r#"
            SELECT id, email, display_name, role
            FROM users
            WHERE id = ?
            "#,
        )
        .bind(&auth_context.user_id)
        .fetch_optional(&state.db)
        .await?;

        let user_row = user_row.ok_or(Error::Unauthenticated)?;

        crate::middleware::AuthUser {
            user_id: user_row.id,
            email: user_row.email,
            name: user_row.display_name,
            role: user_row.role,
        }
    } else {
        return Err(Error::Unauthenticated);
    };

    // Same UUID-or-slug resolution as require_project_read; see the note there.
    let project = crate::db::get_project_by_id_or_slug(&state.db, &params.project_id).await?;

    if req
        .extensions()
        .get::<token_auth::AuthContext>()
        .is_some_and(|token| !token.allows_project(&project.id))
    {
        warn!(
            user_id = %auth_user.user_id,
            project_id = %project.id,
            project_slug = %project.slug,
            "Access denied: API token does not include project"
        );
        return Err(Error::NotFound(format!(
            "Project not found: {}",
            params.project_id
        )));
    }

    let perm_service = PermissionService::new(state.db.clone());

    if auth_user.role != "admin" {
        let access = perm_service
            .check_project_access(&auth_user.user_id, &project.id)
            .await?;

        if !matches!(access, crate::services::ProjectAccess::Member) {
            warn!(
                user_id = %auth_user.user_id,
                project_id = %project.id,
                project_slug = %project.slug,
                access = ?access,
                "Access denied: user lacks write permission"
            );
            // A viewer already knows the project exists, so a plain 403 is
            // fine; without read access, mask as not-found like the read
            // middleware so existence is not confirmed.
            return Err(match access {
                crate::services::ProjectAccess::Viewer => Error::Forbidden,
                _ => Error::NotFound(format!("Project not found: {}", params.project_id)),
            });
        }
    }

    // Read-only tokens were already refused for anything but a read; this also
    // closes the reads that need write access. It comes after the access
    // checks so it cannot confirm that a project exists.
    if req
        .extensions()
        .get::<token_auth::AuthContext>()
        .is_some_and(|token| token.read_only)
    {
        return Err(Error::PermissionDenied(
            token_auth::READ_ONLY_TOKEN_REFUSAL_MESSAGE.into(),
        ));
    }

    let ctx = ProjectAccessContext {
        project_id: project.id,
        user_id: auth_user.user_id,
        user_role: auth_user.role,
    };

    debug!(project_id = %ctx.project_id, user_id = %ctx.user_id, "Project write access granted");

    req.extensions_mut().insert(ctx);
    Ok(next.run(req).await)
}

/// Middleware that requires admin role (global admin, not project-level).
///
/// Checks if the user has the `admin` global role.
/// Returns 403 Forbidden if the user is not an admin, or if the API token is
/// limited to named projects or read-only.
pub async fn require_admin(req: Request<Body>, next: Next) -> Result<Response, Error> {
    if req
        .extensions()
        .get::<token_auth::AuthContext>()
        .is_some_and(token_auth::AuthContext::is_restricted)
    {
        return Err(Error::Forbidden);
    }

    let auth_user = req
        .extensions()
        .get::<crate::middleware::AuthUser>()
        .cloned()
        .ok_or(Error::Unauthenticated)?;

    if !auth_user.is_admin() {
        warn!(user_id = %auth_user.user_id, "Access denied: user is not an admin");
        return Err(Error::Forbidden);
    }

    debug!(user_id = %auth_user.user_id, "Admin access granted");

    Ok(next.run(req).await)
}

/// Reject project-scoped and read-only API tokens from global
/// account-management surfaces.
/// Sessions and unrestricted API tokens are unaffected.
pub async fn require_unscoped_auth(req: Request<Body>, next: Next) -> Result<Response, Error> {
    if req
        .extensions()
        .get::<token_auth::AuthContext>()
        .is_some_and(token_auth::AuthContext::is_restricted)
    {
        return Err(Error::Forbidden);
    }

    Ok(next.run(req).await)
}
