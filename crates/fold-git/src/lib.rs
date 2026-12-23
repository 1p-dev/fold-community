//! Git operations for Fold.
//!
//! This crate provides local git operations for cloning and pulling repositories.
//! Uses the `git2` library for native git operations.
//!
//! # Example
//!
//! ```rust,no_run
//! use fold_git::GitLocalService;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), fold_git::Error> {
//!     let service = GitLocalService::new();
//!
//!     // Clone a repository
//!     let path = service.clone_repo(
//!         "my-project",
//!         "owner",
//!         "repo",
//!         "main",
//!         "token",
//!         "github",
//!     ).await?;
//!
//!     // Get the current HEAD SHA
//!     let sha = service.get_head_sha(&path).await?;
//!     println!("HEAD: {}", sha);
//!
//!     Ok(())
//! }
//! ```

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone, Utc};
use git2::{Cred, Delta, FetchOptions, Oid, RemoteCallbacks, Repository as GitRepo, Sort};
use tracing::{info, warn};

/// Absolute ceiling for a clone operation. On a true hang the blocking
/// thread may outlive this, but the job is unstuck and the stall detector
/// aborts dead transfers long before.
const CLONE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Absolute ceiling for a pull/sync operation.
const PULL_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Abort a transfer when no bytes or objects arrive for this long.
const TRANSFER_STALL: Duration = Duration::from_secs(120);

/// A .git lock file older than this is treated as abandoned (left behind by
/// a process killed mid-operation, e.g. a deploy restart) and removed.
const STALE_LOCK_AGE: Duration = Duration::from_secs(10 * 60);

/// The host of a git remote URL, in lower case.
fn remote_host(url: &str) -> String {
    let url = url.trim();
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    let host = host.split(':').next().unwrap_or_default();
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// The credentials for a remote. A clone keeps the remote it was made from,
/// which can be of another provider than the project of that name now.
fn credentials(url: &str, provider: &str, token: &str) -> std::result::Result<Cred, git2::Error> {
    let host = remote_host(url);
    for (other, domain) in [("github", "github.com"), ("gitlab", "gitlab.com")] {
        if provider != other && (host == domain || host.ends_with(&format!(".{domain}"))) {
            return Err(git2::Error::from_str(&format!(
                "this clone was made from {domain} and the project is not on it; \
                 delete the clone's folder and sync again"
            )));
        }
    }
    // Use token as password with x-access-token as username (works for GitHub)
    Cred::userpass_plaintext("x-access-token", token)
}

/// Build remote callbacks with token auth and a stall detector.
///
/// libgit2 has no socket timeouts: a dead connection otherwise blocks the
/// worker thread indefinitely. The transfer-progress callback aborts the
/// transfer when no progress arrives within [`TRANSFER_STALL`].
fn auth_callbacks(token: String, provider: String) -> RemoteCallbacks<'static> {
    let mut callbacks = RemoteCallbacks::new();
    callbacks.credentials(move |url, _username_from_url, _allowed_types| {
        credentials(url, &provider, &token)
    });
    let mut last = (0usize, 0usize, Instant::now());
    callbacks.transfer_progress(move |p| {
        let cur = (p.received_objects(), p.received_bytes());
        if cur != (last.0, last.1) {
            last = (cur.0, cur.1, Instant::now());
        } else if last.2.elapsed() > TRANSFER_STALL {
            warn!(
                stall_secs = TRANSFER_STALL.as_secs(),
                "Git transfer stalled, aborting"
            );
            return false;
        }
        true
    });
    callbacks
}

/// Remove abandoned .git lock files.
///
/// A process killed mid-operation (deploy restart, OOM kill) leaves lock
/// files that make every subsequent git operation fail. Locks older than
/// [`STALE_LOCK_AGE`] cannot belong to a live operation.
fn clear_stale_locks(repo_path: &Path) {
    for name in [
        "index.lock",
        "HEAD.lock",
        "FETCH_HEAD.lock",
        "shallow.lock",
        "config.lock",
    ] {
        let lock = repo_path.join(".git").join(name);
        let Ok(meta) = std::fs::metadata(&lock) else {
            continue;
        };
        let stale = meta
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .map(|age| age > STALE_LOCK_AGE)
            .unwrap_or(false);
        if stale {
            match std::fs::remove_file(&lock) {
                Ok(()) => warn!(lock = %lock.display(), "Removed stale git lock file"),
                Err(e) => warn!(lock = %lock.display(), error = %e, "Failed to remove stale git lock"),
            }
        }
    }
}

/// Remove untracked files left behind by rebases, aborted merges, or crashes.
///
/// Indexing clones are read-only mirrors — local changes are never wanted.
/// Fold's own metadata directories (fold/, .fold/) are preserved.
fn clean_untracked(repo: &GitRepo, repo_path: &Path) -> usize {
    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false);
    let statuses = match repo.statuses(Some(&mut opts)) {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, "Failed to read git status for untracked cleanup");
            return 0;
        }
    };
    let mut removed = 0usize;
    for entry in statuses.iter() {
        if !entry.status().contains(git2::Status::WT_NEW) {
            continue;
        }
        let Some(path) = entry.path() else { continue };
        if path.starts_with("fold/") || path.starts_with(".fold/") {
            continue;
        }
        if std::fs::remove_file(repo_path.join(path)).is_ok() {
            removed += 1;
        }
    }
    if removed > 0 {
        info!(removed, "Cleaned untracked files from indexing clone");
    }
    removed
}

// ============================================================================
// Error Types
// ============================================================================

/// Errors that can occur during git operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Git operation failed.
    #[error("Git error: {0}")]
    Git(#[from] git2::Error),

    /// IO operation failed.
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    /// Task join failed.
    #[error("Task join error: {0}")]
    Join(#[from] tokio::task::JoinError),

    /// Invalid provider.
    #[error("Unknown provider: {0}")]
    UnknownProvider(String),

    /// Internal error.
    #[error("{0}")]
    Internal(String),
}

/// Result type for git operations.
pub type Result<T> = std::result::Result<T, Error>;

// ============================================================================
// Service
// ============================================================================

/// Default base directory for cloned repositories.
const DEFAULT_REPOS_DIR: &str = "/data/repos";

/// Service for local git operations.
///
/// Handles cloning and pulling repositories locally for efficient indexing.
/// Uses the `git2` library for native git operations.
#[derive(Clone)]
pub struct GitLocalService {
    /// Base directory for cloned repositories.
    base_dir: PathBuf,
}

impl GitLocalService {
    /// Create a new git local service with the default repos directory.
    pub fn new() -> Self {
        Self {
            base_dir: PathBuf::from(DEFAULT_REPOS_DIR),
        }
    }

    /// Create a new git local service with a custom base directory.
    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: base_dir.into(),
        }
    }

    /// Get the base directory for repositories.
    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    /// Get the local path for a repository clone.
    ///
    /// Path format: `{base_dir}/{project_slug}/{owner}-{repo}`
    pub fn get_repo_path(&self, project_slug: &str, owner: &str, repo: &str) -> PathBuf {
        self.base_dir
            .join(project_slug)
            .join(format!("{}-{}", owner, repo))
    }

    /// Clone a repository to a local path.
    ///
    /// Returns the path to the cloned repository. If the repository already
    /// exists and is valid, it is synced to the remote instead. A sync that
    /// fails with repository damage (corruption, broken refs) falls back to
    /// removing the clone and starting fresh.
    pub async fn clone_repo(
        &self,
        project_slug: &str,
        owner: &str,
        repo: &str,
        branch: &str,
        token: &str,
        provider: &str,
    ) -> Result<PathBuf> {
        let local_path = self.get_repo_path(project_slug, owner, repo);

        if local_path.exists() {
            if Self::is_valid_repo(&local_path) {
                info!(
                    path = %local_path.display(),
                    "Repository already exists, syncing instead"
                );
                match self.pull_repo(&local_path, branch, token, provider).await {
                    Ok(()) => return Ok(local_path),
                    Err(e) => {
                        // Sticky failures (corruption, broken refs/index) are
                        // cheaper to fix with a fresh clone than to diagnose.
                        // Auth/network/timeout errors propagate — recloning
                        // would not fix those.
                        let msg = e.to_string().to_lowercase();
                        let recloneable = msg.contains("corrupt")
                            || msg.contains("invalid object")
                            || msg.contains("odb")
                            || msg.contains("object not found")
                            || msg.contains("reference")
                            || msg.contains("index");
                        if !recloneable {
                            return Err(e);
                        }
                        warn!(
                            path = %local_path.display(),
                            error = %e,
                            "Sync failed with repository damage, re-cloning fresh"
                        );
                        tokio::fs::remove_dir_all(&local_path).await?;
                    }
                }
            } else {
                // Directory exists but is not a valid git repo, remove it
                warn!(
                    path = %local_path.display(),
                    "Invalid repository directory, removing"
                );
                tokio::fs::remove_dir_all(&local_path).await?;
            }
        }

        // Create parent directories
        if let Some(parent) = local_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        // Build the repository URL
        let url = match provider {
            "github" => format!("https://github.com/{}/{}.git", owner, repo),
            "gitlab" => format!("https://gitlab.com/{}/{}.git", owner, repo),
            _ => return Err(Error::UnknownProvider(provider.to_string())),
        };

        info!(
            url = %url,
            path = %local_path.display(),
            branch,
            "Cloning repository"
        );

        // Clone in a blocking task since git2 is synchronous
        let local_path_clone = local_path.clone();
        let token = token.to_string();
        let provider = provider.to_string();
        let branch = branch.to_string();

        let handle = tokio::task::spawn_blocking(move || {
            let mut fetch_opts = FetchOptions::new();
            fetch_opts.remote_callbacks(auth_callbacks(token, provider));

            let mut builder = git2::build::RepoBuilder::new();
            builder.fetch_options(fetch_opts);
            builder.branch(&branch);

            builder.clone(&url, &local_path_clone)?;

            Ok::<PathBuf, Error>(local_path_clone)
        });

        match tokio::time::timeout(CLONE_TIMEOUT, handle).await {
            Ok(join) => join?,
            Err(_) => Err(Error::Internal(format!(
                "Clone timed out after {}s",
                CLONE_TIMEOUT.as_secs()
            ))),
        }
    }

    /// Sync the clone to exactly match the remote branch.
    ///
    /// Indexing clones are read-only mirrors: fetch, hard-reset to the
    /// fetched commit (handles force-pushes and rebases uniformly), then
    /// remove untracked leftovers. Local changes are never preserved.
    pub async fn pull_repo(
        &self,
        local_path: &Path,
        branch: &str,
        token: &str,
        provider: &str,
    ) -> Result<()> {
        let token = token.to_string();
        let provider = provider.to_string();
        let branch = branch.to_string();
        let repo_path = local_path.to_path_buf();

        info!(
            path = %repo_path.display(),
            branch,
            "Syncing repository to remote"
        );

        let handle = tokio::task::spawn_blocking(move || {
            // A process killed mid-operation leaves locks that fail every
            // future sync — clear abandoned ones first.
            clear_stale_locks(&repo_path);

            let repo = GitRepo::open(&repo_path)?;

            let mut fetch_opts = FetchOptions::new();
            fetch_opts.remote_callbacks(auth_callbacks(token, provider));
            // Drop remote-tracking refs that were deleted upstream
            fetch_opts.prune(git2::FetchPrune::On);

            let mut remote = repo.find_remote("origin")?;
            remote.fetch(&[&branch], Some(&mut fetch_opts), None)?;

            let fetch_head = repo.find_reference("FETCH_HEAD")?;
            let fetch_commit = repo.reference_to_annotated_commit(&fetch_head)?;
            let target = fetch_commit.id();
            let commit = repo.find_commit(target)?;

            // Point the local branch at the fetched commit unconditionally —
            // fast-forward, force-push and rebase all end up identical.
            let refname = format!("refs/heads/{}", branch);
            repo.reference(&refname, target, true, "fold: sync to remote")?;
            repo.set_head(&refname)?;

            // Hard reset: index and worktree exactly match the commit
            repo.reset(commit.as_object(), git2::ResetType::Hard, None)?;

            // Remove untracked leftovers (aborted merges, rebase debris)
            clean_untracked(&repo, &repo_path);

            info!(commit = %target, "Synced clone to remote branch");
            Ok::<(), Error>(())
        });

        match tokio::time::timeout(PULL_TIMEOUT, handle).await {
            Ok(join) => join?,
            Err(_) => Err(Error::Internal(format!(
                "Pull timed out after {}s",
                PULL_TIMEOUT.as_secs()
            ))),
        }
    }

    /// Get the current HEAD commit SHA.
    pub async fn get_head_sha(&self, local_path: &Path) -> Result<String> {
        let repo_path = local_path.to_path_buf();

        tokio::task::spawn_blocking(move || {
            let repo = GitRepo::open(&repo_path)?;
            let head = repo.head()?;
            let commit = head.peel_to_commit()?;
            Ok(commit.id().to_string())
        })
        .await?
    }

    /// Check if a path is a valid git repository.
    pub fn is_valid_repo(path: &Path) -> bool {
        GitRepo::open(path).is_ok()
    }

    /// Check if a directory is a git repository (has .git folder).
    pub fn is_git_repo(path: &Path) -> bool {
        path.join(".git").exists()
    }
}

impl Default for GitLocalService {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Utility Functions
// ============================================================================

/// Get the author date of the first commit that introduced a file.
///
/// Opens the repository at `repo_root`, walks the history for `file_path`
/// (relative to the repo root), and returns the author date of the oldest
/// commit that touched that file.
///
/// Returns `None` if the file has no git history or the repo cannot be opened.
pub fn get_file_first_commit_date(repo_root: &Path, file_path: &Path) -> Option<DateTime<Utc>> {
    let repo = GitRepo::open(repo_root).ok()?;

    // file_path should be relative to repo root
    let rel_path = file_path.strip_prefix(repo_root).unwrap_or(file_path);
    let rel_str = rel_path.to_string_lossy().replace('\\', "/");

    let mut revwalk = repo.revwalk().ok()?;
    revwalk.push_head().ok()?;
    revwalk.set_sorting(Sort::TIME).ok()?;

    let mut earliest: Option<DateTime<Utc>> = None;

    for oid in revwalk.flatten() {
        let commit = match repo.find_commit(oid) {
            Ok(c) => c,
            Err(_) => continue,
        };

        // Check if this commit touches the file by comparing its tree
        // with its parent's tree.
        let dominated_path = std::path::Path::new(&*rel_str);
        let tree = match commit.tree() {
            Ok(t) => t,
            Err(_) => continue,
        };

        // Check if the file exists in this commit's tree
        if tree.get_path(dominated_path).is_err() {
            continue;
        }

        // Check if the file was introduced or changed in this commit
        let dominated = if commit.parent_count() == 0 {
            // Root commit — the file exists, so it was introduced here
            true
        } else {
            // Compare with first parent
            let parent = match commit.parent(0) {
                Ok(p) => p,
                Err(_) => continue,
            };
            let parent_tree = match parent.tree() {
                Ok(t) => t,
                Err(_) => continue,
            };

            // File is in this commit's tree. Check if it differs from parent.
            match parent_tree.get_path(dominated_path) {
                Err(_) => true, // File didn't exist in parent — this commit added it
                Ok(parent_entry) => {
                    let cur_entry = tree.get_path(dominated_path).ok();
                    cur_entry.is_some_and(|e| e.id() != parent_entry.id())
                }
            }
        };

        if dominated {
            let time = commit.author().when();
            if let Some(dt) = Utc.timestamp_opt(time.seconds(), 0).single() {
                match earliest {
                    None => earliest = Some(dt),
                    Some(prev) if dt < prev => earliest = Some(dt),
                    _ => {}
                }
            }
        }
    }

    earliest
}

/// Get the author date of the most recent commit that touched a file.
///
/// Returns `None` if the file has no git history or the repo cannot be opened.
pub fn get_file_last_commit_date(repo_root: &Path, file_path: &Path) -> Option<DateTime<Utc>> {
    let repo = GitRepo::open(repo_root).ok()?;

    let rel_path = file_path.strip_prefix(repo_root).unwrap_or(file_path);
    let rel_str = rel_path.to_string_lossy().replace('\\', "/");

    let mut revwalk = repo.revwalk().ok()?;
    revwalk.push_head().ok()?;
    revwalk.set_sorting(Sort::TIME).ok()?;

    let dominated_path = std::path::Path::new(&*rel_str);

    for oid in revwalk.flatten() {
        let commit = match repo.find_commit(oid) {
            Ok(c) => c,
            Err(_) => continue,
        };

        let tree = match commit.tree() {
            Ok(t) => t,
            Err(_) => continue,
        };

        if tree.get_path(dominated_path).is_err() {
            continue;
        }

        let dominated = if commit.parent_count() == 0 {
            true
        } else if let Ok(parent) = commit.parent(0) {
            if let Ok(parent_tree) = parent.tree() {
                match parent_tree.get_path(dominated_path) {
                    Err(_) => true,
                    Ok(parent_entry) => tree
                        .get_path(dominated_path)
                        .ok()
                        .is_some_and(|e| e.id() != parent_entry.id()),
                }
            } else {
                false
            }
        } else {
            false
        };

        if dominated {
            let time = commit.author().when();
            return Utc.timestamp_opt(time.seconds(), 0).single();
        }
    }

    None
}

/// File date information from git history.
#[derive(Debug, Clone)]
pub struct GitFileDates {
    /// Author date of the first commit that introduced the file.
    pub first_commit: Option<DateTime<Utc>>,
    /// Author date of the most recent commit that modified the file.
    pub last_commit: Option<DateTime<Utc>>,
}

/// Get both first and last commit dates for a file in a single walk.
///
/// More efficient than calling `get_file_first_commit_date` and
/// `get_file_last_commit_date` separately since it only walks the
/// history once.
pub fn get_file_dates(repo_root: &Path, file_path: &Path) -> Option<GitFileDates> {
    let repo = GitRepo::open(repo_root).ok()?;

    let rel_path = file_path.strip_prefix(repo_root).unwrap_or(file_path);
    let rel_str = rel_path.to_string_lossy().replace('\\', "/");

    let mut revwalk = repo.revwalk().ok()?;
    revwalk.push_head().ok()?;
    revwalk.set_sorting(Sort::TIME).ok()?;

    let dominated_path = std::path::Path::new(&*rel_str);
    let mut first: Option<DateTime<Utc>> = None;
    let mut last: Option<DateTime<Utc>> = None;

    for oid in revwalk.flatten() {
        let commit = match repo.find_commit(oid) {
            Ok(c) => c,
            Err(_) => continue,
        };

        let tree = match commit.tree() {
            Ok(t) => t,
            Err(_) => continue,
        };

        if tree.get_path(dominated_path).is_err() {
            continue;
        }

        let dominated = if commit.parent_count() == 0 {
            true
        } else if let Ok(parent) = commit.parent(0) {
            if let Ok(parent_tree) = parent.tree() {
                match parent_tree.get_path(dominated_path) {
                    Err(_) => true,
                    Ok(parent_entry) => tree
                        .get_path(dominated_path)
                        .ok()
                        .is_some_and(|e| e.id() != parent_entry.id()),
                }
            } else {
                false
            }
        } else {
            false
        };

        if dominated {
            let time = commit.author().when();
            if let Some(dt) = Utc.timestamp_opt(time.seconds(), 0).single() {
                if last.is_none() {
                    last = Some(dt); // First match in time-sorted order = most recent
                }
                first = Some(dt); // Keep overwriting = oldest
            }
        }
    }

    Some(GitFileDates {
        first_commit: first,
        last_commit: last,
    })
}

/// Async wrapper for `get_file_dates` that runs in a blocking task.
pub async fn get_file_dates_async(repo_root: PathBuf, file_path: PathBuf) -> Option<GitFileDates> {
    tokio::task::spawn_blocking(move || get_file_dates(&repo_root, &file_path))
        .await
        .ok()
        .flatten()
}

/// Get first and last commit dates for many files in a single history walk.
///
/// Walks the history once from HEAD, diffing each commit against its first
/// parent (or the empty tree for a root commit), and records the earliest
/// and latest author dates per touched path. `paths` filters the result,
/// keeping the map bounded by the caller's live file list rather than every
/// path that ever existed in history.
///
/// Replaces per-file `get_file_dates` calls on the indexing path, where N
/// files would otherwise mean N full-history walks. git2 prunes unchanged
/// subtrees by OID when diffing, so the walk costs roughly one pass over
/// the history's changes.
///
/// Returns `None` when the repo cannot be opened or HEAD is missing. Paths
/// in the returned map are relative to the repo root with forward slashes.
/// A path absent from the map has no git history.
pub fn get_repo_file_dates(
    repo_root: &Path,
    paths: &HashSet<String>,
) -> Option<HashMap<String, GitFileDates>> {
    let repo = GitRepo::open(repo_root).ok()?;

    let mut revwalk = repo.revwalk().ok()?;
    revwalk.push_head().ok()?;
    revwalk.set_sorting(Sort::TIME).ok()?;

    let mut dates: HashMap<String, GitFileDates> = HashMap::new();

    for oid in revwalk.flatten() {
        let commit = match repo.find_commit(oid) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let tree = match commit.tree() {
            Ok(t) => t,
            Err(_) => continue,
        };
        // First parent only, matching the per-file helpers.
        let parent_tree = if commit.parent_count() > 0 {
            match commit.parent(0).and_then(|p| p.tree()) {
                Ok(t) => Some(t),
                Err(_) => continue,
            }
        } else {
            None
        };
        let diff = match repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None) {
            Ok(d) => d,
            Err(_) => continue,
        };
        let Some(when) = Utc
            .timestamp_opt(commit.author().when().seconds(), 0)
            .single()
        else {
            continue;
        };
        for delta in diff.deltas() {
            // A deleted path is not in this commit's tree; the per-file
            // helpers skip those commits too.
            if delta.status() == Delta::Deleted {
                continue;
            }
            let Some(path) = delta.new_file().path() else {
                continue;
            };
            let path = path.to_string_lossy().replace('\\', "/");
            if !paths.contains(&path) {
                continue;
            }
            // min/max rather than relying on walk order: TIME sorting is
            // not monotonic under clock skew.
            let entry = dates.entry(path).or_insert(GitFileDates {
                first_commit: None,
                last_commit: None,
            });
            entry.first_commit = Some(entry.first_commit.map_or(when, |p| p.min(when)));
            entry.last_commit = Some(entry.last_commit.map_or(when, |p| p.max(when)));
        }
    }

    Some(dates)
}

/// Async wrapper for `get_repo_file_dates` that runs in a blocking task.
pub async fn get_repo_file_dates_async(
    repo_root: PathBuf,
    paths: HashSet<String>,
) -> Option<HashMap<String, GitFileDates>> {
    tokio::task::spawn_blocking(move || get_repo_file_dates(&repo_root, &paths))
        .await
        .ok()
        .flatten()
}

/// A file changed by a commit.
#[derive(Debug, Clone)]
pub struct CommitFileChange {
    /// Repo-relative path with forward slashes.
    pub path: String,
    /// One of "added", "modified", "deleted", "renamed".
    pub change: &'static str,
}

/// List the files a commit changed, read from the local clone.
///
/// Diffs the commit against its first parent, or against the empty tree
/// for a root commit. Returns `None` when the repo cannot be opened or
/// the SHA is not present locally (for example a clone that has not been
/// fetched since the commit was pushed).
pub fn get_commit_changed_files(repo_root: &Path, sha: &str) -> Option<Vec<CommitFileChange>> {
    let repo = GitRepo::open(repo_root).ok()?;
    let oid = Oid::from_str(sha).ok()?;
    let commit = repo.find_commit(oid).ok()?;
    let tree = commit.tree().ok()?;

    let parent_tree = if commit.parent_count() > 0 {
        Some(commit.parent(0).ok()?.tree().ok()?)
    } else {
        None
    };

    let diff = repo
        .diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None)
        .ok()?;

    let mut files = Vec::with_capacity(diff.deltas().len());
    for delta in diff.deltas() {
        let change = match delta.status() {
            Delta::Added | Delta::Copied => "added",
            Delta::Deleted => "deleted",
            Delta::Renamed => "renamed",
            _ => "modified",
        };
        let Some(path) = delta.new_file().path().or_else(|| delta.old_file().path()) else {
            continue;
        };
        files.push(CommitFileChange {
            path: path.to_string_lossy().replace('\\', "/"),
            change,
        });
    }
    Some(files)
}

/// Async wrapper for `get_commit_changed_files` that runs in a blocking task.
pub async fn get_commit_changed_files_async(
    repo_root: PathBuf,
    sha: String,
) -> Option<Vec<CommitFileChange>> {
    tokio::task::spawn_blocking(move || get_commit_changed_files(&repo_root, &sha))
        .await
        .ok()
        .flatten()
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_repo_path() {
        let service = GitLocalService::new();
        let path = service.get_repo_path("my-project", "owner", "repo");
        assert!(path.ends_with("my-project/owner-repo"));
    }

    #[test]
    fn test_get_repo_path_custom_base() {
        let service = GitLocalService::with_base_dir("/custom/path");
        let path = service.get_repo_path("proj", "org", "name");
        assert_eq!(path, PathBuf::from("/custom/path/proj/org-name"));
    }

    #[test]
    fn test_base_dir() {
        let service = GitLocalService::new();
        assert_eq!(service.base_dir(), Path::new("/data/repos"));

        let custom = GitLocalService::with_base_dir("/tmp/repos");
        assert_eq!(custom.base_dir(), Path::new("/tmp/repos"));
    }

    #[test]
    fn a_remote_gets_credentials_only_for_projects_on_it() {
        let allowed = |url, provider| credentials(url, provider, "token").is_ok();
        for url in [
            "https://github.com/owner/repo.git",
            "https://GitHub.com./owner/repo",
            "https://user:pass@github.com:443/owner/repo",
            "https://gitlab.com@www.github.com/owner/repo",
            "ssh://git@ssh.github.com:443/owner/repo",
            "git@github.com:owner/repo.git",
            "https://github.com?owner/repo",
            "https://github.com#owner/repo",
            "https://github.com\\owner/repo",
            "  https://github.com/owner/repo.git  ",
        ] {
            assert!(allowed(url, "github"), "{url}");
            assert!(!allowed(url, "gitlab"), "{url}");
            assert!(!allowed(url, "local"), "{url}");
        }
        for url in [
            "https://gitlab.com/owner/repo.git",
            "https://gitlab.com/github.com/repo.git",
            "https://github.com@gitlab.com/owner/repo",
            "https://gitlab.com?owner/repo",
            "https://gitlab.com#owner/repo",
            "https://gitlab.com\\owner/repo",
        ] {
            assert!(allowed(url, "gitlab"), "{url}");
            assert!(!allowed(url, "github"), "{url}");
        }
    }

    #[test]
    fn test_default() {
        let service = GitLocalService::default();
        assert_eq!(service.base_dir(), Path::new("/data/repos"));
    }

    /// Commit `files` (path, content) to the repo with the given timestamp.
    fn commit_files(repo: &GitRepo, files: &[(&str, &str)], epoch: i64) -> Oid {
        let workdir = repo.workdir().unwrap();
        for (path, content) in files {
            let full = workdir.join(path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&full, content).unwrap();
        }
        let mut index = repo.index().unwrap();
        for (path, _) in files {
            index.add_path(Path::new(path)).unwrap();
        }
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = git2::Signature::new("test", "test@test", &git2::Time::new(epoch, 0)).unwrap();
        let parent = repo
            .head()
            .ok()
            .and_then(|h| h.peel_to_commit().ok())
            .map(|c| vec![c])
            .unwrap_or_default();
        let parents: Vec<&git2::Commit> = parent.iter().collect();
        repo.commit(Some("HEAD"), &sig, &sig, "commit", &tree, &parents)
            .unwrap()
    }

    #[test]
    fn test_get_repo_file_dates_single_walk() {
        let dir = tempfile::tempdir().unwrap();
        let repo = GitRepo::init(dir.path()).unwrap();

        let t1 = 1_600_000_000;
        let t2 = 1_600_100_000;
        let t3 = 1_600_200_000;
        commit_files(&repo, &[("a.txt", "one"), ("sub/b.txt", "two")], t1);
        commit_files(&repo, &[("a.txt", "one changed")], t2);
        commit_files(&repo, &[("c.txt", "three")], t3);

        let paths: HashSet<String> = ["a.txt", "sub/b.txt", "c.txt", "untracked.txt"]
            .into_iter()
            .map(String::from)
            .collect();
        let dates = get_repo_file_dates(dir.path(), &paths).unwrap();

        let a = &dates["a.txt"];
        assert_eq!(a.first_commit.unwrap().timestamp(), t1);
        assert_eq!(a.last_commit.unwrap().timestamp(), t2);

        let b = &dates["sub/b.txt"];
        assert_eq!(b.first_commit.unwrap().timestamp(), t1);
        assert_eq!(b.last_commit.unwrap().timestamp(), t1);

        let c = &dates["c.txt"];
        assert_eq!(c.first_commit.unwrap().timestamp(), t3);
        assert_eq!(c.last_commit.unwrap().timestamp(), t3);

        // No git history for this path, so no entry.
        assert!(!dates.contains_key("untracked.txt"));

        // Matches the per-file helper on the same repo.
        let per_file = get_file_dates(dir.path(), &dir.path().join("a.txt")).unwrap();
        assert_eq!(per_file.first_commit, a.first_commit);
        assert_eq!(per_file.last_commit, a.last_commit);
    }

    #[test]
    fn test_get_repo_file_dates_not_a_repo() {
        let dir = tempfile::tempdir().unwrap();
        let paths: HashSet<String> = HashSet::new();
        assert!(get_repo_file_dates(dir.path(), &paths).is_none());
    }

    #[test]
    fn test_is_git_repo() {
        // Current directory should not be a git repo in tests
        let non_git = std::env::temp_dir();
        // This might or might not be a git repo depending on the environment
        // Just test that the function doesn't panic
        let _ = GitLocalService::is_git_repo(&non_git);
    }
}
