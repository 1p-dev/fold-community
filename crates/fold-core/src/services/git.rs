//! Git integration service for Fold.
//!
//! Provides auto-commit functionality for the fold/ directory
//! and sync operations to import memories from remote repositories.

use std::path::Path;
use std::sync::Arc;

use tracing::debug;

use crate::db::{DbPool, Project};
use crate::error::{Error, Result};
use crate::services::{EmbeddingService, FoldStorageService, MemoryService, QdrantService};

/// Statistics from a sync operation.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SyncStats {
    /// Number of memories imported from remote.
    pub imported: usize,
    /// Number of memories that already existed locally.
    pub existing: usize,
    /// Number of errors during sync.
    pub errors: usize,
}

/// Result of an auto-commit operation.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CommitResult {
    /// The commit SHA if a commit was made.
    pub sha: Option<String>,
    /// Whether any changes were committed.
    pub committed: bool,
    /// Message describing the result.
    pub message: String,
}

/// Service for git operations on the fold/ directory.
#[derive(Clone)]
pub struct GitService {
    db: DbPool,
    memory_service: MemoryService,
    fold_storage: Arc<FoldStorageService>,
    qdrant: Arc<QdrantService>,
    embeddings: Arc<EmbeddingService>,
}

impl GitService {
    /// Create a new git service.
    pub fn new(
        db: DbPool,
        memory_service: MemoryService,
        fold_storage: Arc<FoldStorageService>,
        qdrant: Arc<QdrantService>,
        embeddings: Arc<EmbeddingService>,
    ) -> Self {
        Self {
            db,
            memory_service,
            fold_storage,
            qdrant,
            embeddings,
        }
    }

    /// Stage the fold/ directory for commit (no longer used).
    #[allow(dead_code)]
    async fn stage_fold(&self, repo_path: &Path) -> Result<()> {
        let output = tokio::process::Command::new("git")
            .arg("add")
            .arg("fold/")
            .current_dir(repo_path)
            .output()
            .await
            .map_err(|e| Error::Internal(format!("Failed to run git add: {}", e)))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // If fold/ doesn't exist yet, that's fine
            if stderr.contains("did not match any files") {
                debug!("fold/ directory does not exist yet, nothing to stage");
                return Ok(());
            }
            return Err(Error::Internal(format!("Git add failed: {}", stderr)));
        }

        Ok(())
    }

    /// Check if there are staged changes in the fold/ directory (no longer used).
    #[allow(dead_code)]
    async fn has_changes(&self, repo_path: &Path) -> Result<bool> {
        let output = tokio::process::Command::new("git")
            .arg("status")
            .arg("--porcelain")
            .arg("fold/")
            .current_dir(repo_path)
            .output()
            .await
            .map_err(|e| Error::Internal(format!("Failed to run git status: {}", e)))?;

        Ok(!output.stdout.is_empty())
    }

    /// Create a commit with the specified message (no longer used).
    #[allow(dead_code)]
    async fn commit(&self, repo_path: &Path, message: &str) -> Result<String> {
        let output = tokio::process::Command::new("git")
            .arg("commit")
            .arg("-m")
            .arg(message)
            .current_dir(repo_path)
            .output()
            .await
            .map_err(|e| Error::Internal(format!("Failed to run git commit: {}", e)))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(Error::Internal(format!("Git commit failed: {}", stderr)));
        }

        // Get the commit SHA
        self.get_head_sha(repo_path).await
    }

    /// Get the current HEAD commit SHA (no longer used).
    #[allow(dead_code)]
    pub async fn get_head_sha(&self, repo_path: &Path) -> Result<String> {
        let output = tokio::process::Command::new("git")
            .arg("rev-parse")
            .arg("HEAD")
            .current_dir(repo_path)
            .output()
            .await
            .map_err(|e| Error::Internal(format!("Failed to run git rev-parse: {}", e)))?;

        if !output.status.success() {
            return Err(Error::Internal("Failed to get HEAD SHA".to_string()));
        }

        let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok(sha)
    }

    /// Pull latest changes from the remote with rebase (no longer used).
    #[allow(dead_code)]
    pub async fn pull(&self, repo_path: &Path) -> Result<()> {
        let output = tokio::process::Command::new("git")
            .arg("pull")
            .arg("--rebase")
            .arg("--strategy-option=theirs")
            .current_dir(repo_path)
            .output()
            .await
            .map_err(|e| Error::Internal(format!("Failed to run git pull: {}", e)))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // If there's no remote or no commits, that's ok
            if stderr.contains("no tracking information") || stderr.contains("no remote") {
                debug!("No remote tracking branch configured");
                return Ok(());
            }
            return Err(Error::Internal(format!("Git pull failed: {}", stderr)));
        }

        Ok(())
    }

    /// Push changes to the remote (no longer used).
    #[allow(dead_code)]
    pub async fn push(&self, repo_path: &Path) -> Result<()> {
        let output = tokio::process::Command::new("git")
            .arg("push")
            .current_dir(repo_path)
            .output()
            .await
            .map_err(|e| Error::Internal(format!("Failed to run git push: {}", e)))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // If there's no remote configured, that's ok
            if stderr.contains("no upstream branch") || stderr.contains("no remote") {
                debug!("No remote configured, skipping push");
                return Ok(());
            }
            return Err(Error::Internal(format!("Git push failed: {}", stderr)));
        }

        Ok(())
    }

    /// Check if a directory is a git repository (no longer used).
    #[allow(dead_code)]
    pub fn is_git_repo(path: &Path) -> bool {
        path.join(".git").exists()
    }

    /// Check if the fold/ directory exists and is initialised (no longer used).
    #[allow(dead_code)]
    pub fn is_fold_initialized(repo_path: &Path) -> bool {
        repo_path.join("fold").exists()
    }

    /// Initialise the fold/ directory with a .gitignore file.
    /// Fold directory initialisation is now handled by MemoryService for local projects only.
    pub async fn init_fold(&self, _repo_path: &Path) -> Result<()> {
        Ok(())
    }

    /// Auto-commit for fold/ is disabled. The fold/ directory is now only used
    /// for local file-source projects and is not auto-committed to git.
    pub async fn auto_commit_fold(
        &self,
        _repo_path: &Path,
        _message: &str,
    ) -> Result<CommitResult> {
        Ok(CommitResult {
            sha: None,
            committed: false,
            message: "Fold auto-commit disabled".to_string(),
        })
    }

    /// Fold directory sync from remote is disabled. The fold/ directory is
    /// now only used for local file-source projects via memory_add with slug.
    pub async fn sync_from_remote(&self, _project: &Project) -> Result<SyncStats> {
        Ok(SyncStats::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sync_stats_default() {
        let stats = SyncStats::default();
        assert_eq!(stats.imported, 0);
        assert_eq!(stats.existing, 0);
        assert_eq!(stats.errors, 0);
    }

    #[test]
    fn test_commit_result_no_commit() {
        let result = CommitResult {
            sha: None,
            committed: false,
            message: "No changes".to_string(),
        };
        assert!(!result.committed);
        assert!(result.sha.is_none());
    }
}
