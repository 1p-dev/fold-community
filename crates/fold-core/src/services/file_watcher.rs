//! File system watcher for local projects.
//!
//! Monitors local project directories for file changes using the `notify` crate.
//! When files are created, modified, or deleted, the watcher:
//! 1. Logs changes via structured tracing
//! 2. Emits SSE events for real-time UI feedback
//! 3. Creates IndexRepo jobs so only the changed files are re-indexed
//!
//! The watcher debounces rapid changes (5-second sliding window) to avoid
//! creating excessive jobs during editor save cycles or build output.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use glob::Pattern;
use notify::{
    event::{ModifyKind, RenameMode},
    Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
};
use tokio::sync::{mpsc, RwLock};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use crate::db::{self, DbPool};
use crate::services::EventBroadcaster;

/// Debounce window: batch changes for this long before creating a job.
const DEBOUNCE_SECS: u64 = 5;

/// Normalised file system event sent from the notify callback.
struct WatchEvent {
    project_id: String,
    kind: WatchEventKind,
    /// Relative path from project root (forward slashes).
    path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchEventKind {
    Created,
    Modified,
    Deleted,
}

/// Holds a live watcher and its associated project metadata.
struct WatcherHandle {
    _watcher: RecommendedWatcher,
    _root_path: PathBuf,
}

/// Pending batch of file changes awaiting debounce completion.
struct PendingBatch {
    project_id: String,
    project_name: String,
    created: Vec<String>,
    modified: Vec<String>,
    deleted: Vec<String>,
    deadline: tokio::time::Instant,
}

impl PendingBatch {
    fn new(project_id: String, project_name: String) -> Self {
        Self {
            project_id,
            project_name,
            created: Vec::new(),
            modified: Vec::new(),
            deleted: Vec::new(),
            deadline: tokio::time::Instant::now() + Duration::from_secs(DEBOUNCE_SECS),
        }
    }

    fn is_empty(&self) -> bool {
        self.created.is_empty() && self.modified.is_empty() && self.deleted.is_empty()
    }

    /// Collapse events per file to a single net effect.
    ///
    /// Rules:
    /// - Created + Deleted in the same window → no-op (transient file, e.g. renamed away)
    /// - Modified + Deleted → Deleted (file is gone)
    /// - Created + Modified → Created (new file, content changes are irrelevant)
    fn dedup(&mut self) {
        use std::collections::HashMap;

        self.created.sort();
        self.created.dedup();
        self.modified.sort();
        self.modified.dedup();
        self.deleted.sort();
        self.deleted.dedup();

        // Build a per-file event set: (created, modified, deleted)
        let mut seen: HashMap<String, (bool, bool, bool)> = HashMap::new();
        for p in self.created.drain(..) {
            seen.entry(p).or_default().0 = true;
        }
        for p in self.modified.drain(..) {
            seen.entry(p).or_default().1 = true;
        }
        for p in self.deleted.drain(..) {
            seen.entry(p).or_default().2 = true;
        }

        for (path, (created, _modified, deleted)) in seen {
            match (created, deleted) {
                // Created and deleted in same window → no-op (transient, e.g. renamed away)
                (true, true) => {}
                // Created (maybe also modified) but not deleted → new file
                (true, false) => self.created.push(path),
                // Deleted but not created → file was removed (prior modifications don't matter)
                (false, true) => self.deleted.push(path),
                // Modified only → changed file
                (false, false) => self.modified.push(path),
            }
        }
    }
}

/// Shared state for the file watcher service.
struct FileWatcherInner {
    db: DbPool,
    events: Arc<EventBroadcaster>,
    watchers: RwLock<HashMap<String, WatcherHandle>>,
    event_tx: mpsc::UnboundedSender<WatchEvent>,
}

/// File system watcher service for local projects.
///
/// Spawns background tasks that:
/// - Watch all existing local project directories on startup
/// - Listen for ProjectCreated/ProjectDeleted events to dynamically add/remove watchers
/// - Batch and debounce file changes, then create IndexRepo jobs
pub struct FileWatcher {
    inner: Arc<FileWatcherInner>,
    event_rx: Option<mpsc::UnboundedReceiver<WatchEvent>>,
}

impl FileWatcher {
    /// Create a new file watcher service.
    pub fn new(db: DbPool, events: Arc<EventBroadcaster>) -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        Self {
            inner: Arc::new(FileWatcherInner {
                db,
                events,
                watchers: RwLock::new(HashMap::new()),
                event_tx,
            }),
            event_rx: Some(event_rx),
        }
    }

    /// Start the file watcher service.
    ///
    /// Queries all local projects, starts watching each directory, and spawns
    /// background tasks for event processing and project lifecycle listening.
    pub async fn start(mut self) -> JoinHandle<()> {
        // Watch all existing local projects
        match db::list_projects(&self.inner.db).await {
            Ok(projects) => {
                let local_projects: Vec<_> =
                    projects.into_iter().filter(|p| p.is_local()).collect();
                info!(
                    count = local_projects.len(),
                    "Found local projects to watch"
                );

                for project in &local_projects {
                    Self::watch_project_inner(&self.inner, project).await;
                }
            }
            Err(e) => {
                error!(error = %e, "Failed to load projects for file watching");
            }
        }

        let event_rx = self
            .event_rx
            .take()
            .expect("FileWatcher::start called twice");

        let inner = self.inner.clone();
        tokio::spawn(async move {
            // Run the event processing loop and lifecycle listener concurrently
            let inner2 = inner.clone();
            let event_loop = tokio::spawn(Self::run_event_loop(inner.clone(), event_rx));
            let lifecycle_loop = tokio::spawn(Self::run_lifecycle_listener(inner2));

            tokio::select! {
                r = event_loop => {
                    if let Err(e) = r {
                        error!(error = %e, "File watcher event loop panicked");
                    }
                }
                r = lifecycle_loop => {
                    if let Err(e) = r {
                        error!(error = %e, "File watcher lifecycle listener panicked");
                    }
                }
            }
        })
    }

    /// Check if any directory from the file's parent up to (and including) root
    /// contains a `.foldignore` marker file.
    fn has_foldignore_ancestor(path: &std::path::Path, root: &std::path::Path) -> bool {
        let mut dir = path.parent();
        while let Some(d) = dir {
            if d.join(".foldignore").exists() {
                return true;
            }
            if d == root {
                break;
            }
            dir = d.parent();
        }
        false
    }

    /// Start watching a project directory.
    async fn watch_project_inner(inner: &Arc<FileWatcherInner>, project: &db::Project) {
        let root = PathBuf::from(&project.root_path);

        if !root.exists() {
            warn!(
                project_id = %project.id,
                project_name = %project.name,
                root_path = %project.root_path,
                "Cannot watch project: directory does not exist"
            );
            return;
        }

        // Compile ignore patterns for filtering. Uses the effective set
        // (safety ignores + user excludes) so watcher events match what the
        // indexer would accept (#52).
        let ignore_patterns: Vec<Pattern> = project
            .effective_ignore_patterns()
            .iter()
            .filter_map(|p| Pattern::new(p).ok())
            .collect();

        // Compile index patterns for filtering (only watch files we'd actually index)
        let index_pattern_strings = project.index_patterns_vec();
        let index_patterns: Vec<Pattern> = index_pattern_strings
            .iter()
            .filter_map(|p| Pattern::new(p).ok())
            .collect();

        let project_id = project.id.clone();
        let root_for_callback = root.clone();
        let tx = inner.event_tx.clone();

        // Create the notify watcher with a callback that bridges into our async channel
        let watcher_result =
            notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
                match res {
                    Ok(event) => {
                        // Helper: filter a path and send a WatchEvent if it passes.
                        let send_event = |path: &std::path::Path, kind: WatchEventKind| {
                            let rel = match path.strip_prefix(&root_for_callback) {
                                Ok(r) => r,
                                Err(_) => return,
                            };
                            let rel_str = rel.to_string_lossy().replace('\\', "/");
                            if path.is_dir() {
                                return;
                            }
                            if Self::has_foldignore_ancestor(path, &root_for_callback) {
                                return;
                            }
                            if ignore_patterns.iter().any(|p| p.matches(&rel_str)) {
                                return;
                            }
                            if !index_patterns.is_empty()
                                && !index_patterns.iter().any(|p| p.matches(&rel_str))
                            {
                                return;
                            }
                            // Default dotfile layer (#52): same read-time
                            // filter as the walker and job worker.
                            if crate::services::IndexerService::is_default_dotfile_excluded(
                                &rel_str,
                                &index_pattern_strings,
                            ) {
                                return;
                            }
                            let _ = tx.send(WatchEvent {
                                project_id: project_id.clone(),
                                kind,
                                path: rel_str,
                            });
                        };

                        // Rename events (Modify::Name) need special handling:
                        //   From → old path is gone (Deleted)
                        //   To   → new path appeared (Created)
                        //   Both → paths[0]=old (Deleted), paths[1]=new (Created)
                        //   Any  → check if path exists on disk to infer direction
                        match event.kind {
                            EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
                                if let Some(old_path) = event.paths.first() {
                                    send_event(old_path, WatchEventKind::Deleted);
                                }
                                if let Some(new_path) = event.paths.get(1) {
                                    send_event(new_path, WatchEventKind::Created);
                                }
                            }
                            _ => {
                                let kind = match event.kind {
                                    EventKind::Create(_) => Some(WatchEventKind::Created),
                                    EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
                                        Some(WatchEventKind::Deleted)
                                    }
                                    EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
                                        Some(WatchEventKind::Created)
                                    }
                                    EventKind::Modify(ModifyKind::Name(_)) => {
                                        // RenameMode::Any or Other -- infer from disk state
                                        if event.paths.first().is_some_and(|p| p.exists()) {
                                            Some(WatchEventKind::Created)
                                        } else {
                                            Some(WatchEventKind::Deleted)
                                        }
                                    }
                                    EventKind::Modify(_) => Some(WatchEventKind::Modified),
                                    EventKind::Remove(_) => Some(WatchEventKind::Deleted),
                                    _ => None,
                                };

                                if let Some(kind) = kind {
                                    for path in &event.paths {
                                        send_event(path, kind);
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, "File watcher error");
                    }
                }
            });

        match watcher_result {
            Ok(mut watcher) => {
                if let Err(e) = watcher.watch(&root, RecursiveMode::Recursive) {
                    error!(
                        project_id = %project.id,
                        root_path = %project.root_path,
                        error = %e,
                        "Failed to start watching directory"
                    );
                    return;
                }

                info!(
                    project_id = %project.id,
                    project_name = %project.name,
                    root_path = %project.root_path,
                    "Started file watcher"
                );

                let mut watchers = inner.watchers.write().await;
                watchers.insert(
                    project.id.clone(),
                    WatcherHandle {
                        _watcher: watcher,
                        _root_path: root,
                    },
                );
            }
            Err(e) => {
                error!(
                    project_id = %project.id,
                    root_path = %project.root_path,
                    error = %e,
                    "Failed to create file watcher"
                );
            }
        }
    }

    /// Stop watching a project directory.
    async fn unwatch_project(inner: &Arc<FileWatcherInner>, project_id: &str) {
        let mut watchers = inner.watchers.write().await;
        if watchers.remove(project_id).is_some() {
            info!(project_id, "Stopped file watcher");
        }
    }

    /// Main event processing loop.
    ///
    /// Receives WatchEvents from the notify callback, batches them per project
    /// with a 5-second sliding window, and flushes expired batches.
    async fn run_event_loop(
        inner: Arc<FileWatcherInner>,
        mut event_rx: mpsc::UnboundedReceiver<WatchEvent>,
    ) {
        let mut batches: HashMap<String, PendingBatch> = HashMap::new();

        loop {
            // Find the next batch deadline (if any)
            let next_deadline = batches.values().map(|b| b.deadline).min();

            tokio::select! {
                maybe_event = event_rx.recv() => {
                    match maybe_event {
                        Some(event) => {
                            // Look up project name if we don't have a batch yet
                            let batch = if let Some(batch) = batches.get_mut(&event.project_id) {
                                batch
                            } else {
                                let project_name = match db::get_project(&inner.db, &event.project_id).await {
                                    Ok(p) => p.name,
                                    Err(_) => event.project_id.clone(),
                                };
                                batches.entry(event.project_id.clone()).or_insert_with(|| {
                                    PendingBatch::new(event.project_id.clone(), project_name)
                                })
                            };

                            match event.kind {
                                WatchEventKind::Created => batch.created.push(event.path),
                                WatchEventKind::Modified => batch.modified.push(event.path),
                                WatchEventKind::Deleted => batch.deleted.push(event.path),
                            }

                            // Reset deadline (sliding window)
                            batch.deadline = tokio::time::Instant::now() + Duration::from_secs(DEBOUNCE_SECS);
                        }
                        None => {
                            // Channel closed, shut down
                            info!("File watcher event channel closed, shutting down");
                            break;
                        }
                    }
                }
                _ = async {
                    if let Some(deadline) = next_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        // No pending batches -- wait indefinitely until a new event arrives
                        std::future::pending::<()>().await;
                    }
                } => {
                    // Flush all expired batches
                    let now = tokio::time::Instant::now();
                    let expired: Vec<String> = batches
                        .iter()
                        .filter(|(_, b)| b.deadline <= now)
                        .map(|(k, _)| k.clone())
                        .collect();

                    for project_id in expired {
                        if let Some(mut batch) = batches.remove(&project_id) {
                            batch.dedup();
                            if !batch.is_empty() {
                                Self::flush_batch(&inner, batch).await;
                            }
                        }
                    }
                }
            }
        }
    }

    /// Flush a debounced batch: log, emit SSE, create IndexRepo job.
    async fn flush_batch(inner: &FileWatcherInner, batch: PendingBatch) {
        let _total_changes = batch.created.len() + batch.modified.len() + batch.deleted.len();

        // Log the summary
        info!(
            project_id = %batch.project_id,
            project_name = %batch.project_name,
            files_created = batch.created.len(),
            files_modified = batch.modified.len(),
            files_deleted = batch.deleted.len(),
            "File changes detected"
        );

        // Log individual changes at debug level
        for path in &batch.created {
            debug!(
                project = %batch.project_name,
                event = "created",
                path = %path,
                "File created"
            );
        }
        for path in &batch.modified {
            debug!(
                project = %batch.project_name,
                event = "modified",
                path = %path,
                "File modified"
            );
        }
        for path in &batch.deleted {
            debug!(
                project = %batch.project_name,
                event = "deleted",
                path = %path,
                "File deleted"
            );
        }

        // Emit SSE event for real-time UI feedback
        inner.events.file_changed(
            &batch.project_id,
            &batch.project_name,
            batch.created.clone(),
            batch.modified.clone(),
            batch.deleted.clone(),
        );

        // Build file lists for the IndexRepo job (same shape as webhook handler)
        let changed_files: Vec<String> = batch
            .created
            .into_iter()
            .chain(batch.modified.into_iter())
            .collect();
        let removed_files = batch.deleted;

        if changed_files.is_empty() && removed_files.is_empty() {
            return;
        }

        let total_items = changed_files.len() + removed_files.len();
        let job_id = crate::models::new_id();
        let payload = serde_json::json!({
            "files": changed_files,
            "removed": removed_files,
        });

        match db::admit_project_work(
            &inner.db,
            db::CreateJob::new(job_id.clone(), db::JobType::IndexRepo)
                .with_project(&batch.project_id)
                .with_total_items(total_items as i32)
                .with_payload(payload),
            db::DeferredWorkIntent::file_changes(),
        )
        .await
        {
            Ok(db::ProjectWorkAdmission::Created(job)) => {
                info!(
                    job_id = %job.id,
                    project_id = %batch.project_id,
                    project_name = %batch.project_name,
                    files = total_items,
                    "Created indexing job from file watcher"
                );
            }
            Ok(db::ProjectWorkAdmission::AlreadyQueued(job)) => {
                debug!(
                    existing_job_id = %job.id,
                    project_id = %batch.project_id,
                    project_name = %batch.project_name,
                    files = total_items,
                    "Merged file watcher changes into active project work"
                );
            }
            Ok(db::ProjectWorkAdmission::Deferred(deferred)) => {
                info!(
                    project_id = %batch.project_id,
                    project_name = %batch.project_name,
                    generation = deferred.generation,
                    files = total_items,
                    "Recorded file watcher changes while project is paused"
                );
            }
            Err(e) => {
                error!(
                    project_id = %batch.project_id,
                    project_name = %batch.project_name,
                    error = %e,
                    "Failed to create indexing job from file watcher"
                );
            }
        }
    }

    /// Listen for project lifecycle events and start/stop watchers dynamically.
    async fn run_lifecycle_listener(inner: Arc<FileWatcherInner>) {
        use crate::services::events::FoldEvent;

        let mut receiver = inner.events.subscribe();

        loop {
            match receiver.recv().await {
                Ok(FoldEvent::ProjectCreated(event)) => {
                    if event.provider == "local" {
                        info!(
                            project_id = %event.project_id,
                            project_name = %event.project_name,
                            root_path = ?event.root_path,
                            "New local project created, starting file watcher"
                        );

                        // Fetch the full project record to get patterns etc.
                        match db::get_project(&inner.db, &event.project_id).await {
                            Ok(project) => {
                                Self::watch_project_inner(&inner, &project).await;
                            }
                            Err(e) => {
                                warn!(
                                    project_id = %event.project_id,
                                    error = %e,
                                    "Failed to load project for file watching"
                                );
                            }
                        }
                    }
                }
                Ok(FoldEvent::ProjectDeleted(event)) => {
                    Self::unwatch_project(&inner, &event.project_id).await;
                }
                Ok(FoldEvent::ProjectRelocated(event)) => {
                    if event.provider == "local" {
                        info!(
                            project_id = %event.project_id,
                            project_name = %event.project_name,
                            new_root_path = ?event.root_path,
                            "Local project relocated, re-pointing file watcher"
                        );

                        // Release the watch on the old (now-stale) root first, then
                        // start watching the new directory. Re-fetch the project so
                        // the new root_path and patterns are picked up.
                        Self::unwatch_project(&inner, &event.project_id).await;
                        match db::get_project(&inner.db, &event.project_id).await {
                            Ok(project) => {
                                Self::watch_project_inner(&inner, &project).await;
                            }
                            Err(e) => {
                                warn!(
                                    project_id = %event.project_id,
                                    error = %e,
                                    "Failed to load project to re-point file watcher"
                                );
                            }
                        }
                    }
                }
                Ok(_) => {
                    // Ignore other events
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    warn!(
                        missed = n,
                        "File watcher lifecycle listener lagged, some events missed"
                    );
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    info!("Event broadcaster closed, shutting down lifecycle listener");
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{
        create_project, get_active_project_job, init_pool, migrate, CreateProject, JobType,
    };

    async fn setup_test_db() -> DbPool {
        let pool = init_pool(":memory:").await.unwrap();
        migrate(&pool).await.unwrap();
        create_project(
            &pool,
            CreateProject {
                id: "watch-project".to_string(),
                slug: "watch-project".to_string(),
                name: "Watch Project".to_string(),
                description: None,
                provider: "local".to_string(),
                root_path: "/tmp/watch-project".to_string(),
                remote_owner: None,
                remote_repo: None,
                remote_branch: None,
                access_token: None,
                connected_account_id: None,
                project_group: None,
                index_patterns: None,
                ignore_patterns: None,
            },
        )
        .await
        .unwrap();
        pool
    }

    #[tokio::test]
    async fn watcher_changes_are_queued_as_index_jobs() {
        let db = setup_test_db().await;
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let inner = FileWatcherInner {
            db: db.clone(),
            events: Arc::new(EventBroadcaster::new()),
            watchers: RwLock::new(HashMap::new()),
            event_tx,
        };
        let mut batch = PendingBatch::new("watch-project".to_string(), "Watch Project".to_string());
        batch.modified.push("src/main.rs".to_string());

        FileWatcher::flush_batch(&inner, batch).await;

        let job = get_active_project_job(&db, "watch-project", JobType::IndexRepo)
            .await
            .unwrap()
            .expect("watcher should enqueue an IndexRepo job");
        assert_eq!(job.status, "pending");

        let payload: serde_json::Value =
            serde_json::from_str(job.payload.as_deref().unwrap()).unwrap();
        assert_eq!(payload["files"], serde_json::json!(["src/main.rs"]));
    }
}
