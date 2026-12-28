//! Commit Indexer Service
//!
//! Indexes git commits as searchable memories. Each commit gets a deterministic
//! memory ID derived from its SHA, preventing duplicates across re-syncs.
//! Content is the raw commit message plus the list of changed files, read from
//! the local clone (no LLM, no diffs). Each commit memory is linked to the file
//! memories it touched. Bot and merge commits are filtered.

use std::collections::HashMap;
use std::path::Path;

use chrono::{DateTime, Utc};
use tracing::{debug, info, warn};

use crate::db::{self, ChangeType, CreateLink, DbPool, LinkCreator, LinkType, Project};
use crate::error::{Error, Result};
use crate::models::{MemoryCreate, MemorySource, MemoryType};
use crate::services::github::GitHubCommit;
use crate::services::IndexerService;

use super::MemoryService;

/// Most file paths listed in a commit memory's content and embedding. The
/// full list still goes to metadata and the git_commits table.
const MAX_EMBED_FILES: usize = 30;

/// Commits touching more files than this are treated as mechanical
/// (vendoring, mass formatting, generated code): the file list is stored
/// but no links are created, since such commits are rarely what a search
/// is after and would spam every touched file with a link.
const MAX_LINKED_FILES: usize = 100;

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
    ///
    /// An embedding outage is returned as the error it is, so the sync stops
    /// where it is and its cursor stays put. Passing over the commit would
    /// lose it for good: the next sync starts after it. Any other failure is
    /// one commit's own and only that commit is left out.
    ///
    /// `clone_root` points at the local clone; it is used to read each
    /// commit's changed files (one parent diff, no network). When absent,
    /// or when a SHA is not present locally, the commit is indexed without
    /// a file list.
    pub async fn index_commits(
        &self,
        project: &Project,
        commits: &[GitHubCommit],
        force: bool,
        clone_root: Option<&Path>,
        job_id: &str,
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

            // Changed files from the local clone. None when no clone is
            // available or the SHA is not present locally (stale clone).
            let changed_files = match clone_root {
                Some(root) => {
                    let files =
                        fold_git::get_commit_changed_files_async(root.to_path_buf(), sha.clone())
                            .await;
                    if files.is_none() {
                        debug!(
                            sha = %&sha[..7.min(sha.len())],
                            "Commit not in local clone; indexing without file list"
                        );
                    }
                    files
                }
                None => None,
            };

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
            if let Some(files) = &changed_files {
                metadata.insert("files_count".to_string(), serde_json::json!(files.len()));
                let paths: Vec<&str> = files
                    .iter()
                    .take(MAX_LINKED_FILES)
                    .map(|f| f.path.as_str())
                    .collect();
                metadata.insert("files".to_string(), serde_json::json!(paths));
            }

            // Content carries a pointer to the commit, the full message,
            // then the changed files, so a search hit is self-contained.
            let mut content = format!(
                "Commit: {}\nAuthor: {} <{}>\nDate: {}\n",
                sha, author_name, author_email, commit.commit.author.date
            );
            if let Some(url) = &commit_url {
                content.push_str(&format!("Link: {}\n", url));
            }
            content.push('\n');
            content.push_str(message);
            if let Some(files) = &changed_files {
                if !files.is_empty() {
                    content.push_str(&format!("\n\nFiles changed ({}):\n", files.len()));
                    for f in files.iter().take(MAX_EMBED_FILES) {
                        content.push_str(&format!("- {} ({})\n", f.path, f.change));
                    }
                    if files.len() > MAX_EMBED_FILES {
                        content
                            .push_str(&format!("... and {} more\n", files.len() - MAX_EMBED_FILES));
                    }
                }
            }

            // Embeddings use the commit message only. Folding changed file
            // paths into the vector pulled sibling commits that touch the same
            // files together in embedding space, drowning out the distinctive
            // message wording (an exact-subject query could land the target at
            // rank 2 behind a near-identical sibling). File-scoped retrieval is
            // served by the `files` metadata filter instead; the displayed
            // content still lists the files, so hits stay self-contained.
            let embedding_content = message.clone();

            // Create the memory
            let memory_data = MemoryCreate {
                id: Some(memory_id.clone()),
                memory_type: MemoryType::Commit,
                content,
                embedding_content: Some(embedding_content),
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
                .add_for_indexing_job(&project.id, &project.slug, job_id, memory_data, false)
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
                            files_changed: changed_files.as_ref().map(|files| {
                                serde_json::json!(files
                                    .iter()
                                    .map(|f| f.path.as_str())
                                    .collect::<Vec<_>>())
                                .to_string()
                            }),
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

                    // Link the commit memory to the file memories it touched.
                    if let Some(files) = &changed_files {
                        if files.len() > MAX_LINKED_FILES {
                            debug!(
                                sha = %&sha[..7.min(sha.len())],
                                files = files.len(),
                                "Mechanical commit; skipping file links"
                            );
                        } else if !files.is_empty() {
                            self.link_changed_files(project, &memory.id, sha, files)
                                .await;
                        }
                    }

                    result.indexed += 1;
                }
                Err(e @ Error::EmbeddingUnavailable(_)) => return Err(e),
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

    /// Link a commit memory to the file memories it touched.
    ///
    /// File memory IDs are deterministic (path hash of slug + relative
    /// path), so no search is needed: compute each candidate ID and keep
    /// the ones that exist in the index. Deleted or unindexed files have
    /// no memory and are skipped naturally.
    async fn link_changed_files(
        &self,
        project: &Project,
        memory_id: &str,
        sha: &str,
        files: &[fold_git::CommitFileChange],
    ) -> usize {
        let mut candidates: HashMap<String, &fold_git::CommitFileChange> = HashMap::new();
        for change in files {
            candidates.insert(
                IndexerService::path_hash(&project.slug, &change.path),
                change,
            );
        }

        let ids: Vec<&String> = candidates.keys().collect();
        let placeholders = vec!["?"; ids.len()].join(",");
        let sql = format!(
            "SELECT id FROM memories WHERE project_id = ? AND id IN ({})",
            placeholders
        );
        let mut query = sqlx::query_scalar::<_, String>(&sql).bind(&project.id);
        for id in &ids {
            query = query.bind(id.as_str());
        }
        let existing = match query.fetch_all(&self.db).await {
            Ok(rows) => rows,
            Err(e) => {
                warn!(
                    sha = %&sha[..7.min(sha.len())],
                    error = %e,
                    "Failed to resolve file memories for commit links"
                );
                return 0;
            }
        };

        let short_sha = &sha[..7.min(sha.len())];
        let links: Vec<CreateLink> = existing
            .iter()
            .filter_map(|target_id| {
                let change = candidates.get(target_id)?;
                Some(CreateLink {
                    id: crate::models::new_id(),
                    project_id: project.id.clone(),
                    source_id: memory_id.to_string(),
                    target_id: target_id.clone(),
                    link_type: LinkType::Modifies,
                    created_by: LinkCreator::System,
                    confidence: None,
                    context: Some(format!(
                        "commit {} {} {}",
                        short_sha, change.change, change.path
                    )),
                    change_type: ChangeType::from_str(change.change),
                    additions: None,
                    deletions: None,
                })
            })
            .collect();

        match db::create_links_batch(&self.db, links).await {
            Ok(created) => {
                debug!(
                    sha = %short_sha,
                    links = created.len(),
                    "Linked commit to file memories"
                );
                created.len()
            }
            Err(e) => {
                warn!(sha = %short_sha, error = %e, "Failed to create commit file links");
                0
            }
        }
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
