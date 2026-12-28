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
    can_see_raw_provider_detail: bool,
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
        can_see_raw_provider_detail: super::status::caller_sees_raw_provider_detail(
            auth.is_admin,
            Some(auth),
        ),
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

                    let event = sanitise_event_for_user(event, &stream_state.user);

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
/// - Global events (provider, health, heartbeat) are sent to all authenticated users
///   whose token is not project-scoped.
/// - Admin-only events (job logs) are only sent to unrestricted admins.
/// - Project-scoped events are only sent if the user has access to the project.
fn should_send_event(event: &FoldEvent, ctx: &SseUserContext) -> bool {
    // Admin-only events require an unrestricted admin.
    if event.is_admin_only() && !ctx.can_see_raw_provider_detail {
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

/// Strip raw provider names and upstream error text from SSE events for
/// non-admin callers and restricted tokens. Unrestricted admins receive the
/// original event unchanged.
fn sanitise_event_for_user(mut event: FoldEvent, ctx: &SseUserContext) -> FoldEvent {
    if ctx.can_see_raw_provider_detail {
        return event;
    }

    match &mut event {
        FoldEvent::JobFailed(e) => {
            e.error = crate::db::sanitise_job_error(&e.error, None);
        }
        FoldEvent::ProviderAvailable(e) | FoldEvent::ProviderUnavailable(e) => {
            e.provider_name.clear();
        }
        FoldEvent::HealthStatusChanged(e) => {
            let is_healthy = e.status.eq_ignore_ascii_case("healthy");
            let component = e.component.as_deref().map(str::to_ascii_lowercase);
            e.message = e.message.as_deref().map(|m| match component.as_deref() {
                Some("llm") => {
                    if is_healthy {
                        "LLM provider available".to_string()
                    } else {
                        crate::db::sanitise_llm_status_error(m)
                    }
                }
                Some("embeddings") | Some("embedding") => {
                    if is_healthy {
                        "Embedding provider available".to_string()
                    } else {
                        crate::db::sanitise_embedding_status_error(m)
                    }
                }
                Some("database") => {
                    if is_healthy {
                        "Database healthy".to_string()
                    } else {
                        "Database unavailable".to_string()
                    }
                }
                Some("qdrant") => {
                    if is_healthy {
                        "Qdrant healthy".to_string()
                    } else {
                        "Qdrant unavailable".to_string()
                    }
                }
                _ => crate::db::sanitise_job_error(m, None),
            });
        }
        _ => {}
    }

    event
}

/// Build the events router.
pub fn routes() -> Router<AppState> {
    Router::new().route("/", get(events_stream))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::events::{
        HealthEvent, HeartbeatEvent, JobFailedEvent, JobLogEvent, ProjectLifecycleEvent,
        ProviderEvent,
    };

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
            can_see_raw_provider_detail: false,
            project_ids: HashSet::from(["project-a".to_string()]),
        }
    }

    fn unrestricted_admin_context() -> SseUserContext {
        SseUserContext {
            is_admin: true,
            is_project_scoped: false,
            can_see_raw_provider_detail: true,
            project_ids: HashSet::new(),
        }
    }

    fn read_only_admin_context() -> SseUserContext {
        SseUserContext {
            is_admin: true,
            is_project_scoped: false,
            can_see_raw_provider_detail: false,
            project_ids: HashSet::new(),
        }
    }

    fn member_context() -> SseUserContext {
        SseUserContext {
            is_admin: false,
            is_project_scoped: false,
            can_see_raw_provider_detail: false,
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

    #[test]
    fn restricted_admin_tokens_cannot_receive_admin_only_job_logs() {
        let log_event = FoldEvent::JobLog(JobLogEvent {
            job_id: "job-1".to_string(),
            job_type: "index_repo".to_string(),
            project_id: Some("project-a".to_string()),
            project_name: Some("Project".to_string()),
            level: "error".to_string(),
            message: "raw provider error".to_string(),
            metadata: None,
            timestamp: "2026-12-27T00:00:00Z".to_string(),
        });

        assert!(should_send_event(&log_event, &unrestricted_admin_context()));
        assert!(!should_send_event(&log_event, &scoped_context(true)));
        assert!(!should_send_event(&log_event, &read_only_admin_context()));
        assert!(!should_send_event(&log_event, &member_context()));
    }

    #[test]
    fn sanitise_event_for_user_strips_provider_detail_for_non_admins_and_restricted_tokens() {
        let raw_job_failed = FoldEvent::JobFailed(JobFailedEvent {
            job_id: "job-1".to_string(),
            job_type: "index_repo".to_string(),
            project_id: Some("project-a".to_string()),
            project_name: Some("Project".to_string()),
            error: "LLM error: Provider returned 429 Too Many Requests: Gemini dunning decision is deny for billing account acme-org".to_string(),
            timestamp: "2026-12-27T00:00:00Z".to_string(),
        });
        let raw_provider_down = FoldEvent::ProviderUnavailable(ProviderEvent {
            provider_type: "llm".to_string(),
            provider_name: "acme-default-llm".to_string(),
            available: false,
            timestamp: "2026-12-27T00:00:00Z".to_string(),
        });
        let raw_provider_up = FoldEvent::ProviderAvailable(ProviderEvent {
            provider_type: "embedding".to_string(),
            provider_name: "gemini-primary".to_string(),
            available: true,
            timestamp: "2026-12-27T00:00:00Z".to_string(),
        });
        let raw_health = FoldEvent::HealthStatusChanged(HealthEvent {
            status: "degraded".to_string(),
            component: Some("embeddings".to_string()),
            message: Some(
                "Provider error: Gemini error (403): API key abc-secret revoked for acme-org"
                    .to_string(),
            ),
            timestamp: "2026-12-27T00:00:00Z".to_string(),
        });

        // Unrestricted admin receives every event verbatim.
        let admin = unrestricted_admin_context();
        let admin_failed =
            serde_json::to_value(sanitise_event_for_user(raw_job_failed.clone(), &admin)).unwrap();
        assert!(admin_failed["data"]["error"]
            .as_str()
            .unwrap()
            .contains("Gemini dunning decision is deny"));

        let admin_provider =
            serde_json::to_value(sanitise_event_for_user(raw_provider_down.clone(), &admin))
                .unwrap();
        assert_eq!(admin_provider["data"]["provider_name"], "acme-default-llm");

        let admin_health =
            serde_json::to_value(sanitise_event_for_user(raw_health.clone(), &admin)).unwrap();
        assert!(admin_health["data"]["message"]
            .as_str()
            .unwrap()
            .contains("abc-secret"));

        // Members, read-only admins, and scoped admins get sanitised errors
        // and no `provider_name` field in JSON.
        for ctx in [
            member_context(),
            read_only_admin_context(),
            scoped_context(true),
        ] {
            let failed =
                serde_json::to_value(sanitise_event_for_user(raw_job_failed.clone(), &ctx))
                    .unwrap();
            assert_eq!(
                failed["data"]["error"],
                "LLM provider returned 429 (rate limited)"
            );

            for ev in [raw_provider_down.clone(), raw_provider_up.clone()] {
                let val = serde_json::to_value(sanitise_event_for_user(ev, &ctx)).unwrap();
                assert!(
                    val["data"].get("provider_name").is_none(),
                    "provider_name must be omitted: {val}"
                );
                assert!(val["data"]["provider_type"].is_string());
            }

            let health =
                serde_json::to_value(sanitise_event_for_user(raw_health.clone(), &ctx)).unwrap();
            assert_eq!(
                health["data"]["message"],
                "Embedding provider returned 403 (authentication failed)"
            );
        }

        // Health events whose message lacks an HTTP status code or built-in
        // vendor name still sanitise cleanly using `component`.
        let member = member_context();
        let custom_llm_health = FoldEvent::HealthStatusChanged(HealthEvent {
            status: "degraded".to_string(),
            component: Some("llm".to_string()),
            message: Some(
                "Account acme-billing-42 on team-proxy rejected credential".to_string(),
            ),
            timestamp: "2026-12-27T00:00:00Z".to_string(),
        });
        let custom_llm_val =
            serde_json::to_value(sanitise_event_for_user(custom_llm_health, &member)).unwrap();
        assert_eq!(custom_llm_val["data"]["message"], "LLM provider error");

        let custom_emb_health = FoldEvent::HealthStatusChanged(HealthEvent {
            status: "degraded".to_string(),
            component: Some("embeddings".to_string()),
            message: Some(
                "Incorrect API key provided for org-acme-99 on custom-emb".to_string(),
            ),
            timestamp: "2026-12-27T00:00:00Z".to_string(),
        });
        let custom_emb_val =
            serde_json::to_value(sanitise_event_for_user(custom_emb_health, &member)).unwrap();
        assert_eq!(
            custom_emb_val["data"]["message"],
            "Embedding provider authentication failed"
        );

        let qdrant_health = FoldEvent::HealthStatusChanged(HealthEvent {
            status: "unhealthy".to_string(),
            component: Some("qdrant".to_string()),
            message: Some("connection refused to http://10.0.0.5:6334".to_string()),
            timestamp: "2026-12-27T00:00:00Z".to_string(),
        });
        let qdrant_val =
            serde_json::to_value(sanitise_event_for_user(qdrant_health, &member)).unwrap();
        assert_eq!(qdrant_val["data"]["message"], "Qdrant unavailable");

        let db_healthy = FoldEvent::HealthStatusChanged(HealthEvent {
            status: "healthy".to_string(),
            component: Some("database".to_string()),
            message: Some("sqlite /var/lib/fold/db.sqlite reconnected".to_string()),
            timestamp: "2026-12-27T00:00:00Z".to_string(),
        });
        let db_val = serde_json::to_value(sanitise_event_for_user(db_healthy, &member)).unwrap();
        assert_eq!(db_val["data"]["message"], "Database healthy");
    }
}
