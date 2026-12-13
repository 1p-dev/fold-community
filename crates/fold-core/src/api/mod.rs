//! API Routes for Fold
//!
//! This module combines all API routes into a single router.
//! Routes are organized by domain and apply appropriate middleware.

pub mod auth;
mod events;
pub mod files;
pub mod groups;
pub mod mcp;
pub mod sse;
mod memories;
pub(crate) mod projects;
mod providers;
mod search;
pub mod status;
pub mod users;
mod webhooks;

use axum::Router;

use crate::middleware::{require_auth, require_token};
use crate::AppState;

/// Normalize a path by resolving `.` and `..` components without requiring the
/// path to exist on disk (unlike `std::fs::canonicalize`). Works on both
/// Windows and Linux.
pub(crate) fn normalize_path(path: std::path::PathBuf) -> std::path::PathBuf {
    use std::path::{Component, PathBuf};
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {} // skip "."
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Build the complete API router.
///
/// Route structure:
/// - /auth/* - Authentication (public + session-protected)
/// - /projects/* - Project management (token-protected)
/// - /memories - Global memory listing (token-protected)
/// - /providers/* - Provider management (session-protected, admin)
/// - /mcp - MCP JSON-RPC endpoint (token-protected)
/// - /webhooks/* - Git webhooks (signature-verified)
/// - /health, /metrics - Health checks (public)
/// - /status/* - System status (token-protected)
pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        // Health check endpoints (public - for load balancers/monitoring)
        .merge(status::health_routes())
        // Status endpoints (token auth - detailed system info)
        .merge(status_routes(state.clone()))
        // SSE events endpoint (token auth)
        .nest("/events", events_routes(state.clone()))
        // Authentication routes (mixed public/protected)
        .nest("/auth", auth::routes(state.clone()))
        // Webhook routes (signature-verified, no auth middleware)
        .nest("/webhooks", webhooks::routes())
        // MCP endpoint (token auth)
        .nest("/mcp", mcp::routes(state.clone()))
        // Provider management & admin-gated provider OAuth authorize
        .nest("/providers", admin_routes(state.clone()))
        // Global memories route (token auth)
        .nest("/memories", global_memories_routes(state.clone()))
        // User and group management (token auth)
        .nest("/users", users_routes(state.clone()))
        .nest("/groups", groups_routes(state.clone()))
        // Protected API routes
        .nest("/projects", protected_routes(state))
}

/// Protected routes that require authentication.
fn protected_routes(state: AppState) -> Router<AppState> {
    Router::<AppState>::new()
        // Project CRUD
        .merge(projects::routes(state.clone()))
        // Merge project members routes (use merge instead of nest for proper path param handling)
        .merge(projects::members_routes(state.clone()))
        // Merge project group members routes
        .merge(projects::group_members_routes(state.clone()))
        // Nested project resources
        .nest("/:project_id/memories", memories::routes(state.clone()))
        .nest("/:project_id/files", files::routes(state.clone()))
        .nest(
            "/:project_id/config",
            projects::config_routes(state.clone()),
        )
        // Search and context endpoints
        .merge(search::routes(state.clone()))
        // Apply token authentication to all protected routes
        .layer(axum::middleware::from_fn_with_state(state, require_token))
}

/// Admin routes that require authentication (token or session) AND the global
/// admin role. These routes manage system-wide settings like LLM and embedding
/// providers, which contain API keys and govern outbound LLM traffic. Without
/// the admin gate, any authenticated user could enumerate or replace provider
/// configurations -- a serious credential-leak and traffic-hijack vector.
pub fn admin_routes(state: AppState) -> Router<AppState> {
    use crate::middleware::{require_admin, require_auth};
    let standard_admin = Router::<AppState>::new()
        // Provider management (LLM and embedding providers)
        .merge(providers::routes())
        // Inner: enforce admin role (reads AuthUser set by require_auth)
        .layer(axum::middleware::from_fn(require_admin))
        // Outer: unified session/token auth that injects AuthUser
        .layer(axum::middleware::from_fn_with_state(state, require_auth));

    // Provider OAuth authorize is also admin-only, and additionally accepts
    // the query-parameter API key for browser-navigation redirects (matching
    // /auth/connect/:provider). The unused public /providers/oauth/callback
    // route has been removed (T-a3948ac0333c).
    standard_admin.merge(providers::oauth_authorize_routes())
}

/// Global memories routes (cross-project).
fn global_memories_routes(state: AppState) -> Router<AppState> {
    Router::<AppState>::new()
        .merge(memories::global_routes())
        .layer(axum::middleware::from_fn_with_state(state, require_token))
}

/// User management routes (authenticated users can list, admins can CRUD).
fn users_routes(state: AppState) -> Router<AppState> {
    let routes = Router::<AppState>::new()
        .merge(users::routes(state.clone()))
        .layer(axum::middleware::from_fn(
            crate::middleware::require_unscoped_auth,
        ));
    routes.layer(axum::middleware::from_fn_with_state(state, require_auth))
}

/// Group management routes (authenticated users can list, admins can CRUD).
fn groups_routes(state: AppState) -> Router<AppState> {
    let routes = Router::<AppState>::new()
        .merge(groups::routes(state.clone()))
        .layer(axum::middleware::from_fn(
            crate::middleware::require_unscoped_auth,
        ));
    routes.layer(axum::middleware::from_fn_with_state(state, require_auth))
}

/// Status routes (token auth required).
///
/// Uses `require_auth` (rather than `require_token`) so individual job
/// handlers can see the caller's `AuthUser` and apply per-job project access
/// checks. Token-only callers still work -- `require_auth` falls back to
/// token authentication and injects the same `AuthUser`.
fn status_routes(state: AppState) -> Router<AppState> {
    use crate::middleware::require_auth;
    Router::<AppState>::new()
        .merge(status::protected_routes())
        .layer(axum::middleware::from_fn_with_state(state, require_auth))
}

/// SSE events routes (token auth required).
fn events_routes(state: AppState) -> Router<AppState> {
    Router::<AppState>::new()
        .merge(events::routes())
        .layer(axum::middleware::from_fn_with_state(state, require_token))
}
