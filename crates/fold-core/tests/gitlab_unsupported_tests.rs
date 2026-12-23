//! GitLab is not supported wherever Fold uses the GitHub API, and a connected
//! account is used only with projects of its own type. Each of those places
//! says so, and makes no request.

mod common;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::http::header::AUTHORIZATION;
use axum::http::HeaderMap;
use axum::{Json, Router};
use axum_test::TestServer;
use fold_core::db::{self, DbPool, JobType};
use fold_core::services::{CommitIndexerService, GitHubService, GitLabService, JobWorker};
use fold_core::{api, Error};
use serde_json::{json, Value};

const USER: &str = "test-user";
const GITLAB_ACCOUNT: &str = "gitlab-account";
const GITHUB_ACCOUNT: &str = "github-account";

struct Harness {
    pool: DbPool,
    server: TestServer,
    worker: JobWorker,
    admin_token: String,
    /// The Authorization header of every request that reached the stand-in
    /// for GitHub and GitLab.
    requests: Arc<Mutex<Vec<String>>>,
    remote: tokio::task::JoinHandle<()>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.remote.abort();
    }
}

async fn setup() -> Harness {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let remote_app = Router::new().fallback(move |headers: HeaderMap| {
        let seen = Arc::clone(&seen);
        async move {
            let sent = headers
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            seen.lock().unwrap().push(sent.to_string());
            Json(json!([]))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote_url = format!("http://{}", listener.local_addr().unwrap());
    let remote = tokio::spawn(async move {
        let _ = axum::serve(listener, remote_app).await;
    });

    let pool = common::setup_test_db().await;
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at) \
         VALUES (?, 'github', 'subject', 'test@example.com', 'Test User', 'admin', datetime('now'))",
    )
    .bind(USER)
    .execute(&pool)
    .await
    .unwrap();
    for (id, provider) in [(GITLAB_ACCOUNT, "gitlab"), (GITHUB_ACCOUNT, "github")] {
        db::create_or_update_connected_account(
            &pool,
            db::CreateConnectedAccount {
                id: id.to_string(),
                user_id: USER.to_string(),
                provider: provider.to_string(),
                provider_user_id: format!("{provider}-user"),
                provider_username: "alice".to_string(),
                access_token: format!("{provider}-test-value"),
                refresh_token: None,
                token_expires_at: None,
                refresh_token_expires_at: None,
                installation_id: None,
                scopes: None,
            },
        )
        .await
        .unwrap();
    }

    let mut state = common::build_test_state(pool.clone()).await;
    state.gitlab = Arc::new(GitLabService::with_base_url(&remote_url));
    state.github = Arc::new(GitHubService::with_api_url(remote_url));
    let worker = JobWorker::new(
        pool.clone(),
        state.memory.clone(),
        CommitIndexerService::new(pool.clone(), state.memory.clone()),
        state.github.clone(),
        state.git_local.clone(),
        state.indexer.clone(),
        state.llm.clone(),
        state.events.clone(),
        PathBuf::from("./test-repos"),
        state.index_guard.clone(),
    );
    let app = Router::new()
        .merge(api::routes(state.clone()))
        .with_state(state);
    let admin_token = common::create_test_token(&pool, USER, None).await;

    Harness {
        server: TestServer::new(app).unwrap(),
        pool,
        worker,
        admin_token,
        requests,
        remote,
    }
}

impl Harness {
    /// A stored project of `provider` that uses `account`, with a webhook.
    async fn project(&self, provider: &str, account: &str) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        let slug = format!("{provider}-{}", &id[..8]);
        db::create_project(
            &self.pool,
            db::CreateProject {
                id: id.clone(),
                slug: slug.clone(),
                name: "Demo".to_string(),
                description: None,
                provider: provider.to_string(),
                root_path: format!("/tmp/{slug}"),
                remote_owner: Some("owner".to_string()),
                remote_repo: Some("repo".to_string()),
                remote_branch: Some("main".to_string()),
                access_token: Some("project-test-value".to_string()),
                connected_account_id: Some(account.to_string()),
                project_group: None,
                index_patterns: None,
                ignore_patterns: None,
            },
        )
        .await
        .unwrap();
        db::set_webhook_info(&self.pool, &id, Some("999"), Some("test-secret"))
            .await
            .unwrap();
        id
    }

    async fn get(&self, path: &str) -> (u16, String) {
        let response = self
            .server
            .get(path)
            .add_header(AUTHORIZATION, common::bearer_auth(&self.admin_token))
            .await;
        (response.status_code().as_u16(), response.text())
    }

    async fn delete(&self, path: &str) -> (u16, String) {
        let response = self
            .server
            .delete(path)
            .add_header(AUTHORIZATION, common::bearer_auth(&self.admin_token))
            .await;
        (response.status_code().as_u16(), response.text())
    }

    async fn post(&self, path: &str, body: Value) -> (u16, String) {
        let response = self
            .server
            .post(path)
            .add_header(AUTHORIZATION, common::bearer_auth(&self.admin_token))
            .json(&body)
            .await;
        (response.status_code().as_u16(), response.text())
    }

    async fn mcp_tool(&self, name: &str, arguments: Value) -> String {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        });
        self.post("/mcp", body).await.1
    }

    /// Run a job of the project, and return its result and its log.
    async fn run_job(&self, project: &str, job_type: JobType) -> (fold_core::Result<()>, String) {
        let id = format!("{project}-{}", job_type.as_str());
        db::create_job(
            &self.pool,
            db::CreateJob::new(id.clone(), job_type)
                .with_project(project)
                .with_payload(json!({ "pr_number": 5 })),
        )
        .await
        .unwrap();
        let job = db::claim_job_by_id(&self.pool, &id, self.worker.worker_id())
            .await
            .unwrap()
            .expect("the job can be claimed");
        let result = self.worker.process_job(&job.id, &job.job_type).await;
        let log: Vec<String> = sqlx::query_scalar("SELECT message FROM job_logs WHERE job_id = ?")
            .bind(&id)
            .fetch_all(&self.pool)
            .await
            .unwrap();
        (result, log.join("\n"))
    }

    fn assert_no_request(&self, place: &str) {
        let requests = self.requests.lock().unwrap();
        assert!(requests.is_empty(), "{place}: {requests:?}");
    }
}

/// The web app asks for these as soon as an account is picked.
#[tokio::test]
async fn a_gitlab_account_lists_no_repositories_or_branches() {
    let h = setup().await;
    for path in ["repos", "repos/owner/repo/branches"] {
        let (status, body) = h
            .get(&format!("/auth/connections/{GITLAB_ACCOUNT}/{path}"))
            .await;
        assert_eq!(status, 400, "{path}: {body}");
        assert!(body.contains("GitLab accounts are not supported"), "{body}");
        h.assert_no_request(path);
    }

    // A GitHub account still can, with its own token.
    let (status, body) = h
        .get(&format!("/auth/connections/{GITHUB_ACCOUNT}/repos"))
        .await;
    assert_eq!(status, 200, "{body}");
    let requests = h.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("github-test-value"));
}

#[tokio::test]
async fn mcp_tools_refuse_a_gitlab_account() {
    let h = setup().await;
    for (tool, arguments) in [
        (
            "list_repos",
            json!({ "connected_account_id": GITLAB_ACCOUNT }),
        ),
        (
            "list_branches",
            json!({ "connected_account_id": GITLAB_ACCOUNT, "owner": "owner", "repo": "repo" }),
        ),
        (
            "github_project_create",
            json!({
                "connected_account_id": GITLAB_ACCOUNT,
                "repo_url": "https://github.com/owner/repo",
                "name": "Demo"
            }),
        ),
    ] {
        let body = h.mcp_tool(tool, arguments).await;
        assert!(
            body.contains("GitLab accounts are not supported"),
            "{tool}: {body}"
        );
        h.assert_no_request(tool);
    }
    let projects: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(projects, 0);
}

#[tokio::test]
async fn a_project_can_not_be_created_with_an_account_of_another_type() {
    let h = setup().await;
    // No GitLab sign-in provider is configured here, so nothing says that the
    // GitLab account is on gitlab.com.
    let elsewhere = "Self-hosted GitLab is not supported yet";
    for (provider, account, why) in [
        (
            "github",
            Some(GITLAB_ACCOUNT),
            "needs a connected GitHub account",
        ),
        (
            "gitlab",
            Some(GITHUB_ACCOUNT),
            "needs a connected GitLab account",
        ),
        ("gitlab", Some(GITLAB_ACCOUNT), elsewhere),
        ("gitlab", None, elsewhere),
    ] {
        let mut body = json!({
            "slug": "demo",
            "name": "Demo",
            "provider": provider,
            "remote_owner": "owner",
            "remote_repo": "repo"
        });
        if let Some(account) = account {
            body["connected_account_id"] = json!(account);
        }
        let (status, body) = h.post("/projects", body).await;
        assert_eq!(status, 400, "{provider}, {account:?}: {body}");
        assert!(body.contains(why), "{provider}, {account:?}: {body}");
        h.assert_no_request("project creation");
    }
}

#[tokio::test]
async fn a_gitlab_project_has_no_branch_list_or_commit_sync() {
    let h = setup().await;
    let project = h.project("gitlab", GITLAB_ACCOUNT).await;

    let (status, body) = h.get(&format!("/projects/{project}/branches")).await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body.contains("not supported for GitLab projects yet"),
        "{body}"
    );
    h.assert_no_request("project branches");

    let (status, body) = h
        .post(&format!("/projects/{project}/sync-commits"), json!({}))
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body.contains("not supported for GitLab projects yet"),
        "{body}"
    );
    h.assert_no_request("sync-commits");
}

#[tokio::test]
async fn jobs_of_a_gitlab_project_say_it_is_not_supported_and_finish() {
    let h = setup().await;
    let project = h.project("gitlab", GITLAB_ACCOUNT).await;
    for (job_type, says) in [
        (
            JobType::SyncCommits,
            "Commit sync is not supported for GitLab projects yet",
        ),
        (JobType::IndexHistory, "only supported for GitHub projects"),
        (
            JobType::AnalyzePullRequest,
            "only works with GitHub projects",
        ),
        (JobType::SyncPullRequests, "only works with GitHub projects"),
    ] {
        let place = job_type.as_str();
        let (result, log) = h.run_job(&project, job_type).await;
        assert!(result.is_ok(), "{place}: {result:?}");
        assert!(log.contains(says), "{place}: {log}");
        h.assert_no_request(place);
    }
}

/// Projects stored before the account was checked can still have this mix.
#[tokio::test]
async fn a_stored_project_never_uses_an_account_of_another_type() {
    let h = setup().await;
    for (provider, account, why) in [
        ("github", GITLAB_ACCOUNT, "needs a connected GitHub account"),
        ("gitlab", GITHUB_ACCOUNT, "needs a connected GitLab account"),
    ] {
        let project = h.project(provider, account).await;
        let webhook = format!("/projects/{project}/webhook");

        let mut answers = vec![
            ("add webhook", 400, h.post(&webhook, json!({})).await),
            ("remove webhook", 400, h.delete(&webhook).await),
            ("webhook status", 200, h.get(&webhook).await),
        ];
        if provider == "github" {
            let branches = h.get(&format!("/projects/{project}/branches")).await;
            answers.push(("branches", 400, branches));
        }
        for (place, expected, (status, body)) in answers {
            assert_eq!(status, expected, "{provider}, {place}: {body}");
            assert!(body.contains(why), "{provider}, {place}: {body}");
        }
        h.assert_no_request(provider);

        let mut job_types = vec![JobType::IndexRepo, JobType::ReindexRepo];
        if provider == "github" {
            job_types.extend([
                JobType::SyncCommits,
                JobType::IndexHistory,
                JobType::AnalyzePullRequest,
                JobType::SyncPullRequests,
            ]);
        }
        for job_type in job_types {
            let place = job_type.as_str();
            let (result, _) = h.run_job(&project, job_type).await;
            assert!(
                matches!(&result, Err(Error::Validation(reason)) if reason.contains(why)),
                "{provider}, {place}: {result:?}"
            );
            h.assert_no_request(place);
        }

        // Deleting still works, and says that the webhook is left.
        let (status, body) = h.delete(&format!("/projects/{project}")).await;
        assert_eq!(status, 200, "{provider}: {body}");
        assert!(body.contains("The webhook was not removed"), "{body}");
        assert!(body.contains(why), "{body}");
        h.assert_no_request("project deletion");
    }
}

#[tokio::test]
async fn deleting_a_mismatched_connection_drops_its_stored_project_token() {
    let h = setup().await;
    let github_with_gitlab = h.project("github", GITLAB_ACCOUNT).await;
    let github_with_github = h.project("github", GITHUB_ACCOUNT).await;

    let (status, body) = h
        .delete(&format!("/auth/connections/{GITLAB_ACCOUNT}"))
        .await;
    assert_eq!(status, 200, "{body}");

    let (status, body) = h
        .post(
            &format!("/projects/{github_with_gitlab}/webhook"),
            json!({}),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("No access token"), "{body}");
    h.assert_no_request("webhook after deleting mismatched connection");

    // Removing a GitHub connection still leaves a matching GitHub project's stored token intact.
    let (status, body) = h
        .delete(&format!("/auth/connections/{GITHUB_ACCOUNT}"))
        .await;
    assert_eq!(status, 200, "{body}");
    let stored: Option<String> =
        sqlx::query_scalar("SELECT access_token FROM projects WHERE id = ?")
            .bind(&github_with_github)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(stored.as_deref(), Some("project-test-value"));
}
