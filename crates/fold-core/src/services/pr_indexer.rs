//! Pull Request Indexer Service
//!
//! Single unified pipeline for analyzing GitHub pull request diffs and storing
//! them as searchable `MemoryType::Pr` memories linked from `git_pull_requests.memory_id`.
//!
//! Both webhook-queued single-PR analysis (`JobType::AnalyzePullRequest`) and
//! explicit backfill (`JobType::SyncPullRequests`) call this service so there
//! is one code path with deterministic memory IDs and idempotent writes.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use crate::db::{
    self, ChangeType, CreateGitPullRequest, CreateLink, DbPool, GitPullRequest, JobRunControl,
    LinkCreator, LinkType, PrState, Project,
};
use crate::error::{Error, Result};
use crate::models::{MemoryCreate, MemorySource, MemoryType};
use crate::services::github::{GitHubFile, GitHubPullRequestInfo, GitHubService};
use crate::services::{IndexerService, LlmService, MemoryService};

/// Maximum number of impactful files sent to the LLM per pull request.
const MAX_ANALYZED_FILES: usize = 4;

/// Maximum changed files listed directly inside the PR memory's body.
const MAX_CONTENT_FILES: usize = 30;

/// PRs touching more files than this are treated as mechanical (vendoring,
/// mass formatting) for knowledge-graph file linking.
const MAX_LINKED_FILES: usize = 100;

/// Maximum characters of the PR body included in the PR memory content.
const MAX_PR_BODY_CHARS: usize = 2000;

/// Result of analyzing and indexing one pull request.
#[derive(Debug, Clone)]
pub struct PrIndexOutcome {
    pub pr_number: i32,
    pub memory_id: String,
    pub files_total: usize,
    pub files_analyzed: usize,
    pub links_created: usize,
    /// True when a newer full analysis job superseded this run before writing.
    pub superseded: bool,
}

/// Service that analyzes PR diffs and stores linked searchable PR memories.
#[derive(Clone)]
pub struct PrIndexerService {
    db: DbPool,
    memory: MemoryService,
    github: Arc<GitHubService>,
    llm: Arc<LlmService>,
}

impl PrIndexerService {
    pub fn new(
        db: DbPool,
        memory: MemoryService,
        github: Arc<GitHubService>,
        llm: Arc<LlmService>,
    ) -> Self {
        Self {
            db,
            memory,
            github,
            llm,
        }
    }

    /// Deterministic memory ID for a project pull request.
    ///
    /// Re-analyzing a PR on `synchronize` or backfill upserts the same memory
    /// ID in SQLite and Qdrant rather than creating duplicates.
    pub fn pr_memory_id(project_slug: &str, pr_number: i32) -> String {
        IndexerService::path_hash(project_slug, &format!("pr/{}", pr_number))
    }

    /// True when a PR author's GitHub association is trusted to trigger
    /// pre-merge analysis (`OWNER`, `MEMBER`, or `COLLABORATOR`).
    ///
    /// External contributors (`FIRST_TIME_CONTRIBUTOR`, `CONTRIBUTOR`, `NONE`,
    /// `MANNEQUIN`, or missing) are only indexed once their PR is merged, so
    /// untrusted PRs on public repositories cannot inject content into
    /// searchable memory or burn LLM budget on every push.
    pub fn is_trusted_author_association(association: Option<&str>) -> bool {
        matches!(
            association
                .map(|s| s.trim().to_ascii_uppercase())
                .as_deref(),
            Some("OWNER" | "MEMBER" | "COLLABORATOR")
        )
    }

    /// Rank PR files by impact (`additions + deletions`), filtering out
    /// lockfiles, generated/vendored paths, `.fold/` metadata, and tiny edits.
    pub fn select_top_files(files: &[GitHubFile]) -> Vec<&GitHubFile> {
        let mut ranked: Vec<&GitHubFile> = files
            .iter()
            .filter(|f| {
                let path = f.filename.to_lowercase();
                !path.contains("lock")
                    && !path.contains(".min.")
                    && !path.ends_with(".map")
                    && !path.starts_with("vendor/")
                    && !path.starts_with("node_modules/")
                    && !path.starts_with(".fold/")
                    && (f.additions + f.deletions) > 2
            })
            .collect();

        ranked.sort_by(|a, b| {
            (b.additions + b.deletions)
                .cmp(&(a.additions + a.deletions))
                .then_with(|| a.filename.cmp(&b.filename))
        });

        ranked.into_iter().take(MAX_ANALYZED_FILES).collect()
    }

    /// Upsert a `git_pull_requests` row from GitHub REST metadata without
    /// clobbering any previously generated analysis or memory link.
    pub async fn upsert_from_github_info(
        db: &DbPool,
        project_id: &str,
        info: &GitHubPullRequestInfo,
    ) -> Result<GitPullRequest> {
        let state = if info.merged_at.is_some() {
            PrState::Merged
        } else if info.state == "closed" {
            PrState::Closed
        } else {
            PrState::Open
        };

        db::upsert_git_pull_request(
            db,
            CreateGitPullRequest {
                id: crate::models::new_id(),
                project_id: project_id.to_string(),
                number: info.number as i32,
                title: info.title.clone(),
                description: None,
                state,
                author: info.user.as_ref().map(|u| u.login.clone()),
                source_branch: Some(info.head.branch.clone()),
                target_branch: Some(info.base.branch.clone()),
                created_at: info.created_at.clone(),
                merged_at: info.merged_at.clone(),
            },
        )
        .await
    }

    /// Fetch a PR's diff from GitHub, analyze its top impactful files with the
    /// LLM, store a searchable `MemoryType::Pr` memory, persist the analysis
    /// and `memory_id` on `git_pull_requests`, and link touched file memories.
    ///
    /// When `worker_id` is supplied, checks cooperative pause/cancel run
    /// control between LLM calls so a paused project or cancelled job stops
    /// cleanly at a safe boundary.
    pub async fn index_pull_request(
        &self,
        project: &Project,
        pr: &GitPullRequest,
        access_token: &str,
        job_id: &str,
        pr_body: Option<&str>,
        worker_id: Option<&str>,
    ) -> Result<PrIndexOutcome> {
        if project.provider != "github" {
            return Err(Error::Validation(format!(
                "Pull request analysis only supports GitHub projects (got '{}')",
                project.provider
            )));
        }

        let owner = project
            .remote_owner
            .as_deref()
            .ok_or_else(|| Error::Internal("Project has no remote_owner configured".into()))?;
        let repo = project
            .remote_repo
            .as_deref()
            .ok_or_else(|| Error::Internal("Project has no remote_repo configured".into()))?;

        let files = self
            .github
            .get_pull_request_files(owner, repo, pr.number as u32, access_token)
            .await?;

        let top_files = Self::select_top_files(&files);

        info!(
            project = %project.slug,
            pr_number = pr.number,
            files_total = files.len(),
            files_selected = top_files.len(),
            "Analyzing pull request files"
        );

        let mut analyses = Vec::new();
        let mut analyzed_filenames = Vec::new();
        let mut last_llm_error: Option<Error> = None;

        for file in &top_files {
            if let Some(wid) = worker_id {
                self.check_run_control(job_id, wid).await?;
            }

            match self
                .llm
                .summarize_pr_diff_for_indexing_job(
                    &project.id,
                    job_id,
                    &pr.title,
                    &file.filename,
                    &file.status,
                    file.additions,
                    file.deletions,
                    file.patch.as_deref(),
                )
                .await
            {
                Ok(analysis) => {
                    analyses.push(format!(
                        "**{}** (+{}, -{})\n{}",
                        file.filename, file.additions, file.deletions, analysis
                    ));
                    analyzed_filenames.push(file.filename.clone());
                }
                Err(e) if matches!(e, Error::LlmUnavailable(_)) => {
                    warn!(
                        project = %project.slug,
                        pr_number = pr.number,
                        file = %file.filename,
                        error = %e,
                        "LLM provider unavailable while analyzing PR file diff, stopping pass"
                    );
                    return Err(e);
                }
                Err(e) => {
                    warn!(
                        project = %project.slug,
                        pr_number = pr.number,
                        file = %file.filename,
                        error = %e,
                        "Failed to analyze PR file diff"
                    );
                    last_llm_error = Some(e);
                }
            }
        }

        // If there were impactful files to analyze and every LLM call failed,
        // propagate the error so the job retries with backoff instead of
        // storing an empty placeholder and marking the PR as done.
        if !top_files.is_empty() && analyses.is_empty() {
            return Err(last_llm_error.unwrap_or_else(|| {
                Error::Internal(format!("Failed to analyze any file in PR #{}", pr.number))
            }));
        }

        let analysis_text = if !analyses.is_empty() {
            analyses.join("\n\n---\n\n")
        } else {
            Self::fallback_analysis_text(&files, pr_body)
        };

        let pr_url = format!("https://github.com/{}/{}/pull/{}", owner, repo, pr.number);
        let content = Self::build_memory_content(pr, &pr_url, pr_body, &analysis_text, &files);
        let content_hash = hex::encode(Sha256::digest(content.as_bytes()));

        let mut metadata = HashMap::new();
        metadata.insert("pr_number".to_string(), serde_json::json!(pr.number));
        metadata.insert("pr_state".to_string(), serde_json::json!(pr.state));
        metadata.insert("content_hash".to_string(), serde_json::json!(content_hash));
        metadata.insert("url".to_string(), serde_json::json!(pr_url));
        metadata.insert("files_count".to_string(), serde_json::json!(files.len()));
        if let Some(ref src) = pr.source_branch {
            metadata.insert("source_branch".to_string(), serde_json::json!(src));
        }
        if let Some(ref tgt) = pr.target_branch {
            metadata.insert("target_branch".to_string(), serde_json::json!(tgt));
        }
        if let Some(ref merged) = pr.merged_at {
            metadata.insert("merged_at".to_string(), serde_json::json!(merged));
        }
        if !files.is_empty() {
            let paths: Vec<&str> = files
                .iter()
                .take(MAX_LINKED_FILES)
                .map(|f| f.filename.as_str())
                .collect();
            metadata.insert("files".to_string(), serde_json::json!(paths));
        }
        if !analyzed_filenames.is_empty() {
            metadata.insert(
                "analyzed_files".to_string(),
                serde_json::json!(analyzed_filenames),
            );
        }

        let created_at = DateTime::parse_from_rfc3339(&pr.created_at)
            .map(|d| d.with_timezone(&Utc))
            .ok();
        let memory_id = Self::pr_memory_id(&project.slug, pr.number);

        let memory_data = MemoryCreate {
            id: Some(memory_id.clone()),
            memory_type: MemoryType::Pr,
            content,
            embedding_content: None,
            author: pr.author.clone(),
            source: Some(MemorySource::Git),
            title: Some(format!("PR #{}: {}", pr.number, pr.title)),
            tags: vec!["pr".to_string(), "pull-request".to_string()],
            metadata,
            created_at,
            updated_at: Some(Utc::now()),
            ..Default::default()
        };

        // Guard against stale writes before touching Qdrant/SQLite: if a newer
        // full analysis job for this PR was queued (or finished) while we were
        // running LLM calls, do not overwrite it with an older diff.
        if db::has_newer_full_pr_analysis_job(&self.db, &project.id, pr.number, job_id).await? {
            info!(
                project = %project.slug,
                pr_number = pr.number,
                job_id,
                "Skipping PR memory write because a newer analysis job exists"
            );
            return Ok(PrIndexOutcome {
                pr_number: pr.number,
                memory_id,
                files_total: files.len(),
                files_analyzed: analyzed_filenames.len(),
                links_created: 0,
                superseded: true,
            });
        }

        let memory = self
            .memory
            .add_for_indexing_job(&project.id, &project.slug, job_id, memory_data, false)
            .await?;

        db::update_pr_analysis(&self.db, &project.id, pr.number, &analysis_text, &memory.id)
            .await?;

        let links_created = if files.is_empty() || files.len() > MAX_LINKED_FILES {
            0
        } else {
            self.link_changed_files(project, &memory.id, pr.number, &files)
                .await
        };

        info!(
            project = %project.slug,
            pr_number = pr.number,
            memory_id = %memory.id,
            files_total = files.len(),
            files_analyzed = analyzed_filenames.len(),
            links_created,
            "Indexed pull request as searchable memory"
        );

        Ok(PrIndexOutcome {
            pr_number: pr.number,
            memory_id: memory.id,
            files_total: files.len(),
            files_analyzed: analyzed_filenames.len(),
            links_created,
            superseded: false,
        })
    }

    /// Refresh an already-indexed PR memory's metadata and header (state,
    /// title, merged timestamp, optional body) without making any GitHub API
    /// or LLM calls.
    ///
    /// Returns `Ok(None)` if the PR does not yet have both stored analysis
    /// (`description`) and a linked `memory_id`.
    pub async fn refresh_pr_memory_metadata(
        &self,
        project: &Project,
        pr: &GitPullRequest,
        job_id: &str,
        pr_body: Option<&str>,
    ) -> Result<Option<PrIndexOutcome>> {
        let Some(analysis_text) = pr.description.as_deref().filter(|s| !s.trim().is_empty()) else {
            return Ok(None);
        };
        let Some(existing_memory_id) = pr.memory_id.as_deref() else {
            return Ok(None);
        };

        let pr_url = match (
            project.remote_owner.as_deref(),
            project.remote_repo.as_deref(),
        ) {
            (Some(owner), Some(repo)) => {
                format!("https://github.com/{}/{}/pull/{}", owner, repo, pr.number)
            }
            _ => format!("pr/{}", pr.number),
        };

        // Preserve file metadata and changed-files list from the existing memory if available.
        let existing_memory = db::get_memory(&self.db, existing_memory_id).await.ok();
        let mut metadata: HashMap<String, serde_json::Value> = existing_memory
            .as_ref()
            .and_then(|m| m.metadata.as_deref())
            .and_then(|raw| serde_json::from_str::<HashMap<String, serde_json::Value>>(raw).ok())
            .unwrap_or_default();

        let existing_files_section = existing_memory
            .as_ref()
            .and_then(|m| m.content.as_deref())
            .and_then(|c| {
                c.find("\n## Changed Files (")
                    .map(|idx| c[idx..].to_string())
            });

        let mut content = Self::build_memory_content(pr, &pr_url, pr_body, analysis_text, &[]);
        if let Some(files_section) = existing_files_section {
            content.push_str(&files_section);
        }

        let content_hash = hex::encode(Sha256::digest(content.as_bytes()));
        metadata.insert("pr_number".to_string(), serde_json::json!(pr.number));
        metadata.insert("pr_state".to_string(), serde_json::json!(pr.state));
        metadata.insert("content_hash".to_string(), serde_json::json!(content_hash));
        metadata.insert("url".to_string(), serde_json::json!(pr_url));
        if let Some(ref src) = pr.source_branch {
            metadata.insert("source_branch".to_string(), serde_json::json!(src));
        }
        if let Some(ref tgt) = pr.target_branch {
            metadata.insert("target_branch".to_string(), serde_json::json!(tgt));
        }
        if let Some(ref merged) = pr.merged_at {
            metadata.insert("merged_at".to_string(), serde_json::json!(merged));
        } else {
            metadata.remove("merged_at");
        }

        let files_total = metadata
            .get("files_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;
        let created_at = DateTime::parse_from_rfc3339(&pr.created_at)
            .map(|d| d.with_timezone(&Utc))
            .ok();
        let memory_id = Self::pr_memory_id(&project.slug, pr.number);

        let memory_data = MemoryCreate {
            id: Some(memory_id.clone()),
            memory_type: MemoryType::Pr,
            content,
            embedding_content: None,
            author: pr.author.clone(),
            source: Some(MemorySource::Git),
            title: Some(format!("PR #{}: {}", pr.number, pr.title)),
            tags: vec!["pr".to_string(), "pull-request".to_string()],
            metadata,
            created_at,
            updated_at: Some(Utc::now()),
            ..Default::default()
        };

        let memory = self
            .memory
            .add_for_indexing_job(&project.id, &project.slug, job_id, memory_data, false)
            .await?;

        db::update_pr_analysis(&self.db, &project.id, pr.number, analysis_text, &memory.id).await?;

        info!(
            project = %project.slug,
            pr_number = pr.number,
            state = %pr.state,
            memory_id = %memory.id,
            "Refreshed pull request memory metadata without LLM calls"
        );

        Ok(Some(PrIndexOutcome {
            pr_number: pr.number,
            memory_id: memory.id,
            files_total,
            files_analyzed: 0,
            links_created: 0,
            superseded: false,
        }))
    }

    async fn check_run_control(&self, job_id: &str, worker_id: &str) -> Result<()> {
        match db::job_run_control(&self.db, job_id).await? {
            JobRunControl::Continue => Ok(()),
            JobRunControl::Cancelled => Err(Error::Internal("CANCELLED".to_owned())),
            JobRunControl::ProjectPaused => {
                if db::pause_job_for_project(&self.db, job_id, worker_id)
                    .await?
                    .is_some()
                {
                    Err(Error::Internal("PAUSED:project".to_owned()))
                } else {
                    match db::job_run_control(&self.db, job_id).await? {
                        JobRunControl::Continue => Ok(()),
                        JobRunControl::Cancelled => Err(Error::Internal("CANCELLED".to_owned())),
                        JobRunControl::ProjectPaused => {
                            Err(Error::Internal("PAUSED:project".to_owned()))
                        }
                    }
                }
            }
        }
    }

    fn fallback_analysis_text(files: &[GitHubFile], pr_body: Option<&str>) -> String {
        if let Some(body) = pr_body.map(str::trim).filter(|b| !b.is_empty()) {
            let preview: String = body.chars().take(MAX_PR_BODY_CHARS).collect();
            return preview;
        }
        if files.is_empty() {
            return "No file changes recorded for this pull request.".to_string();
        }
        let summary_list: Vec<String> = files
            .iter()
            .take(10)
            .map(|f| format!("{} (+{}, -{})", f.filename, f.additions, f.deletions))
            .collect();
        format!(
            "No major code diff files analyzed ({} files changed: {}).",
            files.len(),
            summary_list.join(", ")
        )
    }

    fn build_memory_content(
        pr: &GitPullRequest,
        pr_url: &str,
        pr_body: Option<&str>,
        analysis_text: &str,
        files: &[GitHubFile],
    ) -> String {
        let mut content = format!(
            "Pull Request #{}: {}\nState: {}\n",
            pr.number, pr.title, pr.state
        );
        if let Some(ref author) = pr.author {
            content.push_str(&format!("Author: {}\n", author));
        }
        if let (Some(ref src), Some(ref tgt)) = (&pr.source_branch, &pr.target_branch) {
            content.push_str(&format!("Branches: {} -> {}\n", src, tgt));
        }
        if let Some(ref merged) = pr.merged_at {
            content.push_str(&format!("Merged: {}\n", merged));
        }
        content.push_str(&format!("Link: {}\n", pr_url));

        if let Some(body) = pr_body.map(str::trim).filter(|b| !b.is_empty()) {
            let preview: String = body.chars().take(MAX_PR_BODY_CHARS).collect();
            if preview != analysis_text {
                content.push_str("\n## Description\n\n");
                content.push_str(&preview);
                content.push('\n');
            }
        }

        content.push_str("\n## Diff Analysis\n\n");
        content.push_str(analysis_text);
        content.push('\n');

        if !files.is_empty() {
            content.push_str(&format!("\n## Changed Files ({})\n", files.len()));
            for file in files.iter().take(MAX_CONTENT_FILES) {
                content.push_str(&format!(
                    "- {} ({}, +{}, -{})\n",
                    file.filename, file.status, file.additions, file.deletions
                ));
            }
            if files.len() > MAX_CONTENT_FILES {
                content.push_str(&format!(
                    "... and {} more\n",
                    files.len() - MAX_CONTENT_FILES
                ));
            }
        }

        content
    }

    async fn link_changed_files(
        &self,
        project: &Project,
        memory_id: &str,
        pr_number: i32,
        files: &[GitHubFile],
    ) -> usize {
        let mut candidates: HashMap<String, &GitHubFile> = HashMap::new();
        for file in files {
            candidates.insert(
                IndexerService::path_hash(&project.slug, &file.filename),
                file,
            );
        }

        if candidates.is_empty() {
            return 0;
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
                    pr_number,
                    error = %e,
                    "Failed to resolve file memories for PR links"
                );
                return 0;
            }
        };

        let links: Vec<CreateLink> = existing
            .iter()
            .filter_map(|target_id| {
                let file = candidates.get(target_id)?;
                let change_type = match file.status.as_str() {
                    "added" => Some(ChangeType::Added),
                    "removed" => Some(ChangeType::Deleted),
                    "modified" | "renamed" | "copied" | "changed" => Some(ChangeType::Modified),
                    other => ChangeType::from_str(other),
                };
                Some(CreateLink {
                    id: crate::models::new_id(),
                    project_id: project.id.clone(),
                    source_id: memory_id.to_string(),
                    target_id: target_id.clone(),
                    link_type: LinkType::Modifies,
                    created_by: LinkCreator::System,
                    confidence: None,
                    context: Some(format!(
                        "PR #{} {} {}",
                        pr_number, file.status, file.filename
                    )),
                    change_type,
                    additions: Some(file.additions),
                    deletions: Some(file.deletions),
                })
            })
            .collect();

        if links.is_empty() {
            return 0;
        }

        match db::create_links_batch(&self.db, links).await {
            Ok(created) => {
                debug!(
                    pr_number,
                    links = created.len(),
                    "Linked PR memory to modified file memories"
                );
                created.len()
            }
            Err(e) => {
                warn!(pr_number, error = %e, "Failed to create PR file links");
                0
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(filename: &str, additions: i32, deletions: i32) -> GitHubFile {
        GitHubFile {
            filename: filename.to_string(),
            status: "modified".to_string(),
            additions,
            deletions,
            patch: Some("@@ -1,1 +1,2 @@\n+line".to_string()),
        }
    }

    #[test]
    fn select_top_files_filters_noise_and_ranks_by_impact() {
        let files = vec![
            file("Cargo.lock", 500, 100),
            file("dist/app.min.js", 400, 0),
            file("dist/app.js.map", 300, 0),
            file("vendor/lib.go", 200, 0),
            file("node_modules/pkg/index.js", 200, 0),
            file(".fold/meta.md", 100, 0),
            file("src/tiny.rs", 1, 1), // <= 2 lines excluded
            file("src/a.rs", 10, 5),
            file("src/b.rs", 50, 20),
            file("src/c.rs", 30, 10),
            file("src/d.rs", 5, 5),
            file("src/e.rs", 100, 0),
        ];

        let top: Vec<&str> = PrIndexerService::select_top_files(&files)
            .into_iter()
            .map(|f| f.filename.as_str())
            .collect();
        assert_eq!(top, vec!["src/e.rs", "src/b.rs", "src/c.rs", "src/a.rs"]);
    }

    #[test]
    fn pr_memory_id_is_deterministic_per_project_and_pr() {
        let a1 = PrIndexerService::pr_memory_id("proj-a", 42);
        let a2 = PrIndexerService::pr_memory_id("proj-a", 42);
        let b = PrIndexerService::pr_memory_id("proj-a", 43);
        let c = PrIndexerService::pr_memory_id("proj-b", 42);
        assert_eq!(a1, a2);
        assert_ne!(a1, b);
        assert_ne!(a1, c);
        assert!(uuid::Uuid::parse_str(&a1).is_ok());
    }

    #[test]
    fn trusted_author_association_allows_repo_members_only() {
        assert!(PrIndexerService::is_trusted_author_association(Some(
            "OWNER"
        )));
        assert!(PrIndexerService::is_trusted_author_association(Some(
            "MEMBER"
        )));
        assert!(PrIndexerService::is_trusted_author_association(Some(
            "COLLABORATOR"
        )));
        assert!(PrIndexerService::is_trusted_author_association(Some(
            "member"
        )));

        assert!(!PrIndexerService::is_trusted_author_association(Some(
            "CONTRIBUTOR"
        )));
        assert!(!PrIndexerService::is_trusted_author_association(Some(
            "FIRST_TIME_CONTRIBUTOR"
        )));
        assert!(!PrIndexerService::is_trusted_author_association(Some(
            "NONE"
        )));
        assert!(!PrIndexerService::is_trusted_author_association(Some(
            "MANNEQUIN"
        )));
        assert!(!PrIndexerService::is_trusted_author_association(None));
    }
}
