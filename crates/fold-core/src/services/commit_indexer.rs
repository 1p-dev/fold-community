//! Commit Indexer Service
//!
//! Indexes git commits as searchable memories. Each commit gets a deterministic
//! memory ID derived from its SHA, preventing duplicates across re-syncs.
//! Content is the raw commit message (no LLM). Bot and merge commits are filtered.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use tracing::{debug, info, warn};

use crate::db::{self, DbPool, Project};
use crate::error::Result;
use crate::models::{MemoryCreate, MemorySource, MemoryType};
use crate::services::github::GitHubCommit;
use crate::services::IndexerService;

use super::MemoryService;

/// Known bot authors to filter out.
const BOT_AUTHORS: &[&str] = &[
    "fold-meta-bot",
    "dependabot[bot]",
    "renovate[bot]",
    "github-actions[bot]",
    "dependabot",
    "renovate",
];

/// Known bot email patterns.
const BOT_EMAILS: &[&str] = &[
    "fold-meta-bot@noreply.fold.dev",
    "noreply@github.com",
    "49699333+dependabot[bot]@users.noreply.github.com",
];

/// Result of indexing a batch of commits.
#[derive(Debug, Clone, Default)]
pub struct CommitIndexResult {
    pub total: usize,
    pub indexed: usize,
    pub skipped: usize,
    pub filtered: usize,
}

/// Service for indexing git commits as memories.
#[derive(Clone)]
pub struct CommitIndexerService {
    db: DbPool,
    memory: MemoryService,
}

impl CommitIndexerService {
    /// Create a new commit indexer service.
    pub fn new(db: DbPool, memory: MemoryService) -> Self {
        Self { db, memory }
    }

    /// Index a batch of commits for a project.
    ///
    /// Filters bots/merges, deduplicates via deterministic memory IDs, and
    /// creates memories with embeddings for each qualifying commit. With
    /// `force` the dedup skip is bypassed: existing commit memories are
    /// rewritten in place (memory IDs are deterministic, so this is an
    /// upsert, never a duplicate).
    pub async fn index_commits(
        &self,
        project: &Project,
        commits: &[GitHubCommit],
        force: bool,
    ) -> Result<CommitIndexResult> {
        let mut result = CommitIndexResult {
            total: commits.len(),
            ..Default::default()
        };

        for commit in commits {
            let sha = &commit.sha;
            let message = &commit.commit.message;
            let author_name = &commit.commit.author.name;
            let author_email = &commit.commit.author.email;

            // Filter bots
            if Self::is_bot(author_name, author_email) {
                debug!(sha = %&sha[..7.min(sha.len())], author = %author_name, "Skipping bot commit");
                result.filtered += 1;
                continue;
            }

            // Filter merge commits
            if Self::is_merge(message) {
                debug!(sha = %&sha[..7.min(sha.len())], "Skipping merge commit");
                result.filtered += 1;
                continue;
            }

            // Skip commits with empty/trivial messages
            let first_line = message.lines().next().unwrap_or("").trim();
            if first_line.is_empty() {
                result.filtered += 1;
                continue;
            }

            // Generate deterministic memory ID from project slug + commit SHA
            let memory_id = IndexerService::path_hash(&project.slug, &format!("commit/{}", sha));

            // Dedup check: if we already have this commit as a memory, skip it.
            // The SHA itself is unique so if the memory exists, it's the same commit.
            if !force {
                match self.memory.get_content_hash(&project.id, &memory_id).await {
                    Ok(Some(_)) => {
                        debug!(sha = %&sha[..7.min(sha.len())], "Skipping already-indexed commit");
                        result.skipped += 1;
                        continue;
                    }
                    Ok(None) => {} // New commit, proceed
                    Err(e) => {
                        warn!(sha = %&sha[..7.min(sha.len())], error = %e, "Error checking commit dedup");
                    }
                }
            }

            // Parse commit date
            let committed_at = DateTime::parse_from_rfc3339(&commit.commit.author.date)
                .map(|d| d.with_timezone(&Utc))
                .ok();

            let commit_url = Self::commit_url(project, sha);

            // Build metadata
            let mut metadata = HashMap::new();
            metadata.insert("sha".to_string(), serde_json::json!(sha));
            metadata.insert("author_email".to_string(), serde_json::json!(author_email));
            // Use SHA as content_hash so the dedup system works
            metadata.insert("content_hash".to_string(), serde_json::json!(sha));
            if let Some(url) = &commit_url {
                metadata.insert("url".to_string(), serde_json::json!(url));
            }
            if let Some(stats) = &commit.stats {
                metadata.insert("insertions".to_string(), serde_json::json!(stats.additions));
                metadata.insert("deletions".to_string(), serde_json::json!(stats.deletions));
            }

            // Content carries a pointer to the commit followed by the full
            // message, so a search hit is self-contained. Embeddings use the
            // raw message only (via embedding_content) to keep them clean.
            let mut content = format!(
                "Commit: {}\nAuthor: {} <{}>\nDate: {}\n",
                sha, author_name, author_email, commit.commit.author.date
            );
            if let Some(url) = &commit_url {
                content.push_str(&format!("Link: {}\n", url));
            }
            content.push('\n');
            content.push_str(message);

            // Create the memory
            let memory_data = MemoryCreate {
                id: Some(memory_id.clone()),
                memory_type: MemoryType::Commit,
                content,
                embedding_content: Some(message.clone()),
                author: Some(author_name.clone()),
                source: Some(MemorySource::Git),
                title: Some(format!("[{}] {}", &sha[..7.min(sha.len())], first_line)),
                tags: vec!["commit".to_string()],
                metadata,
                created_at: committed_at,
                updated_at: committed_at,
                ..Default::default()
            };

            match self
                .memory
                .add(&project.id, &project.slug, memory_data, false)
                .await
            {
                Ok(memory) => {
                    debug!(
                        sha = %&sha[..7.min(sha.len())],
                        memory_id = %memory.id,
                        "Indexed commit as memory"
                    );

                    // Upsert into git_commits table and link to memory
                    let commit_record = db::create_git_commit(
                        &self.db,
                        db::CreateGitCommit {
                            id: crate::models::new_id(),
                            project_id: project.id.clone(),
                            sha: sha.clone(),
                            message: message.clone(),
                            author_name: Some(author_name.clone()),
                            author_email: Some(author_email.clone()),
                            files_changed: None,
                            insertions: commit.stats.as_ref().map(|s| s.additions),
                            deletions: commit.stats.as_ref().map(|s| s.deletions),
                            committed_at: commit.commit.author.date.clone(),
                        },
                    )
                    .await;

                    // Link the memory to the git_commit record
                    if let Ok(gc) = commit_record {
                        let _ = sqlx::query(
                            "UPDATE git_commits SET summary_memory_id = ? WHERE id = ?",
                        )
                        .bind(&memory.id)
                        .bind(&gc.id)
                        .execute(&self.db)
                        .await;
                    }

                    result.indexed += 1;
                }
                Err(e) => {
                    warn!(
                        sha = %&sha[..7.min(sha.len())],
                        error = %e,
                        "Failed to create commit memory"
                    );
                }
            }
        }

        info!(
            project = %project.slug,
            total = result.total,
            indexed = result.indexed,
            skipped = result.skipped,
            filtered = result.filtered,
            "Commit indexing complete"
        );

        Ok(result)
    }

    /// Build a web URL pointing at the commit, when the remote is known.
    fn commit_url(project: &Project, sha: &str) -> Option<String> {
        let owner = project.remote_owner.as_deref()?;
        let repo = project.remote_repo.as_deref()?;
        match project.provider.as_str() {
            "github" => Some(format!(
                "https://github.com/{}/{}/commit/{}",
                owner, repo, sha
            )),
            "gitlab" => Some(format!(
                "https://gitlab.com/{}/{}/-/commit/{}",
                owner, repo, sha
            )),
            _ => None,
        }
    }

    /// Check if a commit author is a known bot.
    fn is_bot(name: &str, email: &str) -> bool {
        let name_lower = name.to_lowercase();
        let email_lower = email.to_lowercase();

        BOT_AUTHORS.iter().any(|b| name_lower == *b) || BOT_EMAILS.iter().any(|b| email_lower == *b)
    }

    /// Check if a commit is a merge commit.
    fn is_merge(message: &str) -> bool {
        message.starts_with("Merge pull request #")
            || message.starts_with("Merge branch ")
            || message.starts_with("Merge remote-tracking branch ")
    }
}
