//! Fold - Holographic Memory System
//!
//! A semantic knowledge storage system for development teams with git integration
//! and multi-provider LLM support.

use std::future::IntoFuture;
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

/// How long shutdown waits for open HTTP connections after the job yield
/// before exiting anyway (issue #49). Most requests finish within
/// milliseconds. What outlives the window is cut: the keep-alive SSE streams
/// on /events and the MCP stream, which never end on their own and would
/// otherwise hold the process past Docker's ten-second grace, and any
/// request still running, whose client sees a dropped connection as it
/// would on any restart.
const SHUTDOWN_DRAIN: std::time::Duration = std::time::Duration::from_secs(3);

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
                .unwrap_or_else(|_| config::DEFAULT_RUST_LOG.into()),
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

    // Apply startup admin key settings (refusing known-public keys without failing boot)
    db::apply_startup_admin_keys(
        &state.db,
        config.auth.admin_api_key.as_deref(),
        config.auth.bootstrap_token.as_deref(),
    )
    .await?;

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
        state.events.clone(),
        config.storage.repos_path.clone().into(),
        state.index_guard.clone(),
    );
    let job_worker_handle = job_worker.start().await;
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

    // Delete finished jobs and their logs past their retention age
    db::start_job_history_cleanup(
        state.db.clone(),
        state.embeddings.background_write_gate(),
        config.job_history,
    );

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

    // One-time prune of file rows the indexing rules now refuse: rows
    // stored before the gate existed, such as a `.env` read through a link
    // or a file under a `.foldignore`. Reads already leave such rows out;
    // this removes them, as each project's next full pass would. Guarded by
    // a maintenance flag; on failure the flag stays unset and the prune
    // retries on the next startup.
    {
        let memory = state.memory.clone();
        let db = state.db.clone();
        tokio::spawn(async move {
            const FLAG: &str = "prune_refused_file_rows_v1";
            match db::maintenance_flag_done(&db, FLAG).await {
                Ok(true) => {}
                Ok(false) => match memory.prune_refused_file_rows().await {
                    Ok(pruned) => {
                        if let Err(e) = db::set_maintenance_flag(&db, FLAG).await {
                            tracing::warn!(error = %e, "Failed to record refused-row prune flag");
                        } else {
                            tracing::info!(pruned, "Refused file-row prune complete");
                        }
                    }
                    Err(e) => tracing::warn!(
                        error = %e,
                        "Refused file-row prune incomplete; will retry on next startup"
                    ),
                },
                Err(e) => tracing::warn!(error = %e, "Failed to check maintenance flag"),
            }
        });
    }

    // Startup scan for memories whose vector never reached Qdrant (issue
    // #39 damage). The scan is read-only; the repair runs as a visible
    // `heal_embeddings` job per affected project that rebuilds vectors in
    // place from stored content, without the summariser (issue #42). The
    // run-once flag is set only after every job is queued. Set
    // FOLD_HEAL_ON_STARTUP=false to skip the scan and trigger heals by hand
    // with POST /projects/:id/heal.
    let heal_on_startup = std::env::var("FOLD_HEAL_ON_STARTUP")
        .map(|v| v.trim().to_lowercase() != "false")
        .unwrap_or(true);
    if heal_on_startup {
        let memory = state.memory.clone();
        let db = state.db.clone();
        let guard = state.index_guard.clone();
        tokio::spawn(async move {
            const FLAG: &str = "heal_missing_embeddings_v1";
            match db::maintenance_flag_done(&db, FLAG).await {
                Ok(true) => {}
                Ok(false) => match memory.scan_missing_embeddings().await {
                    Ok(scans) => {
                        // Issue #54: ask once, for the whole sweep, before
                        // queuing anything. A heal against a provider that
                        // has been failing for months is how one tenant
                        // ended up re-embedding 9,206 files. On a refusal
                        // the run-once flag stays UNSET (the branch below
                        // only stamps it on success), so a later boot,
                        // with a working provider, tries again.
                        let rows: u64 = scans.iter().map(|s| s.missing_rows).sum();
                        if !scans.is_empty() {
                            let verdict = guard
                                .check(services::GuardRequest::self_initiated(
                                    services::IndexPath::StartupHeal,
                                    services::ScopeEstimate::Rows { rows },
                                    services::ProviderNeeds::Embedding,
                                ))
                                .await;
                            if let Some(reason) = verdict.refusal() {
                                tracing::warn!(
                                    projects = scans.len(),
                                    rows,
                                    code = reason.code.as_str(),
                                    "Embedding heal: queuing nothing because {}. The run-once flag stays unset, so a later startup retries",
                                    reason.detail
                                );
                                return;
                            }
                        }

                        let mut queued = 0usize;
                        let mut failed = 0usize;
                        for scan in &scans {
                            tracing::info!(
                                project = %scan.slug,
                                missing_rows = scan.missing_rows,
                                files_affected = scan.files_affected,
                                total_rows = scan.total_rows,
                                "Embedding heal: rows without a vector; queuing in-place heal job"
                            );
                            let job =
                                db::CreateJob::new(models::new_id(), db::JobType::HealEmbeddings)
                                    .with_project(scan.project_id.clone())
                                    .with_total_items(scan.missing_rows as i32)
                                    .with_payload(serde_json::json!({
                                        "missing_rows": scan.missing_rows,
                                        "files_affected": scan.files_affected,
                                        "total_rows": scan.total_rows,
                                        "mode": "in_place",
                                        "requested_via": "startup_scan",
                                    }));
                            match db::create_project_job_deduplicated(&db, job).await {
                                Ok(_) => queued += 1,
                                Err(e) => {
                                    failed += 1;
                                    tracing::warn!(
                                        project = %scan.slug,
                                        error = %e,
                                        "Embedding heal: failed to queue heal job"
                                    );
                                }
                            }
                        }
                        if failed > 0 {
                            tracing::warn!(
                                queued,
                                failed,
                                "Embedding heal: some heal jobs could not be queued; will retry on next startup"
                            );
                        } else if let Err(e) = db::set_maintenance_flag(&db, FLAG).await {
                            tracing::warn!(error = %e, "Failed to record embedding heal flag");
                        } else if scans.is_empty() {
                            tracing::info!("Embedding heal: no memories without vectors found");
                        } else {
                            tracing::info!(
                                projects = scans.len(),
                                rows = scans.iter().map(|s| s.missing_rows).sum::<u64>(),
                                "Embedding heal: queued in-place heal jobs (embeddings only, no LLM)"
                            );
                        }
                    }
                    Err(e) => tracing::warn!(
                        error = %e,
                        "Embedding heal scan failed; will retry on next startup"
                    ),
                },
                Err(e) => tracing::warn!(error = %e, "Failed to check maintenance flag"),
            }
        });
    } else {
        tracing::info!("Startup embedding heal disabled (FOLD_HEAL_ON_STARTUP=false)");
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

    // Start HTTP server. SIGTERM and Ctrl-C stop the listener gracefully
    // after the job worker has returned its running jobs to the queue
    // (issue #49). The drain of open connections is bounded by
    // SHUTDOWN_DRAIN: axum waits for every connection to finish, and the
    // keep-alive SSE streams never do, so with one such client attached the
    // server would otherwise never finish stopping.
    let (signalled_tx, signalled_rx) = tokio::sync::oneshot::channel::<()>();
    let serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal(job_worker_handle).await;
        let _ = signalled_tx.send(());
    })
    .into_future();
    let drain_deadline = async move {
        if signalled_rx.await.is_err() {
            // The sender is dropped without a signal only when serve has
            // already ended on its own; let that branch win.
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(SHUTDOWN_DRAIN).await;
    };
    tokio::select! {
        result = serve => match result {
            Ok(()) => tracing::info!("Fold server stopped"),
            Err(e) => {
                // Exit rather than return the error: returning would drop
                // the runtime and wait on in-flight blocking work, the very
                // wait this shutdown path exists to avoid.
                tracing::error!(error = %e, "Fold server stopped with an error");
                std::process::exit(1);
            }
        },
        _ = drain_deadline => {
            let (events, mcp) = api::sse::open_streams();
            tracing::warn!(
                drain_secs = SHUTDOWN_DRAIN.as_secs(),
                open_events_streams = events,
                open_mcp_streams = mcp,
                "Drain window elapsed with connections still open; stopping anyway (cutting {} /events stream(s) and {} MCP stream(s); any other request still running is cut too)",
                events,
                mcp
            );
        }
    }

    // Exit here instead of returning. Returning drops the tokio runtime,
    // and that drop blocks until every in-flight spawn_blocking task has
    // returned; chunking a large file runs there for tens of seconds,
    // longer than the ten-second grace Docker and Kubernetes allow before
    // SIGKILL. Measured on 0.5.62: the yield committed and the line above
    // logged 4 ms after SIGTERM, then the process sat on a 23 s chunk until
    // dockerd force-killed it at 10 s (exit 137).
    //
    // Exiting without running destructors is safe at this point because
    // nothing is left to save: the job yield is a committed SQLite write;
    // the in-flight chunk belongs to an attempt whose lock is gone, so its
    // result would be discarded anyway; in-flight requests have had the
    // drain window; and tracing writes synchronously to stdout, which
    // process::exit flushes. No component buffers writes in memory.
    //
    // Cutting SSE streams that outlived the window loses nothing either:
    // they are broadcast fan-outs, the only server-side state behind them
    // is the in-memory MCP session map that any restart discards, and both
    // the UI EventSource and MCP clients reconnect on their own, so a cut
    // costs one reconnect. A request cut mid-flight sees a dropped
    // connection, as it would on any restart.
    std::process::exit(0);
}

/// Resolve on SIGTERM or Ctrl-C, after returning this worker's running
/// jobs to the queue (issue #49).
///
/// Docker and Kubernetes give a stopping container about ten seconds
/// before they force-kill it. Before this, fold ignored the signal while a
/// large file was chunking, was killed mid-pass, and the orphaned attempt
/// came back as a retry that re-spent the summariser and had lost its
/// failure markers. The yield is a single UPDATE, the listener then stops
/// accepting and in-flight requests get SHUTDOWN_DRAIN to finish, and main
/// then exits the process directly rather than waiting for the runtime to
/// drain its blocking pool (see the comment at the end of main). The
/// process is gone within the drain window whatever a chunker or an SSE
/// client is doing, and the next worker resumes the same jobs.
async fn shutdown_signal(job_worker: services::JobWorkerHandle) {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::warn!(error = %e, "Cannot listen for Ctrl-C");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "Cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("Ctrl-C received, shutting down"),
        _ = terminate => tracing::info!("SIGTERM received, shutting down"),
    }

    let yielded = job_worker.shutdown().await;
    tracing::info!(yielded, "Job worker stopped; finishing in-flight requests");
}
