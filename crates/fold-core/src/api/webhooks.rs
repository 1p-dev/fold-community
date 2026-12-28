//! Webhooks Routes
//!
//! Webhook handlers for file source providers (GitHub, GitLab, etc.).
//!
//! Uses the FileSourceProvider abstraction for signature verification
//! and event parsing, allowing new providers to be added easily.
//!
//! Routes:
//! - POST /webhooks/github/:repo_id - Handle GitHub webhook
//! - POST /webhooks/gitlab/:repo_id - Handle GitLab webhook

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
    Json, Router,
};
use chrono::Utc;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use uuid::Uuid;

use crate::{db, AppState, Error, Result};

type HmacSha256 = Hmac<Sha256>;

/// Build webhook routes.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/github/:repo_id", post(handle_github_webhook))
        .route("/gitlab/:repo_id", post(handle_gitlab_webhook))
}

// ============================================================================
// Request/Response Types
// ============================================================================

/// Webhook response.
#[derive(Debug, Serialize)]
pub struct WebhookResponse {
    pub status: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<Uuid>,
}

// ============================================================================
// GitHub Webhook Types
// ============================================================================

/// GitHub webhook payload (simplified).
#[derive(Debug, Deserialize)]
pub struct GitHubWebhookPayload {
    pub action: Option<String>,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    pub repository: Option<GitHubRepository>,
    pub sender: Option<GitHubUser>,
    pub commits: Option<Vec<GitHubCommit>>,
    pub head_commit: Option<GitHubCommit>,
    pub pull_request: Option<GitHubPullRequest>,
}

#[derive(Debug, Deserialize)]
pub struct GitHubRepository {
    pub id: i64,
    pub name: String,
    pub full_name: String,
    pub default_branch: String,
}

#[derive(Debug, Deserialize)]
pub struct GitHubUser {
    pub id: i64,
    pub login: String,
}

#[derive(Debug, Deserialize)]
pub struct GitHubCommit {
    pub id: String,
    pub message: String,
    pub author: GitHubCommitAuthor,
    pub added: Option<Vec<String>>,
    pub removed: Option<Vec<String>>,
    pub modified: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct GitHubCommitAuthor {
    pub name: String,
    pub email: String,
}

#[derive(Debug, Deserialize)]
pub struct GitHubPullRequest {
    pub number: u32,
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    pub state: String,
    #[serde(default)]
    pub author_association: Option<String>,
    pub user: GitHubUser,
    pub head: GitHubPullRequestRef,
    pub base: GitHubPullRequestRef,
    pub merged: Option<bool>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub merged_at: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct GitHubPullRequestRef {
    #[serde(rename = "ref")]
    pub branch: String,
    pub sha: String,
}

// ============================================================================
// GitLab Webhook Types
// ============================================================================

/// GitLab webhook payload (simplified).
#[derive(Debug, Deserialize)]
pub struct GitLabWebhookPayload {
    pub object_kind: String,
    pub event_type: Option<String>,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    pub project: Option<GitLabProject>,
    pub user: Option<GitLabUser>,
    pub commits: Option<Vec<GitLabCommit>>,
    pub object_attributes: Option<GitLabMergeRequest>,
}

#[derive(Debug, Deserialize)]
pub struct GitLabProject {
    pub id: i64,
    pub name: String,
    pub path_with_namespace: String,
    pub default_branch: String,
}

#[derive(Debug, Deserialize)]
pub struct GitLabUser {
    pub id: i64,
    pub username: String,
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub struct GitLabCommit {
    pub id: String,
    pub message: String,
    pub author: GitLabCommitAuthor,
    pub added: Option<Vec<String>>,
    pub removed: Option<Vec<String>>,
    pub modified: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct GitLabCommitAuthor {
    pub name: String,
    pub email: String,
}

#[derive(Debug, Deserialize)]
pub struct GitLabMergeRequest {
    pub iid: u32,
    pub title: String,
    pub state: String,
    pub action: Option<String>,
    pub source_branch: String,
    pub target_branch: String,
}

// ============================================================================
// Path Extractors
// ============================================================================

#[derive(Debug, Deserialize)]
pub struct RepoIdPath {
    pub repo_id: Uuid,
}

// ============================================================================
// Handlers
// ============================================================================

/// Handle GitHub webhook.
///
/// POST /webhooks/github/:repo_id
///
/// Verifies the webhook signature using the FileSourceProvider abstraction
/// and processes the event.
#[axum::debug_handler]
async fn handle_github_webhook(
    State(state): State<AppState>,
    Path(path): Path<RepoIdPath>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<impl IntoResponse> {
    let repo_id = path.repo_id;

    // Get event type
    let event_type = headers
        .get("X-GitHub-Event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown");

    let delivery_id = headers
        .get("X-GitHub-Delivery")
        .and_then(|v| v.to_str().ok());

    tracing::info!(
        repo_id = %repo_id,
        event_type = %event_type,
        delivery = delivery_id.unwrap_or("-"),
        "Received GitHub webhook"
    );
    let reject = |reason: &str| reject("github", repo_id, event_type, delivery_id, reason);

    // Get webhook secret from database
    let webhook_secret = get_github_webhook_secret(&state, repo_id).await?;

    // A project with no configured webhook secret has not enabled webhook
    // ingestion. Accepting unsigned payloads in that case lets any caller
    // who knows (or guesses) a project id spoof commit events, trigger
    // reindex jobs, and otherwise drive the project's pipelines.
    if webhook_secret.is_empty() {
        return Err(reject(
            "Webhooks not enabled for this project (no secret configured)",
        ));
    }

    // Verify signature using the provider abstraction
    if let Some(signature) = headers.get("X-Hub-Signature-256") {
        let signature = signature
            .to_str()
            .map_err(|_| reject("Invalid signature header"))?;

        // Use provider-agnostic verification
        let provider = state
            .providers
            .get("github")
            .ok_or_else(|| Error::Webhook("GitHub provider not available".into()))?;

        if !provider.verify_notification(&body, signature, &webhook_secret) {
            return Err(reject("Signature verification failed"));
        }
    } else {
        return Err(reject("Missing signature header"));
    }

    // Only a verified delivery id may be deduplicated (issue #55).
    let delivery_key = delivery_id.map(|id| format!("github:{id}"));
    if let Some(key) = &delivery_key {
        if delivery_seen(key) {
            return Ok(duplicate_response(
                "github",
                repo_id,
                event_type,
                delivery_id.unwrap_or("-"),
            ));
        }
    }

    // Parse payload
    let payload: GitHubWebhookPayload = serde_json::from_slice(&body)
        .map_err(|e| bad_payload("github", repo_id, event_type, delivery_id, &e))?;

    // Process event
    let job_id = match event_type {
        "push" => process_github_push(&state, repo_id, &payload).await?,
        "pull_request" => process_github_pull_request(&state, repo_id, &payload).await?,
        "ping" => {
            tracing::info!("GitHub webhook ping received");
            None
        }
        _ => {
            tracing::debug!(event_type = %event_type, "Ignoring GitHub event");
            None
        }
    };

    if let Some(key) = &delivery_key {
        remember_delivery(key);
    }

    // Pull request deliveries record the PR row and queue any diff analysis
    // onto the background worker, so answer 202 Accepted immediately rather
    // than holding GitHub's 10-second webhook timeout open.
    if event_type == "pull_request" {
        return Ok((
            StatusCode::ACCEPTED,
            Json(WebhookResponse {
                status: "accepted".into(),
                message: format!("Accepted {} event", event_type),
                job_id,
            }),
        ));
    }

    Ok((
        StatusCode::OK,
        Json(WebhookResponse {
            status: "ok".into(),
            message: format!("Processed {} event", event_type),
            job_id,
        }),
    ))
}

/// Handle GitLab webhook.
///
/// POST /webhooks/gitlab/:repo_id
///
/// Verifies the webhook token and processes the event.
#[axum::debug_handler]
async fn handle_gitlab_webhook(
    State(state): State<AppState>,
    Path(path): Path<RepoIdPath>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<impl IntoResponse> {
    let repo_id = path.repo_id;

    // Get event type
    let event_type = headers
        .get("X-Gitlab-Event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown");

    let delivery_id = headers
        .get("X-Gitlab-Event-UUID")
        .and_then(|v| v.to_str().ok());

    tracing::info!(
        repo_id = %repo_id,
        event_type = %event_type,
        delivery = delivery_id.unwrap_or("-"),
        "Received GitLab webhook"
    );
    let reject = |reason: &str| reject("gitlab", repo_id, event_type, delivery_id, reason);

    // Fetch repository webhook token from database
    let webhook_token = get_gitlab_webhook_token(&state, repo_id).await?;

    // Reject when no webhook token is configured for the project -- the
    // webhook endpoint is not active and accepting unsigned payloads here
    // is a spoofing vector identical to the GitHub case above.
    if webhook_token.is_empty() {
        return Err(reject(
            "Webhooks not enabled for this project (no token configured)",
        ));
    }

    // Verify token (constant-time comparison to avoid leaking it byte-by-byte
    // through response timing).
    let ct_eq = |a: &str, b: &str| -> bool {
        if a.len() != b.len() {
            return false;
        }
        let mut r = 0u8;
        for (x, y) in a.bytes().zip(b.bytes()) {
            r |= x ^ y;
        }
        r == 0
    };
    if let Some(token) = headers.get("X-Gitlab-Token") {
        let token = token
            .to_str()
            .map_err(|_| reject("Invalid token header"))?;
        if !ct_eq(token, &webhook_token) {
            return Err(reject("Invalid webhook token"));
        }
    } else {
        return Err(reject("Missing token header"));
    }

    // Only a verified delivery id may be deduplicated (issue #55).
    let delivery_key = delivery_id.map(|id| format!("gitlab:{id}"));
    if let Some(key) = &delivery_key {
        if delivery_seen(key) {
            return Ok(duplicate_response(
                "gitlab",
                repo_id,
                event_type,
                delivery_id.unwrap_or("-"),
            ));
        }
    }

    // Parse payload
    let payload: GitLabWebhookPayload = serde_json::from_slice(&body)
        .map_err(|e| bad_payload("gitlab", repo_id, event_type, delivery_id, &e))?;

    // Process event
    let job_id = match payload.object_kind.as_str() {
        "push" => process_gitlab_push(&state, repo_id, &payload).await?,
        "merge_request" => process_gitlab_merge_request(&state, repo_id, &payload).await?,
        _ => {
            tracing::debug!(event_type = %payload.object_kind, "Ignoring GitLab event");
            None
        }
    };

    if let Some(key) = &delivery_key {
        remember_delivery(key);
    }

    Ok((
        StatusCode::OK,
        Json(WebhookResponse {
            status: "ok".into(),
            message: format!("Processed {} event", event_type),
            job_id,
        }),
    ))
}

// ============================================================================
// Rejection and duplicate handling (issue #55)
// ============================================================================

/// Reject a webhook delivery: one warn carrying the reason and the ids
/// needed to match it against the sender's delivery log, then a 401.
///
/// A rejection is the sender's problem (a stale hook registration with an
/// old secret, a wrong token, a project that never enabled webhooks), so it
/// must never read as a server error. Before this every rejection was a
/// silent 500: in production a stale second hook on one repo produced 179 ERROR
/// lines a day with no reason anywhere in fold's own logs.
fn reject(
    provider: &str,
    repo_id: Uuid,
    event_type: &str,
    delivery_id: Option<&str>,
    reason: &str,
) -> Error {
    tracing::warn!(
        provider,
        repo_id = %repo_id,
        event_type,
        delivery = delivery_id.unwrap_or("-"),
        reason,
        "Rejected webhook delivery"
    );
    Error::WebhookRejected(reason.to_string())
}

/// A verified delivery whose payload does not parse: logged like a
/// rejection, answered 400.
fn bad_payload(
    provider: &str,
    repo_id: Uuid,
    event_type: &str,
    delivery_id: Option<&str>,
    error: &serde_json::Error,
) -> Error {
    tracing::warn!(
        provider,
        repo_id = %repo_id,
        event_type,
        delivery = delivery_id.unwrap_or("-"),
        error = %error,
        "Rejected webhook delivery: payload does not parse"
    );
    Error::Validation(format!("Invalid webhook payload: {error}"))
}

/// How many verified delivery ids are remembered per process.
const RECENT_DELIVERIES_CAPACITY: usize = 1024;

/// Recently processed delivery ids, so a sender's redelivery of an event
/// that already went through is acknowledged without running it twice.
///
/// Ids are remembered only after the event was processed successfully, so
/// a delivery that failed part-way is still processed when the sender
/// retries it. The set is per process and bounded, which covers a sender's
/// retry window; two hook registrations on the same repository send
/// different ids and are not duplicates in this sense (a stale one fails
/// the signature check instead). Only verified deliveries reach this, so
/// an unauthenticated caller cannot poison the set.
struct RecentDeliveries {
    order: std::collections::VecDeque<String>,
    seen: std::collections::HashSet<String>,
    capacity: usize,
}

impl RecentDeliveries {
    fn new(capacity: usize) -> Self {
        Self {
            order: std::collections::VecDeque::with_capacity(capacity),
            seen: std::collections::HashSet::with_capacity(capacity),
            capacity,
        }
    }

    fn contains(&self, key: &str) -> bool {
        self.seen.contains(key)
    }

    fn remember(&mut self, key: String) {
        if !self.seen.insert(key.clone()) {
            return;
        }
        self.order.push_back(key);
        while self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
    }
}

static RECENT_DELIVERIES: once_cell::sync::Lazy<std::sync::Mutex<RecentDeliveries>> =
    once_cell::sync::Lazy::new(|| {
        std::sync::Mutex::new(RecentDeliveries::new(RECENT_DELIVERIES_CAPACITY))
    });

fn delivery_seen(key: &str) -> bool {
    RECENT_DELIVERIES
        .lock()
        .map(|recent| recent.contains(key))
        .unwrap_or(false)
}

fn remember_delivery(key: &str) {
    if let Ok(mut recent) = RECENT_DELIVERIES.lock() {
        recent.remember(key.to_string());
    }
}

/// The 200 answered to a redelivery of an already processed event.
fn duplicate_response(
    provider: &str,
    repo_id: Uuid,
    event_type: &str,
    delivery_id: &str,
) -> (StatusCode, Json<WebhookResponse>) {
    tracing::info!(
        provider,
        repo_id = %repo_id,
        event_type,
        delivery = delivery_id,
        "Duplicate webhook delivery acknowledged without processing"
    );
    (
        StatusCode::OK,
        Json(WebhookResponse {
            status: "duplicate".into(),
            message: format!("Delivery already processed ({} event)", event_type),
            job_id: None,
        }),
    )
}

// ============================================================================
// Verification Functions
// ============================================================================

/// Get GitHub webhook secret for a project.
async fn get_github_webhook_secret(state: &AppState, project_id: Uuid) -> Result<String> {
    let secret = db::get_webhook_secret(&state.db, &project_id.to_string()).await?;
    Ok(secret.unwrap_or_default())
}

/// Verify GitHub webhook signature.
fn verify_github_signature(body: &[u8], secret: &str, signature: &str) -> Result<()> {
    let signature = signature
        .strip_prefix("sha256=")
        .ok_or_else(|| Error::Webhook("Invalid signature format".into()))?;

    let expected =
        hex::decode(signature).map_err(|_| Error::Webhook("Invalid signature hex".into()))?;

    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .map_err(|_| Error::Webhook("Invalid secret".into()))?;
    mac.update(body);

    mac.verify_slice(&expected)
        .map_err(|_| Error::Webhook("Signature verification failed".into()))?;

    Ok(())
}

/// Get GitLab webhook token for a project.
async fn get_gitlab_webhook_token(state: &AppState, project_id: Uuid) -> Result<String> {
    // GitLab uses the same secret field as GitHub
    let secret = db::get_webhook_secret(&state.db, &project_id.to_string()).await?;
    Ok(secret.unwrap_or_default())
}

// ============================================================================
// Event Processing Functions
// ============================================================================

/// The most commits a push makes the server index, newest first.
///
/// A push normally brings a handful and the sync stops at the last commit it
/// indexed. A project whose commits were never synced since it was created can
/// be thousands behind; embedding all of those is for a person to start
/// (`POST /projects/:id/sync-commits`), as with any other work above this bound.
const MAX_COMMITS_PER_PUSH: u64 = crate::services::SELF_INITIATED_REEMBED_BOUND;

/// Queue the commit sync that turns the pushed commits into memories.
///
/// A failure is logged and nothing more: the files of the push still have to
/// be indexed, and the next push syncs these commits too.
async fn queue_commit_sync(state: &AppState, project: &db::Project) {
    let admission = db::admit_project_work(
        &state.db,
        db::CreateJob::new(crate::models::new_id(), db::JobType::SyncCommits)
            .with_project(project.id.clone())
            .with_payload(serde_json::json!({ "force": false, "limit": MAX_COMMITS_PER_PUSH })),
        db::DeferredWorkIntent::sync_commits(false),
    )
    .await;
    match admission {
        Ok(admission) => tracing::info!(
            project = %project.slug,
            job_id = admission.job().map(|job| job.id.as_str()).unwrap_or("-"),
            created = admission.is_created(),
            deferred = admission.is_deferred(),
            "Commit sync requested by push"
        ),
        Err(e) => {
            tracing::warn!(project = %project.slug, error = %e, "Failed to queue commit sync for push")
        }
    }
}

/// Process GitHub push event.
async fn process_github_push(
    state: &AppState,
    project_id: Uuid,
    payload: &GitHubWebhookPayload,
) -> Result<Option<Uuid>> {
    let git_ref = payload.git_ref.as_deref().unwrap_or("");
    let commits = payload.commits.as_ref().map(|c| c.len()).unwrap_or(0);

    tracing::info!(
        project_id = %project_id,
        git_ref = %git_ref,
        commits = commits,
        "Processing GitHub push"
    );

    // Get project from database (project IS the repository now)
    let project_id_str = project_id.to_string();
    let project = db::get_project(&state.db, &project_id_str).await?;

    // Only process pushes to the tracked branch
    let branch = git_ref.strip_prefix("refs/heads/").unwrap_or(git_ref);
    let tracked_branch = project.remote_branch.as_deref().unwrap_or("main");
    if branch != tracked_branch {
        tracing::debug!(
            branch = %branch,
            tracked = %tracked_branch,
            "Ignoring push to non-tracked branch"
        );
        return Ok(None);
    }

    // Collect changed and removed files, filtering out bot commits and .fold/ paths
    let mut changed_files: Vec<String> = Vec::new();
    let mut removed_files: Vec<String> = Vec::new();
    let mut has_own_commits = false;
    if let Some(commits) = &payload.commits {
        for commit in commits {
            // Skip commits from fold-meta-bot to prevent feedback loops
            if commit.author.name == "fold-meta-bot"
                || commit.author.email == "fold-meta-bot@noreply.fold.dev"
            {
                tracing::debug!(
                    commit_id = %commit.id,
                    author = %commit.author.name,
                    "Skipping fold-meta-bot commit"
                );
                continue;
            }
            has_own_commits = true;

            if let Some(added) = &commit.added {
                changed_files.extend(added.iter().filter(|f| !f.starts_with(".fold/")).cloned());
            }
            if let Some(modified) = &commit.modified {
                changed_files.extend(
                    modified
                        .iter()
                        .filter(|f| !f.starts_with(".fold/"))
                        .cloned(),
                );
            }
            if let Some(removed) = &commit.removed {
                removed_files.extend(removed.iter().filter(|f| !f.starts_with(".fold/")).cloned());
            }
        }
    }

    if has_own_commits {
        queue_commit_sync(state, &project).await;
    }

    // Deduplicate file paths (same file may appear in multiple commits)
    changed_files.sort();
    changed_files.dedup();
    removed_files.sort();
    removed_files.dedup();

    // Don't include files in removed if they were re-added/modified in the same push
    removed_files.retain(|f| !changed_files.contains(f));

    if changed_files.is_empty() && removed_files.is_empty() {
        tracing::debug!(
            project_id = %project_id,
            "No indexable files in push (all filtered)"
        );
        return Ok(None);
    }

    // Create indexing job with files in the payload (deduplicated per project)
    let total_items = changed_files.len() + removed_files.len();
    let job_id = crate::models::new_id();
    let payload_json = serde_json::json!({
        "files": changed_files,
        "removed": removed_files,
    });
    let admission = db::admit_project_work(
        &state.db,
        db::CreateJob::new(job_id.clone(), db::JobType::IndexRepo)
            .with_project(project.id.clone())
            .with_total_items(total_items as i32)
            .with_payload(payload_json),
        db::DeferredWorkIntent::file_changes(),
    )
    .await?;

    match admission {
        db::ProjectWorkAdmission::Created(job) => {
            tracing::info!(
                job_id = %job.id,
                files = changed_files.len(),
                removed = removed_files.len(),
                "Created indexing job"
            );
            Ok(Some(
                Uuid::parse_str(&job.id).unwrap_or_else(|_| Uuid::new_v4()),
            ))
        }
        db::ProjectWorkAdmission::AlreadyQueued(job) => {
            tracing::info!(
                existing_job_id = %job.id,
                files = changed_files.len(),
                removed = removed_files.len(),
                "Merged file changes into active project work"
            );
            Ok(Some(
                Uuid::parse_str(&job.id).unwrap_or_else(|_| Uuid::new_v4()),
            ))
        }
        db::ProjectWorkAdmission::Deferred(deferred) => {
            tracing::info!(
                project_id = %deferred.project_id,
                generation = deferred.generation,
                files = changed_files.len(),
                removed = removed_files.len(),
                "Recorded file changes while project is paused"
            );
            Ok(None)
        }
    }
}

/// Process GitHub pull request event.
///
/// Records the PR row immediately (preserving any existing diff analysis and
/// linked memory) and queues a background `AnalyzePullRequest` job for
/// `opened` / `synchronize` events so the webhook answers GitHub without
/// waiting on GitHub API or LLM calls.
async fn process_github_pull_request(
    state: &AppState,
    project_id: Uuid,
    payload: &GitHubWebhookPayload,
) -> Result<Option<Uuid>> {
    let action = payload.action.as_deref().unwrap_or("");
    let pr = payload.pull_request.as_ref();

    if let Some(pr) = pr {
        tracing::info!(
            project_id = %project_id,
            action = %action,
            pr_number = pr.number,
            title = %pr.title,
            "Processing GitHub pull request"
        );

        let project_id_str = project_id.to_string();

        // Determine PR state
        let is_merged = pr.merged.unwrap_or(false) || pr.merged_at.is_some();
        let pr_state = if is_merged {
            db::PrState::Merged
        } else {
            match pr.state.as_str() {
                "closed" => db::PrState::Closed,
                _ => db::PrState::Open,
            }
        };

        let created_at = pr
            .created_at
            .clone()
            .unwrap_or_else(|| chrono::Utc::now().to_rfc3339());
        let merged_at = pr.merged_at.clone().or_else(|| {
            if is_merged {
                Some(chrono::Utc::now().to_rfc3339())
            } else {
                None
            }
        });

        // Upsert PR record in database (preserves existing description & memory_id)
        let pr_record = db::upsert_git_pull_request(
            &state.db,
            db::CreateGitPullRequest {
                id: crate::models::new_id(),
                project_id: project_id_str.clone(),
                number: pr.number as i32,
                title: pr.title.clone(),
                description: None,
                state: pr_state,
                author: Some(pr.user.login.clone()),
                source_branch: Some(pr.head.branch.clone()),
                target_branch: Some(pr.base.branch.clone()),
                created_at,
                merged_at,
            },
        )
        .await?;

        tracing::debug!(
            pr_id = %pr_record.id,
            pr_number = pr.number,
            state = %pr_record.state,
            "Stored pull request"
        );

        // Enqueue background PR work based on action and author trust:
        // - opened / synchronize: only analyze pre-merge for trusted repo
        //   members (OWNER, MEMBER, COLLABORATOR) so external PRs on public
        //   repos cannot inject untrusted content into memory or burn LLM
        //   budget before merge.
        // - closed (merged): analyze if not yet indexed (including merged
        //   external PRs), or refresh memory metadata (State: merged) with
        //   zero LLM calls if already indexed.
        // - closed (unmerged): refresh memory metadata with zero LLM calls when
        //   the PR already has an indexed memory.
        // - edited: refresh memory metadata with zero LLM calls only when the PR
        //   already has an indexed memory AND the author is a trusted repo member
        //   (so external authors cannot rewrite searchable memory after merge).
        let has_existing_memory = pr_record.memory_id.is_some()
            && pr_record
                .description
                .as_deref()
                .is_some_and(|d| !d.trim().is_empty());
        let is_trusted_author = crate::services::PrIndexerService::is_trusted_author_association(
            pr.author_association.as_deref(),
        );

        let enqueue_mode: Option<bool> = match action {
            "opened" | "synchronize" => {
                if is_trusted_author {
                    Some(false) // full diff analysis
                } else {
                    tracing::info!(
                        project_id = %project_id,
                        pr_number = pr.number,
                        action = %action,
                        author_association = pr.author_association.as_deref().unwrap_or("NONE"),
                        "Skipping pre-merge PR analysis for non-member author; will analyze on merge"
                    );
                    None
                }
            }
            "closed" => {
                if is_merged {
                    tracing::info!(pr_number = pr.number, "Pull request merged");
                    // Refresh state metadata cheaply if already analyzed; otherwise run full analysis.
                    Some(has_existing_memory)
                } else if has_existing_memory {
                    Some(true) // metadata-only refresh (State: closed)
                } else {
                    None
                }
            }
            "edited" => {
                if has_existing_memory && is_trusted_author {
                    Some(true) // metadata-only refresh (updated title/body)
                } else {
                    None
                }
            }
            _ => None,
        };

        if let Some(metadata_only) = enqueue_mode {
            let mut job_payload = serde_json::json!({
                "pr_number": pr.number,
                "action": action,
                "head_sha": pr.head.sha,
                "metadata_only": metadata_only,
            });
            if let Some(ref body) = pr.body {
                job_payload["body"] = serde_json::json!(body);
            }

            let admission = db::create_pr_analysis_job_deduplicated(
                &state.db,
                &project_id_str,
                pr.number as i32,
                job_payload,
            )
            .await?;

            let job = match admission {
                db::EnqueueResult::Created(job) => {
                    tracing::info!(
                        job_id = %job.id,
                        project_id = %project_id,
                        pr_number = pr.number,
                        action = %action,
                        metadata_only,
                        "Queued background PR job"
                    );
                    job
                }
                db::EnqueueResult::AlreadyQueued(job) => {
                    tracing::info!(
                        existing_job_id = %job.id,
                        project_id = %project_id,
                        pr_number = pr.number,
                        action = %action,
                        metadata_only,
                        "PR job already queued"
                    );
                    job
                }
            };

            return Ok(Some(
                Uuid::parse_str(&job.id).unwrap_or_else(|_| Uuid::new_v4()),
            ));
        }
    }

    Ok(None)
}

/// Process GitLab push event.
async fn process_gitlab_push(
    state: &AppState,
    project_id: Uuid,
    payload: &GitLabWebhookPayload,
) -> Result<Option<Uuid>> {
    let git_ref = payload.git_ref.as_deref().unwrap_or("");
    let commits = payload.commits.as_ref().map(|c| c.len()).unwrap_or(0);

    tracing::info!(
        project_id = %project_id,
        git_ref = %git_ref,
        commits = commits,
        "Processing GitLab push"
    );

    // Get project from database (project IS the repository now)
    let project_id_str = project_id.to_string();
    let project = db::get_project(&state.db, &project_id_str).await?;

    // Only process pushes to the tracked branch
    let branch = git_ref.strip_prefix("refs/heads/").unwrap_or(git_ref);
    let tracked_branch = project.remote_branch.as_deref().unwrap_or("main");
    if branch != tracked_branch {
        tracing::debug!(
            branch = %branch,
            tracked = %tracked_branch,
            "Ignoring push to non-tracked branch"
        );
        return Ok(None);
    }

    // Collect changed and removed files, filtering out bot commits and .fold/ paths
    let mut changed_files: Vec<String> = Vec::new();
    let mut removed_files: Vec<String> = Vec::new();
    if let Some(commits) = &payload.commits {
        for commit in commits {
            // Skip commits from fold-meta-bot to prevent feedback loops
            if commit.author.name == "fold-meta-bot"
                || commit.author.email == "fold-meta-bot@noreply.fold.dev"
            {
                tracing::debug!(
                    commit_id = %commit.id,
                    author = %commit.author.name,
                    "Skipping fold-meta-bot commit"
                );
                continue;
            }

            if let Some(added) = &commit.added {
                changed_files.extend(added.iter().filter(|f| !f.starts_with(".fold/")).cloned());
            }
            if let Some(modified) = &commit.modified {
                changed_files.extend(
                    modified
                        .iter()
                        .filter(|f| !f.starts_with(".fold/"))
                        .cloned(),
                );
            }
            if let Some(removed) = &commit.removed {
                removed_files.extend(removed.iter().filter(|f| !f.starts_with(".fold/")).cloned());
            }
        }
    }

    // Deduplicate file paths
    changed_files.sort();
    changed_files.dedup();
    removed_files.sort();
    removed_files.dedup();

    // Don't include files in removed if they were re-added/modified in the same push
    removed_files.retain(|f| !changed_files.contains(f));

    if changed_files.is_empty() && removed_files.is_empty() {
        tracing::debug!(
            project_id = %project_id,
            "No indexable files in push (all filtered)"
        );
        return Ok(None);
    }

    // Create indexing job with files in the payload (deduplicated per project)
    let total_items = changed_files.len() + removed_files.len();
    let job_id = crate::models::new_id();
    let payload_json = serde_json::json!({
        "files": changed_files,
        "removed": removed_files,
    });
    let admission = db::admit_project_work(
        &state.db,
        db::CreateJob::new(job_id.clone(), db::JobType::IndexRepo)
            .with_project(project.id.clone())
            .with_total_items(total_items as i32)
            .with_payload(payload_json),
        db::DeferredWorkIntent::file_changes(),
    )
    .await?;

    match admission {
        db::ProjectWorkAdmission::Created(job) => {
            tracing::info!(
                job_id = %job.id,
                files = changed_files.len(),
                removed = removed_files.len(),
                "Created GitLab indexing job"
            );
            Ok(Some(
                Uuid::parse_str(&job.id).unwrap_or_else(|_| Uuid::new_v4()),
            ))
        }
        db::ProjectWorkAdmission::AlreadyQueued(job) => {
            tracing::info!(
                existing_job_id = %job.id,
                "Merged GitLab file changes into active project work"
            );
            Ok(Some(
                Uuid::parse_str(&job.id).unwrap_or_else(|_| Uuid::new_v4()),
            ))
        }
        db::ProjectWorkAdmission::Deferred(deferred) => {
            tracing::info!(
                project_id = %deferred.project_id,
                generation = deferred.generation,
                files = changed_files.len(),
                removed = removed_files.len(),
                "Recorded GitLab file changes while project is paused"
            );
            Ok(None)
        }
    }
}

/// Process GitLab merge request event.
async fn process_gitlab_merge_request(
    state: &AppState,
    project_id: Uuid,
    payload: &GitLabWebhookPayload,
) -> Result<Option<Uuid>> {
    let mr = payload.object_attributes.as_ref();

    if let Some(mr) = mr {
        let action = mr.action.as_deref().unwrap_or("");

        tracing::info!(
            project_id = %project_id,
            action = %action,
            mr_iid = mr.iid,
            title = %mr.title,
            "Processing GitLab merge request"
        );

        let project_id_str = project_id.to_string();

        // Determine MR state
        let mr_state = match mr.state.as_str() {
            "merged" => db::PrState::Merged,
            "closed" => db::PrState::Closed,
            _ => db::PrState::Open,
        };

        // Get author from user payload if available
        let author = payload.user.as_ref().map(|u| u.username.clone());

        // Upsert MR record in database (GitLab MRs use the same table as GitHub PRs)
        let mr_record = db::upsert_git_pull_request(
            &state.db,
            db::CreateGitPullRequest {
                id: crate::models::new_id(),
                project_id: project_id_str.clone(),
                number: mr.iid as i32,
                title: mr.title.clone(),
                description: None,
                state: mr_state,
                author,
                source_branch: Some(mr.source_branch.clone()),
                target_branch: Some(mr.target_branch.clone()),
                created_at: Utc::now().to_rfc3339(),
                merged_at: if mr.state == "merged" {
                    Some(Utc::now().to_rfc3339())
                } else {
                    None
                },
            },
        )
        .await?;

        tracing::debug!(
            mr_id = %mr_record.id,
            mr_iid = mr.iid,
            state = %mr_record.state,
            "Stored merge request"
        );

        // Process based on action
        match action {
            "open" | "update" => {
                tracing::debug!(action = %action, "MR action recorded");
            }
            "merge" => {
                tracing::info!(mr_iid = mr.iid, "Merge request merged");
            }
            _ => {}
        }
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Issue #55: a rejected delivery is the sender's problem and answers
    /// 401; an unparseable payload answers 400; a genuine server-side
    /// failure (no provider wired) stays a 500.
    #[test]
    fn rejections_are_client_errors_not_server_errors() {
        let rejected = reject(
            "github",
            Uuid::nil(),
            "push",
            Some("d-1"),
            "Signature verification failed",
        );
        assert_eq!(rejected.status_code(), StatusCode::UNAUTHORIZED);
        assert_eq!(rejected.to_string(), "Webhook rejected: Signature verification failed");

        let parse_error = serde_json::from_slice::<GitHubWebhookPayload>(b"{").unwrap_err();
        let bad = bad_payload("github", Uuid::nil(), "push", None, &parse_error);
        assert_eq!(bad.status_code(), StatusCode::BAD_REQUEST);

        let internal = Error::Webhook("GitHub provider not available".into());
        assert_eq!(internal.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// Issue #55: the delivery set is bounded and evicts the oldest id; a
    /// key remembered twice takes one slot.
    #[test]
    fn recent_deliveries_remember_and_evict_in_order() {
        let mut recent = RecentDeliveries::new(2);
        assert!(!recent.contains("github:a"));
        recent.remember("github:a".to_string());
        recent.remember("github:b".to_string());
        assert!(recent.contains("github:a") && recent.contains("github:b"));

        recent.remember("github:c".to_string());
        assert!(!recent.contains("github:a"), "oldest id is evicted");
        assert!(recent.contains("github:b") && recent.contains("github:c"));

        recent.remember("github:b".to_string());
        assert_eq!(recent.order.len(), 2, "a repeated key takes one slot");
        assert!(recent.contains("github:c"), "a repeat does not evict a newer id");
    }
}
