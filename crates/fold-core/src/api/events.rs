//! Server-Sent Events (SSE) endpoint for real-time notifications.
//!
//! Provides a secure, filtered event stream for authenticated clients.
//! Events are filtered based on user's project membership and role.
//! Admin-only events (like job logs) require admin privileges.

use std::collections::HashSet;
use std::convert::Infallible;
use std::time::Duration;

use axum::{
    extract::State,
    response::sse::{Event, KeepAlive, Sse},
    routing::get,
    Extension, Router,
};
use futures::stream::{self, Stream, StreamExt};
use tokio::time::{Instant, Interval, MissedTickBehavior};
use tokio_stream::wrappers::BroadcastStream;
use tracing::{debug, warn};

use crate::middleware::{validate_token_public, AuthContext};
use crate::services::events::FoldEvent;
use crate::services::PermissionService;
use crate::AppState;

/// Maximum time an open stream may retain stale token or membership authority.
const AUTHORITY_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// User context for SSE filtering.
struct SseUserContext {
    is_admin: bool,
    is_project_scoped: bool,
    project_ids: HashSet<String>,
}

/// Mutable state carried by the SSE stream between emitted events.
struct SseStreamState {
    app: AppState,
    auth: AuthContext,
    user: SseUserContext,
    receiver: BroadcastStream<FoldEvent>,
    authority_refresh: Interval,
}

/// Build the current event-filtering authority for a validated token.
async fn load_sse_user_context(
    state: &AppState,
    auth: &AuthContext,
) -> crate::Result<SseUserContext> {
    let project_ids = if auth.is_admin {
        // An administrator's owner authority already covers every project. A
        // scoped administrator still receives only IDs named by the token.
        auth.project_ids
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect()
    } else {
        let permission_service = PermissionService::new(state.db.clone());
        permission_service
            .get_accessible_projects(&auth.user_id, "member")
            .await?
            .into_iter()
            .filter(|project_id| auth.allows_project(project_id))
            .collect()
    };

    Ok(SseUserContext {
        is_admin: auth.is_admin,
        is_project_scoped: auth.is_project_scoped(),
        project_ids,
    })
}

/// Refresh token validity and live project authority for an open stream.
///
/// Any failure closes the stream. This is deliberately fail-closed: retaining
/// stale access after revocation, expiry, or a membership change is worse than
/// asking a client to reconnect after a transient database error.
async fn refresh_sse_authority(stream_state: &mut SseStreamState) -> bool {
    let fresh_auth =
        match validate_token_public(&stream_state.app, &stream_state.auth.raw_token).await {
            Ok(auth) => auth,
            Err(error) => {
                debug!(
                    token_id = %stream_state.auth.token_id,
                    user_id = %stream_state.auth.user_id,
                    error = %error,
                    "Closing SSE stream because its token is no longer valid"
                );
                return false;
            }
        };

    let fresh_user = match load_sse_user_context(&stream_state.app, &fresh_auth).await {
        Ok(user) => user,
        Err(error) => {
            warn!(
                token_id = %fresh_auth.token_id,
                user_id = %fresh_auth.user_id,
                error = %error,
                "Closing SSE stream after authority refresh failed"
            );
            return false;
        }
    };

    stream_state.auth = fresh_auth;
    stream_state.user = fresh_user;
    true
}

/// SSE endpoint handler for real-time events.
///
/// Requires token authentication. Events are filtered to only include
/// events for projects the user has access to, plus global events
/// like provider availability and health status.
/// Admin-only events (job logs) are only sent to admin users.
pub async fn events_stream(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
) -> crate::Result<Sse<impl Stream<Item = std::result::Result<Event, Infallible>>>> {
    let user_ctx = load_sse_user_context(&state, &auth).await?;

    debug!(
        user_id = %auth.user_id,
        is_admin = auth.is_admin,
        project_count = user_ctx.project_ids.len(),
        "SSE connection established"
    );

    let receiver = BroadcastStream::new(state.events.subscribe());
    let mut authority_refresh = tokio::time::interval_at(
        Instant::now() + AUTHORITY_REFRESH_INTERVAL,
        AUTHORITY_REFRESH_INTERVAL,
    );
    authority_refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let stream_state = SseStreamState {
        app: state,
        auth,
        user: user_ctx,
        receiver,
        authority_refresh,
    };

    // The timer runs even when no events are broadcast, so revocation and
    // membership changes terminate or narrow an idle connection as well.
    let event_stream = stream::unfold(stream_state, |mut stream_state| async move {
        loop {
            tokio::select! {
                biased;

                _ = stream_state.authority_refresh.tick() => {
                    if !refresh_sse_authority(&mut stream_state).await {
                        return None;
                    }
                }
                result = stream_state.receiver.next() => {
                    let event = match result {
                        Some(Ok(event)) => event,
                        Some(Err(
                            tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(count),
                        )) => {
                            warn!(count, "SSE stream lagged, events dropped");
                            continue;
                        }
                        None => return None,
                    };

                    if !should_send_event(&event, &stream_state.user) {
                        continue;
                    }

                    let json = match serde_json::to_string(&event) {
                        Ok(json) => json,
                        Err(error) => {
                            warn!(error = %error, "Failed to serialize SSE event");
                            continue;
                        }
                    };
                    let item: std::result::Result<Event, Infallible> = Ok(
                        Event::default().event(event.event_type()).data(json),
                    );
                    return Some((item, stream_state));
                }
            }
        }
    });

    // Count the stream while it is open, so shutdown can say what it cuts
    // (issue #49). The guard lives in the closure and drops with the stream.
    let tracked = super::sse::OpenStream::track(&super::sse::OPEN_EVENTS_STREAMS);
    let event_stream = event_stream.inspect(move |_| {
        let _ = &tracked;
    });

    // Configure SSE with keepalive
    Ok(Sse::new(event_stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(30))
            .text("heartbeat"),
    ))
}

/// Check if an event should be sent to a user based on project access and role.
///
/// - Global events (provider, health, heartbeat) are sent to all authenticated users.
/// - Admin-only events (job logs) are only sent to admin users.
/// - Project-scoped events are only sent if the user has access to the project.
fn should_send_event(event: &FoldEvent, ctx: &SseUserContext) -> bool {
    // Admin-only events require admin privileges
    if event.is_admin_only() && !ctx.is_admin {
        return false;
    }

    // Project-scoped credentials only receive the protocol heartbeat from the
    // global stream. Provider and system-health events can carry implementation
    // details that are outside a project credential's authority.
    if event.is_global() {
        return !ctx.is_project_scoped || matches!(event, FoldEvent::Heartbeat(_));
    }

    // For project-scoped events, check if user has access
    match event.project_id() {
        Some(project_id) => {
            (!ctx.is_project_scoped && ctx.is_admin) || ctx.project_ids.contains(project_id)
        }
        // Projectless job events are system-level, not public global events.
        None => ctx.is_admin && !ctx.is_project_scoped,
    }
}

/// Build the events router.
pub fn routes() -> Router<AppState> {
    Router::new().route("/", get(events_stream))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::events::{HeartbeatEvent, ProjectLifecycleEvent, ProviderEvent};

    fn project_event(project_id: &str) -> FoldEvent {
        FoldEvent::ProjectCreated(ProjectLifecycleEvent {
            project_id: project_id.to_string(),
            project_name: "Project".to_string(),
            provider: "local".to_string(),
            root_path: None,
            timestamp: "2026-07-30T00:00:00Z".to_string(),
        })
    }

    fn scoped_context(is_admin: bool) -> SseUserContext {
        SseUserContext {
            is_admin,
            is_project_scoped: true,
            project_ids: HashSet::from(["project-a".to_string()]),
        }
    }

    #[test]
    fn refreshed_project_set_removes_previous_event_access() {
        let event = project_event("project-a");
        let mut context = scoped_context(false);
        assert!(should_send_event(&event, &context));

        // Simulates a successful authority refresh after membership removal.
        context.project_ids.clear();
        assert!(!should_send_event(&event, &context));
    }

    #[test]
    fn scoped_admin_cannot_bypass_project_or_global_event_scope() {
        let context = scoped_context(true);
        assert!(!should_send_event(&project_event("project-b"), &context));

        let provider_event = FoldEvent::ProviderAvailable(ProviderEvent {
            provider_type: "llm".to_string(),
            provider_name: "provider".to_string(),
            available: true,
            timestamp: "2026-07-30T00:00:00Z".to_string(),
        });
        assert!(!should_send_event(&provider_event, &context));

        let heartbeat = FoldEvent::Heartbeat(HeartbeatEvent::now());
        assert!(should_send_event(&heartbeat, &context));
    }
}
