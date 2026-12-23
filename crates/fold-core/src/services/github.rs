//! GitHub service for repository operations.
//!
//! Provides API access to GitHub for:
//! - Repository information
//! - File content retrieval
//! - Webhook registration
//! - Commit fetching

use std::time::Duration;

use reqwest::{header, Client};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::error::{Error, Result};
use crate::models::{CommitFile, CommitInfo};

const GITHUB_API_URL: &str = "https://api.github.com";

/// Service for GitHub API operations.
#[derive(Clone)]
pub struct GitHubService {
    client: Client,
    api_url: String,
}

/// GitHub repository info
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoInfo {
    pub id: i64,
    pub name: String,
    pub full_name: String,
    pub description: Option<String>,
    pub default_branch: String,
    pub private: bool,
    pub html_url: String,
    pub clone_url: String,
}

/// GitHub branch info
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchInfo {
    pub name: String,
    pub commit: BranchCommit,
    #[serde(rename = "protected")]
    pub is_protected: bool,
}

/// Minimal commit info on a branch
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchCommit {
    pub sha: String,
}

/// GitHub file content
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileContent {
    pub name: String,
    pub path: String,
    pub sha: String,
    pub size: i64,
    pub content: Option<String>,
    pub encoding: Option<String>,
}

/// GitHub commit
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubCommit {
    pub sha: String,
    pub commit: GitHubCommitDetails,
    pub author: Option<GitHubUser>,
    pub stats: Option<GitHubStats>,
    pub files: Option<Vec<GitHubFile>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubCommitDetails {
    pub message: String,
    pub author: GitHubCommitAuthor,
    pub committer: GitHubCommitAuthor,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubCommitAuthor {
    pub name: String,
    pub email: String,
    pub date: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubUser {
    pub login: String,
    pub id: i64,
    pub avatar_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubStats {
    pub additions: i32,
    pub deletions: i32,
    pub total: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubFile {
    pub filename: String,
    pub status: String,
    pub additions: i32,
    pub deletions: i32,
    pub patch: Option<String>,
}

/// GitHub pull request metadata returned by `/repos/{owner}/{repo}/pulls`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubPullRequestInfo {
    pub number: u32,
    pub title: String,
    pub body: Option<String>,
    pub state: String,
    #[serde(default)]
    pub author_association: Option<String>,
    pub user: Option<GitHubUser>,
    pub head: GitHubPullRequestBranch,
    pub base: GitHubPullRequestBranch,
    pub created_at: String,
    pub updated_at: Option<String>,
    pub merged_at: Option<String>,
    pub html_url: Option<String>,
}

/// Branch ref on a GitHub pull request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubPullRequestBranch {
    #[serde(rename = "ref")]
    pub branch: String,
    pub sha: String,
}

/// GitHub webhook
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubWebhook {
    pub id: i64,
    pub name: String,
    pub active: bool,
    pub events: Vec<String>,
    pub config: GitHubWebhookConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitHubWebhookConfig {
    pub url: String,
    pub content_type: String,
    pub insecure_ssl: String,
}

/// Webhook creation request
#[derive(Debug, Clone, Serialize)]
struct CreateWebhookRequest {
    name: String,
    active: bool,
    events: Vec<String>,
    config: WebhookConfigRequest,
}

#[derive(Debug, Clone, Serialize)]
struct WebhookConfigRequest {
    url: String,
    content_type: String,
    secret: String,
    insecure_ssl: String,
}

impl GitHubService {
    /// Create a new GitHub service targeting `https://api.github.com`.
    pub fn new() -> Self {
        Self::with_api_url(GITHUB_API_URL)
    }

    /// Create a new GitHub service targeting a custom API base URL (used in tests).
    pub fn with_api_url(api_url: impl Into<String>) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent("Fold/1.0")
            .build()
            .expect("Failed to create HTTP client");

        Self {
            client,
            api_url: api_url.into().trim_end_matches('/').to_string(),
        }
    }

    /// Build headers with authentication.
    fn build_headers(&self, token: &str) -> header::HeaderMap {
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {}", token).parse().unwrap(),
        );
        headers.insert(
            header::ACCEPT,
            "application/vnd.github+json".parse().unwrap(),
        );
        headers.insert("X-GitHub-Api-Version", "2022-11-28".parse().unwrap());
        headers
    }

    /// Get repository information.
    pub async fn get_repo(&self, owner: &str, repo: &str, token: &str) -> Result<RepoInfo> {
        let url = format!("{}/repos/{}/{}", self.api_url, owner, repo);

        let response = self
            .client
            .get(&url)
            .headers(self.build_headers(token))
            .send()
            .await
            .map_err(|e| Error::GitHub(format!("Request failed: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Error::GitHub(format!(
                "GitHub API error {}: {}",
                status, text
            )));
        }

        response
            .json()
            .await
            .map_err(|e| Error::GitHub(format!("Failed to parse response: {}", e)))
    }

    /// List all repositories accessible to the authenticated user.
    ///
    /// Fetches all pages (up to 10 pages / 1000 repos) sorted by most recently pushed.
    /// Uses GitHub's `/user/repos` endpoint which returns repos the user owns,
    /// is a collaborator on, or has access to via org membership.
    pub async fn list_user_repos(
        &self,
        per_page: u32,
        page: u32,
        token: &str,
    ) -> Result<Vec<RepoInfo>> {
        let per_page = per_page.min(100);
        let mut all_repos = Vec::new();
        let max_pages = 10; // Cap at 1000 repos

        for p in page..=(page + max_pages - 1) {
            let url = format!(
                "{}/user/repos?per_page={}&page={}&sort=pushed&direction=desc&type=all",
                self.api_url, per_page, p
            );

            let response = self
                .client
                .get(&url)
                .headers(self.build_headers(token))
                .send()
                .await
                .map_err(|e| Error::GitHub(format!("Request failed: {}", e)))?;

            if !response.status().is_success() {
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                return Err(Error::GitHub(format!(
                    "GitHub API error {}: {}",
                    status, text
                )));
            }

            let repos: Vec<RepoInfo> = response
                .json()
                .await
                .map_err(|e| Error::GitHub(format!("Failed to parse response: {}", e)))?;

            let count = repos.len();
            all_repos.extend(repos);

            // If we got fewer than per_page, there are no more pages
            if (count as u32) < per_page {
                break;
            }
        }

        Ok(all_repos)
    }

    /// List branches for a repository.
    pub async fn list_branches(
        &self,
        owner: &str,
        repo: &str,
        per_page: u32,
        token: &str,
    ) -> Result<Vec<BranchInfo>> {
        let url = format!(
            "{}/repos/{}/{}/branches?per_page={}",
            self.api_url, owner, repo, per_page
        );

        let response = self
            .client
            .get(&url)
            .headers(self.build_headers(token))
            .send()
            .await
            .map_err(|e| Error::GitHub(format!("Request failed: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Error::GitHub(format!(
                "GitHub API error {}: {}",
                status, text
            )));
        }

        response
            .json()
            .await
            .map_err(|e| Error::GitHub(format!("Failed to parse response: {}", e)))
    }

    /// Get file content from repository.
    pub async fn get_file(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        ref_name: Option<&str>,
        token: &str,
    ) -> Result<FileContent> {
        let mut url = format!(
            "{}/repos/{}/{}/contents/{}",
            self.api_url, owner, repo, path
        );

        if let Some(ref_name) = ref_name {
            url.push_str(&format!("?ref={}", ref_name));
        }

        let response = self
            .client
            .get(&url)
            .headers(self.build_headers(token))
            .send()
            .await
            .map_err(|e| Error::GitHub(format!("Request failed: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            if status.as_u16() == 404 {
                return Err(Error::NotFound(format!("File not found: {}", path)));
            }
            let text = response.text().await.unwrap_or_default();
            return Err(Error::GitHub(format!(
                "GitHub API error {}: {}",
                status, text
            )));
        }

        let mut file_content: FileContent = response
            .json()
            .await
            .map_err(|e| Error::GitHub(format!("Failed to parse response: {}", e)))?;

        // Decode base64 content
        if let (Some(content), Some(encoding)) = (&file_content.content, &file_content.encoding) {
            if encoding == "base64" {
                let decoded = base64::Engine::decode(
                    &base64::engine::general_purpose::STANDARD,
                    content.replace('\n', ""),
                )
                .map_err(|e| Error::GitHub(format!("Failed to decode content: {}", e)))?;

                file_content.content = Some(
                    String::from_utf8(decoded)
                        .map_err(|e| Error::GitHub(format!("Invalid UTF-8 content: {}", e)))?,
                );
            }
        }

        Ok(file_content)
    }

    /// Get one page of commits from a repository, newest first.
    ///
    /// GitHub caps `per_page` at 100; walk `page` upwards to cover the
    /// full history. A page shorter than `per_page` is the last one.
    pub async fn get_commits(
        &self,
        owner: &str,
        repo: &str,
        branch: Option<&str>,
        per_page: u32,
        page: u32,
        token: &str,
    ) -> Result<Vec<GitHubCommit>> {
        let mut url = format!(
            "{}/repos/{}/{}/commits?per_page={}&page={}",
            self.api_url,
            owner,
            repo,
            per_page.min(100),
            page.max(1)
        );

        if let Some(branch) = branch {
            url.push_str(&format!("&sha={}", branch));
        }

        let response = self
            .client
            .get(&url)
            .headers(self.build_headers(token))
            .send()
            .await
            .map_err(|e| Error::GitHub(format!("Request failed: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Error::GitHub(format!(
                "GitHub API error {}: {}",
                status, text
            )));
        }

        response
            .json()
            .await
            .map_err(|e| Error::GitHub(format!("Failed to parse response: {}", e)))
    }

    /// Get a single commit with full details.
    pub async fn get_commit(
        &self,
        owner: &str,
        repo: &str,
        sha: &str,
        token: &str,
    ) -> Result<GitHubCommit> {
        let url = format!(
            "{}/repos/{}/{}/commits/{}",
            self.api_url, owner, repo, sha
        );

        let response = self
            .client
            .get(&url)
            .headers(self.build_headers(token))
            .send()
            .await
            .map_err(|e| Error::GitHub(format!("Request failed: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Error::GitHub(format!(
                "GitHub API error {}: {}",
                status, text
            )));
        }

        response
            .json()
            .await
            .map_err(|e| Error::GitHub(format!("Failed to parse response: {}", e)))
    }

    /// Convert GitHub commit to internal CommitInfo.
    pub fn to_commit_info(&self, commit: GitHubCommit) -> CommitInfo {
        CommitInfo {
            sha: commit.sha,
            message: commit.commit.message,
            author: commit.author.map(|a| a.login),
            insertions: commit.stats.as_ref().map(|s| s.additions).unwrap_or(0),
            deletions: commit.stats.as_ref().map(|s| s.deletions).unwrap_or(0),
            files: commit
                .files
                .unwrap_or_default()
                .into_iter()
                .map(|f| CommitFile {
                    path: f.filename,
                    status: f.status,
                    patch: f.patch,
                })
                .collect(),
        }
    }

    /// Register a webhook on a repository.
    pub async fn register_webhook(
        &self,
        owner: &str,
        repo: &str,
        webhook_url: &str,
        secret: &str,
        events: Vec<String>,
        token: &str,
    ) -> Result<GitHubWebhook> {
        let url = format!("{}/repos/{}/{}/hooks", self.api_url, owner, repo);

        let request = CreateWebhookRequest {
            name: "web".to_string(),
            active: true,
            events,
            config: WebhookConfigRequest {
                url: webhook_url.to_string(),
                content_type: "json".to_string(),
                secret: secret.to_string(),
                insecure_ssl: "0".to_string(),
            },
        };

        let response = self
            .client
            .post(&url)
            .headers(self.build_headers(token))
            .json(&request)
            .send()
            .await
            .map_err(|e| Error::GitHub(format!("Request failed: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Error::GitHub(format!(
                "GitHub API error {}: {}",
                status, text
            )));
        }

        let webhook: GitHubWebhook = response
            .json()
            .await
            .map_err(|e| Error::GitHub(format!("Failed to parse response: {}", e)))?;

        info!(
            owner = owner,
            repo = repo,
            webhook_id = webhook.id,
            "Registered GitHub webhook"
        );

        Ok(webhook)
    }

    /// Delete a webhook from a repository.
    pub async fn delete_webhook(
        &self,
        owner: &str,
        repo: &str,
        webhook_id: i64,
        token: &str,
    ) -> Result<()> {
        let url = format!(
            "{}/repos/{}/{}/hooks/{}",
            self.api_url, owner, repo, webhook_id
        );

        let response = self
            .client
            .delete(&url)
            .headers(self.build_headers(token))
            .send()
            .await
            .map_err(|e| Error::GitHub(format!("Request failed: {}", e)))?;

        if !response.status().is_success() && response.status().as_u16() != 404 {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Error::GitHub(format!(
                "GitHub API error {}: {}",
                status, text
            )));
        }

        info!(
            owner = owner,
            repo = repo,
            webhook_id = webhook_id,
            "Deleted GitHub webhook"
        );

        Ok(())
    }

    /// List webhooks on a repository.
    pub async fn list_webhooks(
        &self,
        owner: &str,
        repo: &str,
        token: &str,
    ) -> Result<Vec<GitHubWebhook>> {
        let url = format!("{}/repos/{}/{}/hooks", self.api_url, owner, repo);

        let response = self
            .client
            .get(&url)
            .headers(self.build_headers(token))
            .send()
            .await
            .map_err(|e| Error::GitHub(format!("Request failed: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Error::GitHub(format!(
                "GitHub API error {}: {}",
                status, text
            )));
        }

        response
            .json()
            .await
            .map_err(|e| Error::GitHub(format!("Failed to parse response: {}", e)))
    }

    /// List pull requests for a repository (paginated, most recently updated first).
    pub async fn list_pull_requests(
        &self,
        owner: &str,
        repo: &str,
        state: &str,
        per_page: u32,
        page: u32,
        token: &str,
    ) -> Result<Vec<GitHubPullRequestInfo>> {
        let url = format!(
            "{}/repos/{}/{}/pulls?state={}&sort=updated&direction=desc&per_page={}&page={}",
            self.api_url,
            owner,
            repo,
            state,
            per_page.min(100),
            page.max(1)
        );

        let response = self
            .client
            .get(&url)
            .headers(self.build_headers(token))
            .send()
            .await
            .map_err(|e| Error::GitHub(format!("Request failed: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Error::GitHub(format!(
                "GitHub API error {}: {}",
                status, text
            )));
        }

        response
            .json()
            .await
            .map_err(|e| Error::GitHub(format!("Failed to parse response: {}", e)))
    }

    /// Get metadata for a single pull request.
    pub async fn get_pull_request(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u32,
        token: &str,
    ) -> Result<GitHubPullRequestInfo> {
        let url = format!(
            "{}/repos/{}/{}/pulls/{}",
            self.api_url, owner, repo, pr_number
        );

        let response = self
            .client
            .get(&url)
            .headers(self.build_headers(token))
            .send()
            .await
            .map_err(|e| Error::GitHub(format!("Request failed: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            if status.as_u16() == 404 {
                return Err(Error::NotFound(format!(
                    "Pull request #{} not found in {}/{}",
                    pr_number, owner, repo
                )));
            }
            let text = response.text().await.unwrap_or_default();
            return Err(Error::GitHub(format!(
                "GitHub API error {}: {}",
                status, text
            )));
        }

        response
            .json()
            .await
            .map_err(|e| Error::GitHub(format!("Failed to parse response: {}", e)))
    }

    /// Get files changed in a pull request.
    pub async fn get_pull_request_files(
        &self,
        owner: &str,
        repo: &str,
        pr_number: u32,
        token: &str,
    ) -> Result<Vec<GitHubFile>> {
        let url = format!(
            "{}/repos/{}/{}/pulls/{}/files?per_page=100",
            self.api_url, owner, repo, pr_number
        );

        let response = self
            .client
            .get(&url)
            .headers(self.build_headers(token))
            .send()
            .await
            .map_err(|e| Error::GitHub(format!("Request failed: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Error::GitHub(format!(
                "GitHub API error {}: {}",
                status, text
            )));
        }

        response
            .json()
            .await
            .map_err(|e| Error::GitHub(format!("Failed to parse response: {}", e)))
    }

    /// List GitHub App installations accessible to the authenticated user.
    ///
    /// Uses GET /user/installations which returns installations the user has access to
    /// via the GitHub App user access token.
    pub async fn list_user_installations(&self, token: &str) -> Result<Vec<Installation>> {
        let url = format!("{}/user/installations?per_page=100", self.api_url);

        let response = self
            .client
            .get(&url)
            .headers(self.build_headers(token))
            .send()
            .await
            .map_err(|e| Error::GitHub(format!("Request failed: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Error::GitHub(format!(
                "GitHub API error {}: {}",
                status, text
            )));
        }

        #[derive(Deserialize)]
        struct InstallationsResponse {
            installations: Vec<Installation>,
        }

        let resp: InstallationsResponse = response
            .json()
            .await
            .map_err(|e| Error::GitHub(format!("Failed to parse response: {}", e)))?;

        Ok(resp.installations)
    }

    /// List repositories for a specific GitHub App installation visible to the user.
    ///
    /// Uses GET /user/installations/{installation_id}/repositories which returns
    /// repos at the intersection of the user's access and the app's installation access.
    pub async fn list_installation_repos(
        &self,
        installation_id: i64,
        per_page: u32,
        page: u32,
        token: &str,
    ) -> Result<Vec<RepoInfo>> {
        let per_page = per_page.min(100);
        let mut all_repos = Vec::new();
        let max_pages = 10;

        for p in page..=(page + max_pages - 1) {
            let url = format!(
                "{}/user/installations/{}/repositories?per_page={}&page={}",
                self.api_url, installation_id, per_page, p
            );

            let response = self
                .client
                .get(&url)
                .headers(self.build_headers(token))
                .send()
                .await
                .map_err(|e| Error::GitHub(format!("Request failed: {}", e)))?;

            if !response.status().is_success() {
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                return Err(Error::GitHub(format!(
                    "GitHub API error {}: {}",
                    status, text
                )));
            }

            #[derive(Deserialize)]
            struct ReposResponse {
                repositories: Vec<RepoInfo>,
            }

            let resp: ReposResponse = response
                .json()
                .await
                .map_err(|e| Error::GitHub(format!("Failed to parse response: {}", e)))?;

            let count = resp.repositories.len();
            all_repos.extend(resp.repositories);

            if (count as u32) < per_page {
                break;
            }
        }

        Ok(all_repos)
    }

    /// Verify webhook signature.
    pub fn verify_signature(&self, payload: &[u8], signature: &str, secret: &str) -> bool {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;

        let signature = match signature.strip_prefix("sha256=") {
            Some(s) => s,
            None => return false,
        };

        let signature_bytes = match hex::decode(signature) {
            Ok(b) => b,
            Err(_) => return false,
        };

        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
            .expect("HMAC can take key of any size");
        mac.update(payload);

        mac.verify_slice(&signature_bytes).is_ok()
    }
}

impl Default for GitHubService {
    fn default() -> Self {
        Self::new()
    }
}

/// GitHub App installation info.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Installation {
    pub id: i64,
    pub account: InstallationAccount,
    pub app_id: i64,
    pub target_type: String,
    pub repository_selection: Option<String>,
}

/// Account (user or org) that owns a GitHub App installation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallationAccount {
    pub login: String,
    pub id: i64,
    pub avatar_url: Option<String>,
}

/// Result of a GitHub App token refresh.
pub struct TokenRefreshResult {
    pub access_token: String,
    pub refresh_token: String,
    pub token_expires_at: chrono::DateTime<chrono::Utc>,
    pub refresh_token_expires_at: chrono::DateTime<chrono::Utc>,
}

const GITHUB_OAUTH_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";

/// Refresh a GitHub App user access token using the refresh token.
///
/// Returns new tokens and their expiry times. The caller is responsible
/// for persisting these to the database.
pub async fn refresh_github_token(
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> Result<TokenRefreshResult> {
    refresh_github_token_at(
        GITHUB_OAUTH_TOKEN_URL,
        client_id,
        client_secret,
        refresh_token,
    )
    .await
}

async fn refresh_github_token_at(
    token_url: &str,
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> Result<TokenRefreshResult> {
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("Fold/1.0")
        .build()
        .map_err(|e| Error::GitHub(format!("Failed to create HTTP client: {}", e)))?;

    let response = client
        .post(token_url)
        .header("Accept", "application/json")
        .form(&[
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ])
        .send()
        .await
        .map_err(|e| Error::GitHub(format!("Token refresh request failed: {}", e)))?;

    #[derive(Deserialize)]
    struct RefreshResponse {
        access_token: Option<String>,
        refresh_token: Option<String>,
        expires_in: Option<i64>,
        refresh_token_expires_in: Option<i64>,
        error: Option<String>,
        error_description: Option<String>,
    }

    let resp: RefreshResponse = response
        .json()
        .await
        .map_err(|e| Error::GitHub(format!("Failed to parse refresh response: {}", e)))?;

    if let Some(ref err) = resp.error {
        let desc = resp.error_description.as_deref().unwrap_or("");
        return Err(Error::GitHub(format!(
            "Token refresh error: {} {}",
            err, desc
        )));
    }

    let access_token = resp
        .access_token
        .ok_or_else(|| Error::GitHub("Refresh returned no access_token".into()))?;
    let new_refresh = resp
        .refresh_token
        .ok_or_else(|| Error::GitHub("Refresh returned no refresh_token".into()))?;

    let now = chrono::Utc::now();
    let expires_in = resp.expires_in.unwrap_or(28800); // default 8 hours
    let refresh_expires_in = resp.refresh_token_expires_in.unwrap_or(15811200); // default ~6 months

    Ok(TokenRefreshResult {
        access_token,
        refresh_token: new_refresh,
        token_expires_at: now + chrono::Duration::seconds(expires_in),
        refresh_token_expires_at: now + chrono::Duration::seconds(refresh_expires_in),
    })
}

/// Refuse a connected account that can't be used with `provider`, the project
/// type its token is meant for: the account must be of the same type, and a
/// GitLab one must be on gitlab.com, the only GitLab Fold talks to.
///
/// An account is stored under the name of the sign-in provider it came from,
/// which the operator chooses, so that provider's settings decide. The name
/// decides only when the provider is no longer configured.
pub fn check_account_provider(account: &crate::db::ConnectedAccount, provider: &str) -> Result<()> {
    check_account_provider_with_config(account, provider, crate::config())
}

fn account_provider_type(
    account: &crate::db::ConnectedAccount,
    config: &crate::config::Config,
) -> Option<crate::config::AuthProviderType> {
    match config.auth.providers.get(&account.provider) {
        Some(p) => Some(p.provider_type),
        None => account.provider.parse().ok(),
    }
}

fn check_account_provider_with_config(
    account: &crate::db::ConnectedAccount,
    provider: &str,
    config: &crate::config::Config,
) -> Result<()> {
    use crate::config::AuthProviderType::{GitHub, GitLab};

    let name = &account.provider;
    let configured = config.auth.providers.get(name);
    let account_type = account_provider_type(account, config);
    let refusal = match provider {
        "github" if account_type != Some(GitHub) => format!(
            "This needs a connected GitHub account, and this one is from '{name}'. \
             GitLab accounts are not supported here yet."
        ),
        "gitlab" if account_type != Some(GitLab) => {
            format!("This needs a connected GitLab account, and this one is from '{name}'.")
        }
        "gitlab" if !configured.is_some_and(is_on_gitlab_com) => format!(
            "Self-hosted GitLab is not supported yet: this needs an account on gitlab.com, \
             and the sign-in provider '{name}' is not set up for it."
        ),
        _ => return Ok(()),
    };
    Err(Error::Validation(refusal))
}

/// Whether a GitLab sign-in provider is gitlab.com, the default.
fn is_on_gitlab_com(provider: &crate::config::AuthProvider) -> bool {
    provider.issuer.as_deref().map_or(true, |issuer| {
        url::Url::parse(issuer.trim()).is_ok_and(|url| url.host_str() == Some("gitlab.com"))
    })
}

/// The valid token of a connected account, for use with `provider` only. See
/// [`check_account_provider`].
pub async fn get_token_for_provider(
    pool: &crate::db::DbPool,
    account: &crate::db::ConnectedAccount,
    provider: &str,
) -> Result<String> {
    check_account_provider(account, provider)?;
    get_valid_token(pool, account).await
}

/// Get a valid GitHub token for a connected account, refreshing if expired.
///
/// For non-GitHub accounts or accounts without expiry (legacy OAuth App tokens),
/// returns the stored token as-is.
///
/// Token refresh deliberately ignores `enabled` and `allow_new_users` so project
/// sync and repository access keep working even when GitHub web sign-in or new
/// user sign-up is turned off.
pub async fn get_valid_token(
    pool: &crate::db::DbPool,
    account: &crate::db::ConnectedAccount,
) -> Result<String> {
    get_valid_token_with_config(pool, account, crate::config(), GITHUB_OAUTH_TOKEN_URL).await
}

/// Parameterized helper for [`get_valid_token`] so tests can verify token
/// refresh against an explicit config and local mock token endpoint.
pub async fn get_valid_token_with_config(
    pool: &crate::db::DbPool,
    account: &crate::db::ConnectedAccount,
    config: &crate::config::Config,
    token_url: &str,
) -> Result<String> {
    // For non-GitHub accounts, or accounts without expiry tracking, return as-is
    if account_provider_type(account, config) != Some(crate::config::AuthProviderType::GitHub)
        || account.token_expires_at.is_none()
    {
        return Ok(account.access_token.clone());
    }

    let expires_at_str = account.token_expires_at.as_ref().unwrap();
    let expires_at = chrono::DateTime::parse_from_rfc3339(expires_at_str)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .map_err(|e| Error::Internal(format!("Invalid token_expires_at: {}", e)))?;

    // If token is still valid (with 5 min buffer), return it
    let buffer = chrono::Duration::minutes(5);
    if chrono::Utc::now() + buffer < expires_at {
        return Ok(account.access_token.clone());
    }

    // Need to refresh
    let refresh_token = account.refresh_token.as_ref().ok_or_else(|| {
        Error::Internal("GitHub token expired but no refresh token available".into())
    })?;

    let github_provider = config
        .auth
        .providers
        .get(&account.provider)
        .filter(|p| matches!(p.provider_type, crate::config::AuthProviderType::GitHub))
        .or_else(|| {
            config
                .auth
                .providers
                .values()
                .find(|p| matches!(p.provider_type, crate::config::AuthProviderType::GitHub))
        })
        .ok_or_else(|| Error::Internal("GitHub auth provider not configured".into()))?;

    let result = refresh_github_token_at(
        token_url,
        &github_provider.client_id,
        &github_provider.client_secret,
        refresh_token,
    )
    .await?;

    // Persist new tokens to DB
    crate::db::update_connected_account_tokens(
        pool,
        &account.id,
        &result.access_token,
        &result.refresh_token,
        &result.token_expires_at.to_rfc3339(),
        &result.refresh_token_expires_at.to_rfc3339(),
    )
    .await?;

    Ok(result.access_token)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The operator names the sign-in providers, so the name says nothing
    /// while the provider is configured.
    #[test]
    fn an_account_is_used_only_with_projects_of_its_own_type() {
        let mut config = crate::config().clone();
        config.auth.providers = crate::config::Config::parse_auth_providers_from_iter(
            [
                ("WORK", "github", None),
                ("CODE", "gitlab", None),
                ("SLASH", "gitlab", Some("https://gitlab.com/")),
                ("HOSTED", "gitlab", Some("https://gitlab.example.com")),
                ("ALIKE", "gitlab", Some("https://gitlab.com.example.com")),
                ("USERINFO", "gitlab", Some("https://gitlab.com@example.com")),
                ("BROKEN", "gitlab", Some("gitlab.com")),
                ("CORP", "oidc", Some("https://gitlab.com")),
            ]
            .into_iter()
            .flat_map(|(name, kind, issuer)| {
                let mut fields = vec![("TYPE", kind), ("CLIENT_ID", "id"), ("CLIENT_SECRET", "s")];
                fields.extend(issuer.map(|issuer| ("ISSUER", issuer)));
                fields
                    .into_iter()
                    .map(move |(key, v)| (format!("AUTH_PROVIDER_{name}_{key}"), v.to_string()))
            }),
        );
        let check = |account_provider: &str, provider: &str| {
            let account = crate::db::ConnectedAccount {
                id: "a".into(),
                user_id: "u".into(),
                provider: account_provider.into(),
                provider_user_id: "1".into(),
                provider_username: "alice".into(),
                access_token: "t".into(),
                refresh_token: None,
                token_expires_at: None,
                refresh_token_expires_at: None,
                installation_id: None,
                scopes: None,
                created_at: String::new(),
                updated_at: String::new(),
            };
            match check_account_provider_with_config(&account, provider, &config) {
                Ok(()) => "ok".to_string(),
                Err(e) => e.to_string(),
            }
        };

        // "github" is not configured here, and GitHub is one place only.
        for account in ["work", "github"] {
            assert_eq!(check(account, "github"), "ok");
            let why = check(account, "gitlab");
            assert!(why.contains("needs a connected GitLab account"), "{why}");
        }
        for account in ["code", "slash"] {
            assert_eq!(check(account, "gitlab"), "ok");
        }
        // "gitlab" is not configured here, so where it was is not known.
        for account in ["hosted", "alike", "userinfo", "broken", "gitlab"] {
            let why = check(account, "gitlab");
            assert!(why.contains("Self-hosted GitLab is not supported"), "{why}");
        }
        for account in ["corp", "other"] {
            let why = check(account, "gitlab");
            assert!(why.contains("needs a connected GitLab account"), "{why}");
        }
        for account in ["code", "slash", "hosted", "gitlab", "corp", "other"] {
            let why = check(account, "github");
            assert!(why.contains("needs a connected GitHub account"), "{why}");
        }
    }

    #[tokio::test]
    async fn refresh_follows_provider_type_not_name() {
        let pool = crate::db::init_pool(":memory:").await.unwrap();
        crate::db::migrate(&pool).await.unwrap();

        let mut config = crate::config().clone();
        config.auth.providers = crate::config::Config::parse_auth_providers_from_iter(
            [("GITHUB", "gitlab"), ("WORK", "github")]
                .into_iter()
                .flat_map(|(name, kind)| {
                    [("TYPE", kind), ("CLIENT_ID", "id"), ("CLIENT_SECRET", "s")]
                        .map(|(key, v)| (format!("AUTH_PROVIDER_{name}_{key}"), v.to_string()))
                }),
        );

        let expired = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        let gitlab_named_github = crate::db::ConnectedAccount {
            id: "gl".into(),
            user_id: "u".into(),
            provider: "github".into(),
            provider_user_id: "1".into(),
            provider_username: "alice".into(),
            access_token: "stored-token".into(),
            refresh_token: Some("stored-refresh".into()),
            token_expires_at: Some(expired),
            refresh_token_expires_at: None,
            installation_id: None,
            scopes: None,
            created_at: String::new(),
            updated_at: String::new(),
        };

        // A non-GitHub provider named "github" must not call the GitHub token endpoint.
        let token = get_valid_token_with_config(
            &pool,
            &gitlab_named_github,
            &config,
            "http://127.0.0.1:1/never",
        )
        .await
        .unwrap();
        assert_eq!(token, "stored-token");

        // A custom-named GitHub provider still enters the refresh path when expired.
        let custom_github = crate::db::ConnectedAccount {
            provider: "work".into(),
            refresh_token: None,
            ..gitlab_named_github
        };
        let err =
            get_valid_token_with_config(&pool, &custom_github, &config, "http://127.0.0.1:1/never")
                .await
                .unwrap_err();
        assert!(err.to_string().contains("no refresh token"), "{err}");
    }
}
