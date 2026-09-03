//! Fold - Holographic Memory System
//!
//! A semantic knowledge storage system for development teams with git integration
//! and multi-provider LLM support.

use std::net::SocketAddr;

use axum::Router;
use tokio::net::TcpListener;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

mod api;
mod config;
mod db;
mod error;
mod middleware;
mod models;
mod services;
mod state;
mod util;

pub use config::config;
pub use error::{Error, Result};
pub use state::AppState;

#[tokio::main]
async fn main() -> Result<()> {
    // Create event broadcaster early so it can be used by tracing layer
    let events = std::sync::Arc::new(services::EventBroadcaster::new());

    // Initialize tracing with SSE layer for real-time log streaming
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "fold=debug,tower_http=debug".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .with(services::SseTracingLayer::new(events.clone()))
        .init();

    // Load configuration
    let config = config::init();
    tracing::info!(
        "Starting Fold server on {}:{}",
        config.server.host,
        config.server.port
    );
    tracing::info!(
        cgroup_memory_limit_bytes = config::cgroup_memory_limit_bytes().unwrap_or(0),
        low_memory_profile = config::use_low_memory_profile(),
        global_file_slots = config.indexing.concurrency_limit,
        max_concurrent_indexing_jobs = config.indexing.max_concurrent_indexing,
        global_summary_slots = config.indexing.chunk_summary_concurrency,
        file_watcher_enabled = config.indexing.file_watcher_enabled,
        "Indexing configuration loaded"
    );

    // Initialize application state with the pre-created event broadcaster
    let state = AppState::new_with_events(events).await?;
    tracing::info!("Application state initialized");

    // Provision injected admin API key if configured
    if let Some(ref admin_key) = config.auth.admin_api_key {
        db::ensure_admin_api_key(&state.db, admin_key).await?;
    }

    // Initialize startup time for uptime tracking
    api::status::init_startup_time();

    // Start background job worker
    let commit_indexer =
        services::CommitIndexerService::new(state.db.clone(), state.memory.clone());
    let job_worker = services::JobWorker::new(
        state.db.clone(),
        state.memory.clone(),
        commit_indexer,
        state.github.clone(),
        state.git_local.clone(),
        state.indexer.clone(),
        state.llm.clone(),
        state.embeddings.clone(),
        state.events.clone(),
        config.storage.repos_path.clone().into(),
    );
    let _job_worker_handle = job_worker.start().await;
    tracing::info!("Background job worker started");

    // Start file watcher for local projects (unless disabled for network filesystems)
    if config.indexing.file_watcher_enabled {
        let file_watcher = services::FileWatcher::new(state.db.clone(), state.events.clone());
        let _file_watcher_handle = file_watcher.start().await;
        tracing::info!("File watcher started for local projects");
    } else {
        tracing::info!(
            "File watcher disabled (FILE_WATCHER_ENABLED=false or \
             FOLD_FILE_WATCHER_ENABLED=false). \
             Use POST /projects/:id/notify-changes to push file changes externally."
        );
    }

    // Start MCP session cleanup task
    api::mcp::start_session_cleanup();
    tracing::debug!("MCP session cleanup task started");

    // One-time healing sweep (issue #37): remove Qdrant vectors mistakenly
    // created for indexer skip markers. Guarded by a maintenance flag so it
    // runs exactly once; if it fails (e.g. Qdrant unreachable) the flag
    // stays unset and the sweep retries on the next startup.
    {
        let memory = state.memory.clone();
        let db = state.db.clone();
        tokio::spawn(async move {
            const FLAG: &str = "purge_skip_marker_vectors_v1";
            match db::maintenance_flag_done(&db, FLAG).await {
                Ok(true) => {}
                Ok(false) => match memory.purge_skip_marker_vectors().await {
                    Ok(purged) => {
                        if let Err(e) = db::set_maintenance_flag(&db, FLAG).await {
                            tracing::warn!(error = %e, "Failed to record skip-marker purge flag");
                        } else {
                            tracing::info!(purged, "Skip-marker vector purge complete");
                        }
                    }
                    Err(e) => tracing::warn!(
                        error = %e,
                        "Skip-marker vector purge incomplete; will retry on next startup"
                    ),
                },
                Err(e) => tracing::warn!(error = %e, "Failed to check maintenance flag"),
            }
        });
    }

    // One-time healing sweep (issue #39): reconcile memories whose SQLite
    // row exists but whose vector never reached Qdrant (embedding provider
    // outage during indexing, before writes were made atomic). File rows are
    // cleared and their projects queued for reindex; agent/git rows are
    // re-embedded in place. Same flag semantics as the sweep above: failure
    // (Qdrant or provider unreachable) leaves the flag unset for a retry on
    // the next startup.
    {
        let memory = state.memory.clone();
        let db = state.db.clone();
        tokio::spawn(async move {
            const FLAG: &str = "heal_missing_embeddings_v1";
            match db::maintenance_flag_done(&db, FLAG).await {
                Ok(true) => {}
                Ok(false) => match memory.heal_missing_embeddings().await {
                    Ok(report) => {
                        if let Err(e) = db::set_maintenance_flag(&db, FLAG).await {
                            tracing::warn!(error = %e, "Failed to record embedding heal flag");
                        } else if report.projects_affected == 0 {
                            tracing::info!("Embedding heal: no unsearchable memories found");
                        } else {
                            tracing::info!(
                                projects = report.projects_affected,
                                files_cleared = report.files_cleared,
                                reembedded = report.memories_reembedded,
                                reindex_jobs = report.reindex_jobs_queued,
                                "Embedding heal complete"
                            );
                        }
                    }
                    Err(e) => tracing::warn!(
                        error = %e,
                        "Embedding heal incomplete; will retry on next startup"
                    ),
                },
                Err(e) => tracing::warn!(error = %e, "Failed to check maintenance flag"),
            }
        });
    }

    // Build router
    let app = Router::new()
        .merge(api::routes(state.clone()))
        .layer(TraceLayer::new_for_http())
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any),
        )
        .with_state(state);

    // Start server
    let addr: SocketAddr = format!("{}:{}", config.server.host, config.server.port)
        .parse()
        .expect("Invalid address");

    let listener = TcpListener::bind(addr).await?;
    tracing::info!("Listening on {}", addr);
    tracing::info!("========================================");
    tracing::info!("  FOLD SERVER STARTED SUCCESSFULLY");
    tracing::info!("  Ready to accept connections on {}", addr);
    tracing::info!("========================================");

    // Check if TLS is configured
    if let (Some(cert_path), Some(key_path)) =
        (&config.server.tls_cert_path, &config.server.tls_key_path)
    {
        tracing::warn!(
            "TLS configuration found ({}, {}) but is not yet implemented",
            cert_path,
            key_path
        );
        tracing::info!("Running on HTTP (not HTTPS)");
    }

    // Start HTTP server
    axum::serve(listener, app).await?;

    Ok(())
}
