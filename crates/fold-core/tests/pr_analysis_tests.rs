//! Integration tests for asynchronous PR diff analysis, persistence across
//! webhook events, searchable linked PR memories, fast 202 webhook responses,
//! and explicit PR backfill.

mod common;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    extract::{Path as AxumPath, Query as AxumQuery, State as AxumState},
    http::{Request, StatusCode},
    routing::{get, post},
    Json, Router,
};
use fold_core::config::{AuthConfig, EmbeddingConfig, EmbeddingProvider, LlmConfig, LlmProvider};
use fold_core::db::{self, DbPool, JobType};
use fold_core::models::{MemoryCreate, MemorySource, MemoryType};
use fold_core::services::{
    AuthService, CommitIndexerService, ContentResolverService, EmbeddingService, EventBroadcaster,
    FoldStorageService, GitHubCommit, GitHubFile, GitHubPullRequestBranch, GitHubPullRequestInfo,
    GitHubService, GitHubUser, GitLabService, GitLocalService, GitService, GraphService,
    IndexGuard, IndexerService, JobWorker, LinkerService, LlmService, MemoryService,
    MetaStorageService, PrIndexerService, ProjectService, ProviderRegistry, QdrantService,
};
use fold_core::{api, AppState};
use fold_qdrant::QdrantConfig;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use tower::ServiceExt;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

fn sign_github(body: &[u8], secret: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

fn pr_webhook_body(
    action: &str,
    number: u32,
    title: &str,
    state: &str,
    merged: bool,
    merged_at: Option<&str>,
    body_text: Option<&str>,
) -> Vec<u8> {
    pr_webhook_body_with_association(
        action,
        number,
        title,
        state,
        merged,
        merged_at,
        body_text,
        Some("MEMBER"),
    )
}

#[allow(clippy::too_many_arguments)]
fn pr_webhook_body_with_association(
    action: &str,
    number: u32,
    title: &str,
    state: &str,
    merged: bool,
    merged_at: Option<&str>,
    body_text: Option<&str>,
    author_association: Option<&str>,
) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "action": action,
        "repository": {
            "id": 1001,
            "name": "demo-repo",
            "full_name": "demo-org/demo-repo",
            "default_branch": "main"
        },
        "sender": {
            "id": 1,
            "login": "octocat"
        },
        "pull_request": {
            "number": number,
            "title": title,
            "body": body_text,
            "state": state,
            "author_association": author_association,
            "user": {
                "id": 2,
                "login": "alice"
            },
            "head": {
                "ref": format!("feat/pr-{number}"),
                "sha": format!("headsha{number}")
            },
            "base": {
                "ref": "main",
                "sha": "basesha000"
            },
            "merged": merged,
            "created_at": "2026-12-10T12:00:00Z",
            "merged_at": merged_at
        }
    }))
    .unwrap()
}

fn sample_pr_info(
    number: u32,
    title: &str,
    state: &str,
    merged_at: Option<&str>,
) -> GitHubPullRequestInfo {
    sample_pr_info_with_association(number, title, state, merged_at, Some("MEMBER"))
}

fn sample_pr_info_with_association(
    number: u32,
    title: &str,
    state: &str,
    merged_at: Option<&str>,
    author_association: Option<&str>,
) -> GitHubPullRequestInfo {
    GitHubPullRequestInfo {
        number,
        title: title.to_string(),
        body: Some(format!("Body for PR #{number}")),
        state: state.to_string(),
        author_association: author_association.map(|s| s.to_string()),
        user: Some(GitHubUser {
            login: "alice".to_string(),
            id: 2,
            avatar_url: None,
        }),
        head: GitHubPullRequestBranch {
            branch: format!("feat/pr-{number}"),
            sha: format!("sha-{number}"),
        },
        base: GitHubPullRequestBranch {
            branch: "main".to_string(),
            sha: "main-sha".to_string(),
        },
        created_at: "2026-12-01T10:00:00Z".to_string(),
        updated_at: Some("2026-12-02T10:00:00Z".to_string()),
        merged_at: merged_at.map(|s| s.to_string()),
        html_url: Some(format!("https://github.com/demo-org/demo-repo/pull/{number}")),
    }
}

#[derive(Clone, Default)]
struct MockGitHubState {
    pulls: Arc<Mutex<Vec<GitHubPullRequestInfo>>>,
    files_by_pr: Arc<Mutex<HashMap<u32, Vec<GitHubFile>>>>,
    files_hits_by_pr: Arc<Mutex<HashMap<u32, usize>>>,
    total_hits: Arc<AtomicUsize>,
    delay: Arc<Mutex<Duration>>,
}

#[derive(Clone)]
struct MockLlmState {
    hits: Arc<AtomicUsize>,
    fail: Arc<AtomicBool>,
    delay: Arc<Mutex<Duration>>,
    reply_prefix: Arc<Mutex<String>>,
}

impl Default for MockLlmState {
    fn default() -> Self {
        Self {
            hits: Arc::new(AtomicUsize::new(0)),
            fail: Arc::new(AtomicBool::new(false)),
            delay: Arc::new(Mutex::new(Duration::ZERO)),
            reply_prefix: Arc::new(Mutex::new("Analyzed diff:".to_string())),
        }
    }
}

struct TestHarness {
    pool: DbPool,
    state: AppState,
    app: Router,
    worker: JobWorker,
    admin_token: String,
    project_id: String,
    project_slug: String,
    webhook_secret: String,
    github_mock: MockGitHubState,
    llm_mock: MockLlmState,
    servers: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for TestHarness {
    fn drop(&mut self) {
        for handle in &self.servers {
            handle.abort();
        }
    }
}

async fn start_mock_github(mock: MockGitHubState) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route(
            "/repos/:owner/:repo/pulls",
            get(
                |AxumState(mock): AxumState<MockGitHubState>,
                 AxumQuery(params): AxumQuery<HashMap<String, String>>| async move {
                    mock.total_hits.fetch_add(1, Ordering::SeqCst);
                    let delay = *mock.delay.lock().unwrap();
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let page: usize = params
                        .get("page")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(1);
                    if page > 1 {
                        return Json(Vec::<GitHubPullRequestInfo>::new());
                    }
                    let state_filter = params.get("state").map(String::as_str).unwrap_or("all");
                    let pulls: Vec<GitHubPullRequestInfo> = mock
                        .pulls
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|pr| state_filter == "all" || pr.state == state_filter)
                        .cloned()
                        .collect();
                    Json(pulls)
                },
            ),
        )
        .route(
            "/repos/:owner/:repo/pulls/:number",
            get(
                |AxumState(mock): AxumState<MockGitHubState>,
                 AxumPath((_owner, _repo, number)): AxumPath<(String, String, u32)>| async move {
                    mock.total_hits.fetch_add(1, Ordering::SeqCst);
                    let delay = *mock.delay.lock().unwrap();
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let found = mock
                        .pulls
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|p| p.number == number)
                        .cloned();
                    match found {
                        Some(pr) => (StatusCode::OK, Json(json!(pr))),
                        None => (
                            StatusCode::NOT_FOUND,
                            Json(json!({"message": "Not Found"})),
                        ),
                    }
                },
            ),
        )
        .route(
            "/repos/:owner/:repo/pulls/:number/files",
            get(
                |AxumState(mock): AxumState<MockGitHubState>,
                 AxumPath((_owner, _repo, number)): AxumPath<(String, String, u32)>| async move {
                    mock.total_hits.fetch_add(1, Ordering::SeqCst);
                    *mock
                        .files_hits_by_pr
                        .lock()
                        .unwrap()
                        .entry(number)
                        .or_insert(0) += 1;
                    let delay = *mock.delay.lock().unwrap();
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let files = mock
                        .files_by_pr
                        .lock()
                        .unwrap()
                        .get(&number)
                        .cloned()
                        .unwrap_or_default();
                    Json(files)
                },
            ),
        )
        .with_state(mock);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

async fn start_mock_llm(mock: MockLlmState) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route(
            "/chat/completions",
            post(
                |AxumState(mock): AxumState<MockLlmState>, Json(body): Json<Value>| async move {
                    mock.hits.fetch_add(1, Ordering::SeqCst);
                    let delay = *mock.delay.lock().unwrap();
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    if mock.fail.load(Ordering::SeqCst) {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({"error": {"message": "llm down"}})),
                        );
                    }
                    let prompt = body["messages"][0]["content"]
                        .as_str()
                        .unwrap_or("");
                    let file_line = prompt
                        .lines()
                        .find(|l| l.starts_with("File: "))
                        .unwrap_or("File: unknown");
                    let prefix = mock.reply_prefix.lock().unwrap().clone();
                    let reply = format!(
                        "{prefix} {file_line} — updates token validation and error handling."
                    );
                    (
                        StatusCode::OK,
                        Json(json!({
                            "choices": [{"message": {"content": reply}}],
                            "usage": {"prompt_tokens": 20, "completion_tokens": 15, "total_tokens": 35}
                        })),
                    )
                },
            ),
        )
        .with_state(mock);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

async fn start_mock_embeddings() -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().route(
        "/embeddings",
        post(|| async {
            (
                StatusCode::OK,
                Json(json!({
                    "data": [{"embedding": vec![0.05_f32; 768], "index": 0}],
                    "usage": {"prompt_tokens": 10, "total_tokens": 10}
                })),
            )
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

async fn build_harness() -> TestHarness {
    let pool = common::setup_test_db().await;

    let user_id = "admin-user-pr-test";
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
         VALUES (?, 'github', 'pr-test-sub', 'admin@example.com', 'Admin', 'admin', datetime('now'))",
    )
    .bind(user_id)
    .execute(&pool)
    .await
    .unwrap();

    let project_id = Uuid::new_v4().to_string();
    let project_slug = format!("demo-repo-{}", &project_id[..8]);
    db::create_project(
        &pool,
        db::CreateProject {
            id: project_id.clone(),
            slug: project_slug.clone(),
            name: "Demo Repo".to_string(),
            description: None,
            provider: "github".to_string(),
            root_path: "/tmp/demo-repo".to_string(),
            remote_owner: Some("demo-org".to_string()),
            remote_repo: Some("demo-repo".to_string()),
            remote_branch: Some("main".to_string()),
            access_token: Some("ghp_test_token".to_string()),
            connected_account_id: None,
            project_group: None,
            index_patterns: None,
            ignore_patterns: None,
        },
    )
    .await
    .unwrap();

    let webhook_secret = "pr-test-webhook-secret".to_string();
    db::set_webhook_info(&pool, &project_id, Some("999"), Some(&webhook_secret))
        .await
        .unwrap();

    let admin_token = common::create_test_token(&pool, user_id, Some("[]")).await;

    let github_mock = MockGitHubState::default();
    let llm_mock = MockLlmState::default();
    let (github_url, github_server) = start_mock_github(github_mock.clone()).await;
    let (llm_url, llm_server) = start_mock_llm(llm_mock.clone()).await;
    let (embed_url, embed_server) = start_mock_embeddings().await;

    let qdrant = Arc::new(
        QdrantService::new_stub_store(&QdrantConfig::new("http://127.0.0.1:1", "prtest_")).unwrap(),
    );
    let embeddings = Arc::new(
        EmbeddingService::from_config(&EmbeddingConfig {
            providers: vec![EmbeddingProvider {
                name: "openai".to_string(),
                base_url: embed_url,
                model: "text-embedding-3-small".to_string(),
                api_key: "test-key".to_string(),
                priority: 1,
                search_priority: None,
            }],
            dimension: 768,
        })
        .unwrap(),
    );
    let llm = Arc::new(LlmService::from_config(&LlmConfig {
        providers: vec![LlmProvider {
            name: "mock-llm".to_string(),
            provider_type: Some("openai_compat".to_string()),
            base_url: llm_url,
            model: "mock-model".to_string(),
            api_key: "test-key".to_string(),
            priority: 1,
            extra_headers: None,
        }],
    }));
    let github = Arc::new(GitHubService::with_api_url(github_url));
    let gitlab = Arc::new(GitLabService::new());
    let git_local = Arc::new(GitLocalService::with_base_dir("./test-repos"));
    let fold_storage = Arc::new(FoldStorageService::new());
    let meta_storage = Arc::new(MetaStorageService::new(PathBuf::from("./test_fold")));
    let content_resolver = Arc::new(ContentResolverService::new(pool.clone(), meta_storage));
    let memory = MemoryService::new(
        pool.clone(),
        qdrant.clone(),
        embeddings.clone(),
        llm.clone(),
        fold_storage.clone(),
    );
    let project = ProjectService::new(pool.clone(), qdrant.clone(), embeddings.clone());
    let git_service = Arc::new(GitService::new(
        pool.clone(),
        memory.clone(),
        fold_storage.clone(),
        qdrant.clone(),
        embeddings.clone(),
    ));
    let indexer = IndexerService::new(memory.clone(), llm.clone());
    let graph = GraphService::new(pool.clone());
    let linker = Arc::new(LinkerService::new(
        pool.clone(),
        memory.clone(),
        llm.clone(),
        qdrant.clone(),
        embeddings.clone(),
    ));
    let auth = AuthService::new(
        pool.clone(),
        AuthConfig {
            providers: HashMap::new(),
            bootstrap_token: None,
            admin_api_key: None,
        },
    );
    let providers = Arc::new(ProviderRegistry::with_defaults());
    let events = Arc::new(EventBroadcaster::new());
    let index_guard = IndexGuard::new(llm.clone(), embeddings.clone());

    let commit_indexer = CommitIndexerService::new(pool.clone(), memory.clone());
    let worker = JobWorker::new(
        pool.clone(),
        memory.clone(),
        commit_indexer,
        github.clone(),
        git_local.clone(),
        indexer.clone(),
        llm.clone(),
        events.clone(),
        PathBuf::from("./test-repos"),
        index_guard.clone(),
    );

    let state = AppState {
        db: pool.clone(),
        qdrant,
        embeddings,
        llm,
        github,
        gitlab,
        git_local,
        git_service,
        providers,
        memory,
        project,
        indexer,
        graph,
        linker,
        auth,
        content_resolver,
        fold_storage,
        events,
        index_guard,
    };

    let app = Router::new()
        .merge(api::routes(state.clone()))
        .with_state(state.clone());

    TestHarness {
        pool,
        state,
        app,
        worker,
        admin_token,
        project_id,
        project_slug,
        webhook_secret,
        github_mock,
        llm_mock,
        servers: vec![github_server, llm_server, embed_server],
    }
}

impl TestHarness {
    async fn send_pr_webhook(&self, delivery_id: &str, body: Vec<u8>) -> (StatusCode, Value) {
        self.send_webhook("pull_request", delivery_id, body).await
    }

    async fn send_webhook(
        &self,
        event: &str,
        delivery_id: &str,
        body: Vec<u8>,
    ) -> (StatusCode, Value) {
        let sig = sign_github(&body, &self.webhook_secret);
        let req = Request::builder()
            .method("POST")
            .uri(format!("/webhooks/github/{}", self.project_id))
            .header("Content-Type", "application/json")
            .header("X-GitHub-Event", event)
            .header("X-GitHub-Delivery", delivery_id)
            .header("X-Hub-Signature-256", sig)
            .body(Body::from(body))
            .unwrap();

        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let json = common::extract_json(resp).await;
        (status, json)
    }

    async fn claim_and_run_job(&self, job_id: &str) -> fold_core::Result<()> {
        let claimed = db::claim_job_by_id(&self.pool, job_id, self.worker.worker_id())
            .await?
            .expect("job should be claimable");
        self.worker.process_job(&claimed.id, &claimed.job_type).await
    }
}

/// Webhook answers 202 immediately once recorded and enqueued;
/// slow GitHub/LLM endpoints must NOT delay the HTTP response.
#[tokio::test]
async fn webhook_returns_202_immediately_even_when_analysis_servers_are_slow() {
    let h = build_harness().await;

    // Make both mock GitHub and mock LLM sleep 3 seconds if called.
    *h.github_mock.delay.lock().unwrap() = Duration::from_secs(3);
    *h.llm_mock.delay.lock().unwrap() = Duration::from_secs(3);
    h.github_mock.files_by_pr.lock().unwrap().insert(
        42,
        vec![GitHubFile {
            filename: "src/auth.rs".to_string(),
            status: "modified".to_string(),
            additions: 40,
            deletions: 10,
            patch: Some("@@ -1,5 +1,15 @@\n+validate_token()".to_string()),
        }],
    );

    let body = pr_webhook_body(
        "opened",
        42,
        "Harden token validation",
        "open",
        false,
        None,
        Some("Tightens bearer token verification."),
    );

    let started = Instant::now();
    let (status, resp) = h.send_pr_webhook("deliv-slow-1", body).await;
    let elapsed = started.elapsed();

    assert_eq!(status, StatusCode::ACCEPTED, "webhook must answer 202");
    assert_eq!(resp["status"], "accepted");
    assert!(
        resp["job_id"].as_str().is_some(),
        "opened PR webhook should return queued job_id: {resp}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "webhook took {:?} — slow analysis must not run inline",
        elapsed
    );
    assert_eq!(
        h.github_mock.total_hits.load(Ordering::SeqCst),
        0,
        "webhook must not call GitHub API inline"
    );
    assert_eq!(
        h.llm_mock.hits.load(Ordering::SeqCst),
        0,
        "webhook must not call LLM inline"
    );

    // PR row is recorded immediately and analysis job is pending in queue.
    let pr = db::get_git_pull_request(&h.pool, &h.project_id, 42)
        .await
        .unwrap()
        .expect("PR row recorded");
    assert_eq!(pr.title, "Harden token validation");
    assert_eq!(pr.state, "open");

    let job_id = resp["job_id"].as_str().unwrap();
    let job = db::get_job(&h.pool, job_id).await.unwrap();
    assert_eq!(job.job_type, JobType::AnalyzePullRequest.as_str());
    assert_eq!(job.status, "pending");
}

/// Background job analyzes PR diff, stores a `MemoryType::Pr`
/// memory linked via `git_pull_requests.memory_id`, links modified files, and
/// makes the PR findable via semantic search.
#[tokio::test]
async fn pr_analysis_job_stores_searchable_linked_memory_and_links_modified_files() {
    let h = build_harness().await;

    // Seed an existing indexed file memory so we can verify PR -> file link creation.
    let file_mem_id = IndexerService::path_hash(&h.project_slug, "src/auth.rs");
    h.state
        .memory
        .add(
            &h.project_id,
            &h.project_slug,
            MemoryCreate {
                id: Some(file_mem_id.clone()),
                memory_type: MemoryType::Codebase,
                content: "Authentication module handling bearer tokens".to_string(),
                source: Some(MemorySource::File),
                file_path: Some("src/auth.rs".to_string()),
                title: Some("src/auth.rs".to_string()),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();

    h.github_mock.files_by_pr.lock().unwrap().insert(
        42,
        vec![
            GitHubFile {
                filename: "src/auth.rs".to_string(),
                status: "modified".to_string(),
                additions: 45,
                deletions: 12,
                patch: Some("@@ -10,4 +10,12 @@\n+verify_signature()".to_string()),
            },
            GitHubFile {
                filename: "src/middleware.rs".to_string(),
                status: "added".to_string(),
                additions: 20,
                deletions: 0,
                patch: Some("@@ -0,0 +1,20 @@\n+pub fn check() {}".to_string()),
            },
            GitHubFile {
                filename: "Cargo.lock".to_string(),
                status: "modified".to_string(),
                additions: 300,
                deletions: 250,
                patch: None,
            },
        ],
    );

    let (status, resp) = h
        .send_pr_webhook(
            "deliv-index-1",
            pr_webhook_body(
                "opened",
                42,
                "Add signature verification middleware",
                "open",
                false,
                None,
                Some("Adds signature checks before routing."),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let job_id = resp["job_id"].as_str().unwrap();

    h.claim_and_run_job(job_id)
        .await
        .expect("analyze_pull_request job should succeed");

    let job = db::get_job(&h.pool, job_id).await.unwrap();
    assert_eq!(job.status, "completed");
    let job_result: Value = serde_json::from_str(job.result.as_deref().unwrap()).unwrap();
    assert_eq!(job_result["files_total"], 3);
    assert_eq!(job_result["files_analyzed"], 2, "Cargo.lock must be filtered out");
    assert_eq!(job_result["links_created"], 1);

    // PR row stores both the analysis text and the memory link.
    let expected_memory_id = PrIndexerService::pr_memory_id(&h.project_slug, 42);
    let pr = db::get_git_pull_request(&h.pool, &h.project_id, 42)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pr.memory_id.as_deref(), Some(expected_memory_id.as_str()));
    let desc = pr.description.as_deref().expect("PR description stored");
    assert!(desc.contains("src/auth.rs"));
    assert!(desc.contains("src/middleware.rs"));
    assert!(!desc.contains("Cargo.lock"));

    // Memory exists with MemoryType::Pr and MemorySource::Git.
    let mem = db::get_memory(&h.pool, &expected_memory_id).await.unwrap();
    assert_eq!(mem.memory_type, "pr");
    assert_eq!(mem.source.as_deref(), Some("git"));
    assert_eq!(
        mem.title.as_deref(),
        Some("PR #42: Add signature verification middleware")
    );
    let mem_content = mem.content.as_deref().unwrap();
    assert!(mem_content.contains("Diff Analysis"));
    assert!(mem_content.contains("updates token validation"));

    // Link from PR memory to touched file memory exists.
    let links = db::list_outgoing_links(&h.pool, &expected_memory_id)
        .await
        .unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].target_id, file_mem_id);
    assert_eq!(links[0].link_type, "modifies");

    // Search API finds the PR memory!
    let search_req = common::post_json(
        &format!("/projects/{}/search", h.project_id),
        &h.admin_token,
        json!({
            "query": "signature verification middleware token validation",
            "source": "git",
            "limit": 10,
            "min_score": 0.0
        }),
    );
    let search_resp = h.app.clone().oneshot(search_req).await.unwrap();
    assert_eq!(search_resp.status(), StatusCode::OK);
    let search_json = common::extract_json(search_resp).await;
    let results = search_json["results"].as_array().unwrap();
    assert!(
        results
            .iter()
            .any(|item| item["id"].as_str() == Some(expected_memory_id.as_str())),
        "PR memory must appear in search results: {search_json}"
    );
}

/// Later PR webhook events (edited, ready_for_review,
/// closed/merged, synchronize) MUST NOT overwrite the stored analysis or clear
/// `memory_id`, and re-analysis on `synchronize` updates the same memory in place.
#[tokio::test]
async fn pr_analysis_and_memory_link_are_preserved_across_later_webhook_events() {
    let h = build_harness().await;

    h.github_mock.files_by_pr.lock().unwrap().insert(
        77,
        vec![GitHubFile {
            filename: "src/parser.rs".to_string(),
            status: "modified".to_string(),
            additions: 30,
            deletions: 5,
            patch: Some("@@ -1,2 +1,10 @@\n+parse_v1()".to_string()),
        }],
    );

    // 1. Initial opened webhook + run analysis job.
    let (status, resp) = h
        .send_pr_webhook(
            "deliv-keep-1",
            pr_webhook_body("opened", 77, "Initial PR title", "open", false, None, None),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    h.claim_and_run_job(resp["job_id"].as_str().unwrap())
        .await
        .unwrap();

    let after_open = db::get_git_pull_request(&h.pool, &h.project_id, 77)
        .await
        .unwrap()
        .unwrap();
    let original_desc = after_open.description.clone().expect("analysis stored");
    let original_mem = after_open.memory_id.clone().expect("memory linked");

    // 2. edited event (omits description) -> updates title, keeps analysis & memory_id,
    //    queues a cheap metadata-only refresh that updates the memory title with 0 LLM/GitHub calls.
    let llm_before_edit = h.llm_mock.hits.load(Ordering::SeqCst);
    let gh_before_edit = h.github_mock.total_hits.load(Ordering::SeqCst);
    let (status, resp) = h
        .send_pr_webhook(
            "deliv-keep-2",
            pr_webhook_body("edited", 77, "Renamed PR title", "open", false, None, None),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let edit_job_id = resp["job_id"]
        .as_str()
        .expect("edited on an indexed PR queues metadata-only refresh");

    let after_edit = db::get_git_pull_request(&h.pool, &h.project_id, 77)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_edit.title, "Renamed PR title");
    assert_eq!(after_edit.description.as_deref(), Some(original_desc.as_str()));
    assert_eq!(after_edit.memory_id.as_deref(), Some(original_mem.as_str()));

    h.claim_and_run_job(edit_job_id).await.unwrap();
    assert_eq!(
        h.llm_mock.hits.load(Ordering::SeqCst),
        llm_before_edit,
        "edited metadata refresh must make 0 LLM calls"
    );
    assert_eq!(
        h.github_mock.total_hits.load(Ordering::SeqCst),
        gh_before_edit,
        "edited metadata refresh must make 0 GitHub API calls"
    );
    let mem_after_edit = db::get_memory(&h.pool, &original_mem).await.unwrap();
    assert_eq!(
        mem_after_edit.title.as_deref(),
        Some("PR #77: Renamed PR title")
    );

    // 3. ready_for_review event -> keeps analysis & memory_id, queues no job.
    let (status, resp) = h
        .send_pr_webhook(
            "deliv-keep-3",
            pr_webhook_body(
                "ready_for_review",
                77,
                "Renamed PR title",
                "open",
                false,
                None,
                None,
            ),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(resp["job_id"].is_null());

    let after_ready = db::get_git_pull_request(&h.pool, &h.project_id, 77)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_ready.description.as_deref(), Some(original_desc.as_str()));
    assert_eq!(after_ready.memory_id.as_deref(), Some(original_mem.as_str()));

    // 4. closed + merged event -> updates state & merged_at, keeps analysis & memory_id,
    //    and refreshes memory content/metadata to State: merged with 0 LLM/GitHub calls.
    let llm_before_merge = h.llm_mock.hits.load(Ordering::SeqCst);
    let gh_before_merge = h.github_mock.total_hits.load(Ordering::SeqCst);
    let (status, resp) = h
        .send_pr_webhook(
            "deliv-keep-4",
            pr_webhook_body(
                "closed",
                77,
                "Renamed PR title",
                "closed",
                true,
                Some("2026-12-12T15:00:00Z"),
                None,
            ),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let merge_job_id = resp["job_id"]
        .as_str()
        .expect("closed+merged queues metadata refresh");

    let after_merge = db::get_git_pull_request(&h.pool, &h.project_id, 77)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_merge.state, "merged");
    assert_eq!(
        after_merge.merged_at.as_deref(),
        Some("2026-12-12T15:00:00Z")
    );
    assert_eq!(after_merge.description.as_deref(), Some(original_desc.as_str()));
    assert_eq!(after_merge.memory_id.as_deref(), Some(original_mem.as_str()));

    h.claim_and_run_job(merge_job_id).await.unwrap();
    assert_eq!(
        h.llm_mock.hits.load(Ordering::SeqCst),
        llm_before_merge,
        "merge metadata refresh must make 0 LLM calls"
    );
    assert_eq!(
        h.github_mock.total_hits.load(Ordering::SeqCst),
        gh_before_merge,
        "merge metadata refresh must make 0 GitHub API calls"
    );
    let mem_after_merge = db::get_memory(&h.pool, &original_mem).await.unwrap();
    let merged_content = mem_after_merge.content.as_deref().unwrap();
    assert!(
        merged_content.contains("State: merged"),
        "PR memory must reflect merged state after merge: {merged_content}"
    );
    assert!(
        merged_content.contains("Merged: 2026-12-12T15:00:00Z"),
        "PR memory must include merged_at timestamp: {merged_content}"
    );
    let merged_meta: Value =
        serde_json::from_str(mem_after_merge.metadata.as_deref().unwrap()).unwrap();
    assert_eq!(merged_meta["pr_state"], "merged");

    // 5. synchronize event -> preserves old analysis while job is pending, then updates same memory ID in place.
    *h.llm_mock.reply_prefix.lock().unwrap() = "Re-analyzed v2:".to_string();
    let (status, resp) = h
        .send_pr_webhook(
            "deliv-keep-5",
            pr_webhook_body("synchronize", 77, "Renamed PR title", "open", false, None, None),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let sync_job_id = resp["job_id"].as_str().expect("synchronize queues job");

    // Before the job runs, old analysis is still intact.
    let before_resync = db::get_git_pull_request(&h.pool, &h.project_id, 77)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        before_resync.description.as_deref(),
        Some(original_desc.as_str())
    );

    // After the job runs, description & memory content update in place under the SAME memory_id.
    h.claim_and_run_job(sync_job_id).await.unwrap();
    let after_resync = db::get_git_pull_request(&h.pool, &h.project_id, 77)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_resync.memory_id.as_deref(), Some(original_mem.as_str()));
    assert!(after_resync
        .description
        .as_deref()
        .unwrap()
        .contains("Re-analyzed v2:"));

    let pr_memory_count =
        db::count_project_memories_by_type(&h.pool, &h.project_id, db::MemoryType::Pr)
            .await
            .unwrap();
    assert_eq!(
        pr_memory_count, 1,
        "re-analyzing a PR must upsert the same memory, never duplicate"
    );
}

/// Explicit backfill action (`POST /projects/:id/sync-pull-requests`)
/// fetches and analyzes missed PRs (both unrecorded and unlinked), skips already
/// indexed PRs unless `force=true`, and deduplicates concurrent requests.
#[tokio::test]
async fn backfill_endpoint_queues_sync_job_and_indexes_only_missed_prs() {
    let h = build_harness().await;

    // Seed PR #11 in DB without analysis/memory (simulates a missed webhook analysis).
    db::upsert_git_pull_request(
        &h.pool,
        db::CreateGitPullRequest {
            id: fold_core::models::new_id(),
            project_id: h.project_id.clone(),
            number: 11,
            title: "Missed closed PR".to_string(),
            description: None,
            state: db::PrState::Closed,
            author: Some("alice".to_string()),
            source_branch: Some("fix/11".to_string()),
            target_branch: Some("main".to_string()),
            created_at: "2026-12-01T10:00:00Z".to_string(),
            merged_at: None,
        },
    )
    .await
    .unwrap();

    // Seed PR #12 in DB WITH an existing analysis and linked memory (should be skipped unless force=true).
    let existing_mem_id = PrIndexerService::pr_memory_id(&h.project_slug, 12);
    h.state
        .memory
        .add(
            &h.project_id,
            &h.project_slug,
            MemoryCreate {
                id: Some(existing_mem_id.clone()),
                memory_type: MemoryType::Pr,
                content: "Existing PR #12 memory".to_string(),
                source: Some(MemorySource::Git),
                title: Some("PR #12: Already indexed PR".to_string()),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
    db::upsert_git_pull_request(
        &h.pool,
        db::CreateGitPullRequest {
            id: fold_core::models::new_id(),
            project_id: h.project_id.clone(),
            number: 12,
            title: "Already indexed PR".to_string(),
            description: Some("Existing analysis for PR #12".to_string()),
            state: db::PrState::Open,
            author: Some("alice".to_string()),
            source_branch: Some("feat/12".to_string()),
            target_branch: Some("main".to_string()),
            created_at: "2026-12-01T10:00:00Z".to_string(),
            merged_at: None,
        },
    )
    .await
    .unwrap();
    db::update_pr_analysis(
        &h.pool,
        &h.project_id,
        12,
        "Existing analysis for PR #12",
        &existing_mem_id,
    )
    .await
    .unwrap();

    // Mock GitHub returns PR #10 (merged, never seen before), PR #11 (unlinked), PR #12 (already linked).
    *h.github_mock.pulls.lock().unwrap() = vec![
        sample_pr_info(10, "Merged PR never seen by webhook", "closed", Some("2026-12-05T09:00:00Z")),
        sample_pr_info(11, "Missed closed PR", "closed", None),
        sample_pr_info(12, "Already indexed PR", "open", None),
    ];
    {
        let mut map = h.github_mock.files_by_pr.lock().unwrap();
        for num in [10_u32, 11, 12] {
            map.insert(
                num,
                vec![GitHubFile {
                    filename: format!("src/feature_{num}.rs"),
                    status: "modified".to_string(),
                    additions: 25,
                    deletions: 4,
                    patch: Some(format!("@@ -1,2 +1,10 @@\n+change_{num}()")),
                }],
            );
        }
    }

    // Call explicit backfill endpoint.
    let req = Request::builder()
        .method("POST")
        .uri(format!("/projects/{}/sync-pull-requests", h.project_id))
        .header("Authorization", format!("Bearer {}", h.admin_token))
        .body(Body::empty())
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = common::extract_json(resp).await;
    let job_id = body["job_id"]
        .as_str()
        .expect("backfill endpoint returns job_id")
        .to_string();

    // Calling again while queued deduplicates to the same job.
    let dup_req = Request::builder()
        .method("POST")
        .uri(format!("/projects/{}/sync-pull-requests", h.project_id))
        .header("Authorization", format!("Bearer {}", h.admin_token))
        .body(Body::empty())
        .unwrap();
    let dup_resp = h.app.clone().oneshot(dup_req).await.unwrap();
    assert_eq!(dup_resp.status(), StatusCode::OK);
    let dup_body = common::extract_json(dup_resp).await;
    assert_eq!(dup_body["job_id"].as_str(), Some(job_id.as_str()));

    // Execute the backfill job.
    h.claim_and_run_job(&job_id)
        .await
        .expect("sync_pull_requests job should succeed");

    let job = db::get_job(&h.pool, &job_id).await.unwrap();
    assert_eq!(job.status, "completed");
    let result: Value = serde_json::from_str(job.result.as_deref().unwrap()).unwrap();
    assert_eq!(result["total_seen"], 3);
    assert_eq!(result["analyzed"], 2);
    assert_eq!(result["skipped"], 1);
    assert_eq!(result["failed"], 0);

    // PR #10 (merged, previously missing) and PR #11 (previously unlinked) are now indexed & linked.
    let pr10 = db::get_git_pull_request(&h.pool, &h.project_id, 10)
        .await
        .unwrap()
        .expect("PR #10 inserted");
    assert_eq!(pr10.state, "merged");
    assert!(pr10.memory_id.is_some());
    assert!(pr10.description.as_deref().unwrap().contains("src/feature_10.rs"));

    let pr11 = db::get_git_pull_request(&h.pool, &h.project_id, 11)
        .await
        .unwrap()
        .unwrap();
    assert!(pr11.memory_id.is_some());
    assert!(pr11.description.as_deref().unwrap().contains("src/feature_11.rs"));

    // PR #12 was skipped: its files endpoint was never called and its existing analysis stayed intact.
    assert_eq!(
        h.github_mock.files_hits_by_pr.lock().unwrap().get(&12).copied().unwrap_or(0),
        0,
        "already-indexed PR #12 must be skipped without force"
    );
    let pr12 = db::get_git_pull_request(&h.pool, &h.project_id, 12)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pr12.description.as_deref(),
        Some("Existing analysis for PR #12")
    );

    // Now force-backfill PR #12 explicitly via `?force=true&pr_numbers=12`.
    let force_req = Request::builder()
        .method("POST")
        .uri(format!(
            "/projects/{}/sync-pull-requests?force=true&pr_numbers=12",
            h.project_id
        ))
        .header("Authorization", format!("Bearer {}", h.admin_token))
        .body(Body::empty())
        .unwrap();
    let force_resp = h.app.clone().oneshot(force_req).await.unwrap();
    assert_eq!(force_resp.status(), StatusCode::OK);
    let force_body = common::extract_json(force_resp).await;
    let force_job_id = force_body["job_id"].as_str().unwrap();

    h.claim_and_run_job(force_job_id).await.unwrap();

    let pr12_after = db::get_git_pull_request(&h.pool, &h.project_id, 12)
        .await
        .unwrap()
        .unwrap();
    assert!(pr12_after
        .description
        .as_deref()
        .unwrap()
        .contains("src/feature_12.rs"));
}

/// Edge cases:
/// - If every LLM call fails for an impactful PR, the job returns Err (for retry)
///   and leaves `memory_id` unset so nothing is falsely marked done.
/// - A trivial PR (<= 2 changed lines) skips LLM calls yet still creates a
///   searchable metadata memory and links `memory_id`.
#[tokio::test]
async fn pr_analysis_job_fails_on_total_llm_failure_and_handles_trivial_prs() {
    let h = build_harness().await;

    // Part A: impactful PR + failing LLM -> returns Err, memory_id stays None.
    h.llm_mock.fail.store(true, Ordering::SeqCst);
    h.github_mock.files_by_pr.lock().unwrap().insert(
        50,
        vec![GitHubFile {
            filename: "src/core.rs".to_string(),
            status: "modified".to_string(),
            additions: 20,
            deletions: 5,
            patch: Some("@@ -1,2 +1,10 @@\n+big_change()".to_string()),
        }],
    );

    let (status, resp) = h
        .send_pr_webhook(
            "deliv-fail-1",
            pr_webhook_body("opened", 50, "LLM down PR", "open", false, None, None),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let err = h
        .claim_and_run_job(resp["job_id"].as_str().unwrap())
        .await
        .expect_err("total LLM failure must return Err so job worker retries");
    assert!(!err.to_string().is_empty());

    let pr50 = db::get_git_pull_request(&h.pool, &h.project_id, 50)
        .await
        .unwrap()
        .unwrap();
    assert!(pr50.memory_id.is_none());
    assert!(pr50.description.is_none());

    // Part B: trivial 1-line PR -> zero LLM calls, still creates linked searchable memory.
    h.llm_mock.fail.store(false, Ordering::SeqCst);
    h.llm_mock.hits.store(0, Ordering::SeqCst);
    h.github_mock.files_by_pr.lock().unwrap().insert(
        51,
        vec![GitHubFile {
            filename: "README.md".to_string(),
            status: "modified".to_string(),
            additions: 1,
            deletions: 1,
            patch: Some("@@ -1 +1 @@\n-typo\n+fixed".to_string()),
        }],
    );

    let (status, resp) = h
        .send_pr_webhook(
            "deliv-trivial-1",
            pr_webhook_body("opened", 51, "Fix README typo", "open", false, None, None),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    h.claim_and_run_job(resp["job_id"].as_str().unwrap())
        .await
        .unwrap();

    assert_eq!(
        h.llm_mock.hits.load(Ordering::SeqCst),
        0,
        "trivial PR should not spend LLM tokens"
    );
    let pr51 = db::get_git_pull_request(&h.pool, &h.project_id, 51)
        .await
        .unwrap()
        .unwrap();
    assert!(pr51.memory_id.is_some());
    assert!(pr51.description.as_deref().unwrap().contains("README.md"));
}

/// Coalescing & endpoint validation:
/// - Rapid `opened` + `synchronize` webhooks for the same PR coalesce into one
///   queued job, while a different PR number gets its own job.
/// - `POST /projects/:id/sync-pull-requests` enforces auth, GitHub provider, and state validation.
#[tokio::test]
async fn webhook_deduplicates_per_pr_and_backfill_validates_inputs() {
    let h = build_harness().await;

    let (s1, r1) = h
        .send_pr_webhook(
            "deliv-coalesce-1",
            pr_webhook_body("opened", 7, "PR seven", "open", false, None, None),
        )
        .await;
    let (s2, r2) = h
        .send_pr_webhook(
            "deliv-coalesce-2",
            pr_webhook_body("synchronize", 7, "PR seven", "open", false, None, None),
        )
        .await;
    let (s3, r3) = h
        .send_pr_webhook(
            "deliv-coalesce-3",
            pr_webhook_body("opened", 8, "PR eight", "open", false, None, None),
        )
        .await;

    assert_eq!(s1, StatusCode::ACCEPTED);
    assert_eq!(s2, StatusCode::ACCEPTED);
    assert_eq!(s3, StatusCode::ACCEPTED);
    assert_eq!(
        r1["job_id"], r2["job_id"],
        "rapid opened + synchronize on the same PR should coalesce into one pending job"
    );
    assert_ne!(
        r1["job_id"], r3["job_id"],
        "distinct PR numbers must get distinct analysis jobs"
    );

    // Unauthenticated backfill request is rejected (401).
    let unauth_req = Request::builder()
        .method("POST")
        .uri(format!("/projects/{}/sync-pull-requests", h.project_id))
        .body(Body::empty())
        .unwrap();
    let unauth_resp = h.app.clone().oneshot(unauth_req).await.unwrap();
    assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED);

    // Invalid state parameter is rejected (400).
    let bad_state_req = Request::builder()
        .method("POST")
        .uri(format!(
            "/projects/{}/sync-pull-requests?state=bogus",
            h.project_id
        ))
        .header("Authorization", format!("Bearer {}", h.admin_token))
        .body(Body::empty())
        .unwrap();
    let bad_state_resp = h.app.clone().oneshot(bad_state_req).await.unwrap();
    assert_eq!(bad_state_resp.status(), StatusCode::BAD_REQUEST);

    // Local project is rejected (400).
    let local_id = common::create_test_project(&h.pool, "local-proj", "Local Project").await;
    let local_req = Request::builder()
        .method("POST")
        .uri(format!("/projects/{local_id}/sync-pull-requests"))
        .header("Authorization", format!("Bearer {}", h.admin_token))
        .body(Body::empty())
        .unwrap();
    let local_resp = h.app.clone().oneshot(local_req).await.unwrap();
    assert_eq!(local_resp.status(), StatusCode::BAD_REQUEST);
}

/// External contributor PRs (`NONE`, `FIRST_TIME_CONTRIBUTOR`, etc.) must not
/// be analyzed or stored in searchable memory pre-merge (neither via webhook
/// nor via backfill); once merged they are analyzed and indexed normally.
#[tokio::test]
async fn outsider_prs_wait_until_merge_for_both_webhook_and_backfill() {
    let h = build_harness().await;

    h.github_mock.files_by_pr.lock().unwrap().insert(
        200,
        vec![GitHubFile {
            filename: "src/contrib.rs".to_string(),
            status: "added".to_string(),
            additions: 30,
            deletions: 0,
            patch: Some("@@ -0,0 +1,30 @@\n+pub fn contrib() {}".to_string()),
        }],
    );

    // 1. Outsider opened + synchronize -> 202, PR row stored, NO job queued, NO memory.
    let (s1, r1) = h
        .send_pr_webhook(
            "deliv-outsider-1",
            pr_webhook_body_with_association(
                "opened",
                200,
                "External PR",
                "open",
                false,
                None,
                Some("Untrusted body text"),
                Some("FIRST_TIME_CONTRIBUTOR"),
            ),
        )
        .await;
    assert_eq!(s1, StatusCode::ACCEPTED);
    assert!(
        r1["job_id"].is_null(),
        "unmerged outsider PR must not queue analysis on opened"
    );

    let (s2, r2) = h
        .send_pr_webhook(
            "deliv-outsider-2",
            pr_webhook_body_with_association(
                "synchronize",
                200,
                "External PR",
                "open",
                false,
                None,
                Some("Untrusted body text"),
                Some("NONE"),
            ),
        )
        .await;
    assert_eq!(s2, StatusCode::ACCEPTED);
    assert!(
        r2["job_id"].is_null(),
        "unmerged outsider PR must not queue analysis on synchronize"
    );

    // 2. Outsider closed WITHOUT merge -> still NO job queued.
    let (s3, r3) = h
        .send_pr_webhook(
            "deliv-outsider-3",
            pr_webhook_body_with_association(
                "closed",
                200,
                "External PR",
                "closed",
                false,
                None,
                None,
                Some("NONE"),
            ),
        )
        .await;
    assert_eq!(s3, StatusCode::ACCEPTED);
    assert!(
        r3["job_id"].is_null(),
        "rejected outsider PR must not queue analysis"
    );

    let jobs_before_merge =
        db::list_project_jobs_of_type(&h.pool, &h.project_id, JobType::AnalyzePullRequest, 10)
            .await
            .unwrap();
    assert!(jobs_before_merge.is_empty());

    // 3. Outsider PR merged -> queues full analysis and creates linked searchable memory.
    let (s4, r4) = h
        .send_pr_webhook(
            "deliv-outsider-4",
            pr_webhook_body_with_association(
                "closed",
                200,
                "External PR",
                "closed",
                true,
                Some("2026-12-14T10:00:00Z"),
                Some("Merged contribution"),
                Some("FIRST_TIME_CONTRIBUTOR"),
            ),
        )
        .await;
    assert_eq!(s4, StatusCode::ACCEPTED);
    let merge_job_id = r4["job_id"]
        .as_str()
        .expect("merged outsider PR must enqueue full analysis");
    h.claim_and_run_job(merge_job_id).await.unwrap();

    let pr200 = db::get_git_pull_request(&h.pool, &h.project_id, 200)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pr200.state, "merged");
    let pr200_mem_id = pr200.memory_id.as_deref().expect("memory linked");
    assert!(pr200.description.as_deref().unwrap().contains("src/contrib.rs"));

    // 3b. Post-merge edit by external author must NOT rewrite searchable memory.
    let mem_before_edit = db::get_memory(&h.pool, pr200_mem_id).await.unwrap();
    let (s5, r5) = h
        .send_pr_webhook(
            "deliv-outsider-5",
            pr_webhook_body_with_association(
                "edited",
                200,
                "Tampered title after merge",
                "closed",
                true,
                Some("2026-12-14T10:00:00Z"),
                Some("Injected post-merge body text"),
                Some("FIRST_TIME_CONTRIBUTOR"),
            ),
        )
        .await;
    assert_eq!(s5, StatusCode::ACCEPTED);
    assert!(
        r5["job_id"].is_null(),
        "post-merge edit by non-member author must not queue memory refresh"
    );
    let mem_after_edit = db::get_memory(&h.pool, pr200_mem_id).await.unwrap();
    assert_eq!(
        mem_after_edit.content, mem_before_edit.content,
        "post-merge outsider edit must leave memory content unchanged"
    );
    assert_eq!(
        mem_after_edit.title, mem_before_edit.title,
        "post-merge outsider edit must leave memory title unchanged"
    );
    let pr200_jobs =
        db::list_project_jobs_of_type(&h.pool, &h.project_id, JobType::AnalyzePullRequest, 10)
            .await
            .unwrap();
    assert_eq!(
        pr200_jobs.len(),
        1,
        "no new analyze_pull_request job should be created for post-merge outsider edit"
    );

    // 4. Backfill enforces the same rule: unmerged outsider skipped, merged outsider & open collaborator indexed.
    *h.github_mock.pulls.lock().unwrap() = vec![
        sample_pr_info_with_association(201, "Open stranger PR", "open", None, Some("NONE")),
        sample_pr_info_with_association(
            202,
            "Merged stranger PR",
            "closed",
            Some("2026-12-10T09:00:00Z"),
            Some("FIRST_TIME_CONTRIBUTOR"),
        ),
        sample_pr_info_with_association(
            203,
            "Open collaborator PR",
            "open",
            None,
            Some("COLLABORATOR"),
        ),
    ];
    {
        let mut map = h.github_mock.files_by_pr.lock().unwrap();
        for num in [201_u32, 202, 203] {
            map.insert(
                num,
                vec![GitHubFile {
                    filename: format!("src/pr_{num}.rs"),
                    status: "modified".to_string(),
                    additions: 20,
                    deletions: 2,
                    patch: Some(format!("@@ -1,2 +1,10 @@\n+pr_{num}()")),
                }],
            );
        }
    }

    let req = Request::builder()
        .method("POST")
        .uri(format!("/projects/{}/sync-pull-requests", h.project_id))
        .header("Authorization", format!("Bearer {}", h.admin_token))
        .body(Body::empty())
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = common::extract_json(resp).await;
    let backfill_job_id = body["job_id"].as_str().unwrap();

    h.claim_and_run_job(backfill_job_id).await.unwrap();

    assert_eq!(
        h.github_mock
            .files_hits_by_pr
            .lock()
            .unwrap()
            .get(&201)
            .copied()
            .unwrap_or(0),
        0,
        "unmerged outsider PR #201 must not have files fetched during backfill"
    );
    let pr201 = db::get_git_pull_request(&h.pool, &h.project_id, 201)
        .await
        .unwrap()
        .unwrap();
    assert!(pr201.memory_id.is_none());

    let pr202 = db::get_git_pull_request(&h.pool, &h.project_id, 202)
        .await
        .unwrap()
        .unwrap();
    assert!(pr202.memory_id.is_some());

    let pr203 = db::get_git_pull_request(&h.pool, &h.project_id, 203)
        .await
        .unwrap()
        .unwrap();
    assert!(pr203.memory_id.is_some());
}

/// Per-PR exclusion prevents two `analyze_pull_request` jobs for the same PR
/// from running concurrently, and the staleness guard prevents an older job
/// from overwriting a newer push's analysis.
#[tokio::test]
async fn per_pr_claim_exclusion_and_staleness_guard_prevent_older_diff_overwrite() {
    let h = build_harness().await;

    h.github_mock.files_by_pr.lock().unwrap().insert(
        91,
        vec![GitHubFile {
            filename: "src/race.rs".to_string(),
            status: "modified".to_string(),
            additions: 20,
            deletions: 4,
            patch: Some("@@ -1,2 +1,10 @@\n+race_v2()".to_string()),
        }],
    );

    // 1. Enqueue job A for PR #91 and claim it (now running).
    let (s1, r1) = h
        .send_pr_webhook(
            "deliv-race-1",
            pr_webhook_body("opened", 91, "Race PR", "open", false, None, None),
        )
        .await;
    assert_eq!(s1, StatusCode::ACCEPTED);
    let job_a_id = r1["job_id"].as_str().unwrap().to_string();

    let claimed_a = db::claim_job(&h.pool, h.worker.worker_id())
        .await
        .unwrap()
        .expect("job A claimed");
    assert_eq!(claimed_a.id, job_a_id);

    // 2. While job A is running, synchronize arrives for PR #91 (job B) and opened for PR #92 (job C).
    let (s2, r2) = h
        .send_pr_webhook(
            "deliv-race-2",
            pr_webhook_body("synchronize", 91, "Race PR", "open", false, None, None),
        )
        .await;
    assert_eq!(s2, StatusCode::ACCEPTED);
    let job_b_id = r2["job_id"].as_str().unwrap().to_string();
    assert_ne!(job_a_id, job_b_id, "push while running queues successor job B");

    let (s3, r3) = h
        .send_pr_webhook(
            "deliv-race-3",
            pr_webhook_body("opened", 92, "Other PR", "open", false, None, None),
        )
        .await;
    assert_eq!(s3, StatusCode::ACCEPTED);
    let job_c_id = r3["job_id"].as_str().unwrap().to_string();

    // 3. Another worker slot calling claim_job must NOT claim job B while job A is running,
    //    but CAN claim job C (a different PR).
    let claimed_next = db::claim_job(&h.pool, "worker-slot-2")
        .await
        .unwrap()
        .expect("different PR #92 should be claimable");
    assert_eq!(claimed_next.id, job_c_id);

    let claimed_none = db::claim_job(&h.pool, "worker-slot-3").await.unwrap();
    assert!(
        claimed_none.is_none(),
        "job B for PR #91 must wait while job A for PR #91 is still running"
    );

    // 4. Job A sees newer full job B -> skips stale write and completes without touching PR #91's analysis.
    *h.llm_mock.reply_prefix.lock().unwrap() = "Stale v1:".to_string();
    h.worker
        .process_job(&job_a_id, JobType::AnalyzePullRequest.as_str())
        .await
        .unwrap();
    let pr91_after_a = db::get_git_pull_request(&h.pool, &h.project_id, 91)
        .await
        .unwrap()
        .unwrap();
    assert!(
        pr91_after_a.description.is_none(),
        "superseded job A must not write stale analysis"
    );
    let job_a_row = db::get_job(&h.pool, &job_a_id).await.unwrap();
    assert_eq!(job_a_row.status, "completed");
    let job_a_res: Value = serde_json::from_str(job_a_row.result.as_deref().unwrap()).unwrap();
    assert_eq!(job_a_res["superseded"], true);

    // 5. Now that job A is finished, job B is claimable and writes the fresh v2 analysis.
    *h.llm_mock.reply_prefix.lock().unwrap() = "Fresh v2:".to_string();
    let claimed_b = db::claim_job(&h.pool, h.worker.worker_id())
        .await
        .unwrap()
        .expect("job B now claimable after job A completes");
    assert_eq!(claimed_b.id, job_b_id);
    h.worker
        .process_job(&job_b_id, JobType::AnalyzePullRequest.as_str())
        .await
        .unwrap();

    let pr91_after_b = db::get_git_pull_request(&h.pool, &h.project_id, 91)
        .await
        .unwrap()
        .unwrap();
    assert!(pr91_after_b
        .description
        .as_deref()
        .unwrap()
        .contains("Fresh v2:"));
    assert!(pr91_after_b.memory_id.is_some());
}

/// Backfill `limit` defaults to 200, clamps at the server ceiling of 1000, and rejects 0.
#[tokio::test]
async fn backfill_limit_defaults_to_200_clamps_to_1000_and_rejects_zero() {
    let h = build_harness().await;

    // Default limit = 200.
    let req = Request::builder()
        .method("POST")
        .uri(format!("/projects/{}/sync-pull-requests", h.project_id))
        .header("Authorization", format!("Bearer {}", h.admin_token))
        .body(Body::empty())
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = common::extract_json(resp).await;
    let default_job_id = body["job_id"].as_str().unwrap();
    let default_job = db::get_job(&h.pool, default_job_id).await.unwrap();
    let default_payload: Value =
        serde_json::from_str(default_job.payload.as_deref().unwrap()).unwrap();
    assert_eq!(default_payload["limit"], 200);

    // Cancel so next request creates a fresh job, then request limit=999999 -> clamped to 1000.
    db::cancel_job(&h.pool, default_job_id).await.unwrap();
    let clamp_req = Request::builder()
        .method("POST")
        .uri(format!(
            "/projects/{}/sync-pull-requests?limit=999999",
            h.project_id
        ))
        .header("Authorization", format!("Bearer {}", h.admin_token))
        .body(Body::empty())
        .unwrap();
    let clamp_resp = h.app.clone().oneshot(clamp_req).await.unwrap();
    assert_eq!(clamp_resp.status(), StatusCode::OK);
    let clamp_body = common::extract_json(clamp_resp).await;
    let clamp_job = db::get_job(&h.pool, clamp_body["job_id"].as_str().unwrap())
        .await
        .unwrap();
    let clamp_payload: Value =
        serde_json::from_str(clamp_job.payload.as_deref().unwrap()).unwrap();
    assert_eq!(clamp_payload["limit"], 1000);

    // limit=0 is rejected with 400.
    let zero_req = Request::builder()
        .method("POST")
        .uri(format!(
            "/projects/{}/sync-pull-requests?limit=0",
            h.project_id
        ))
        .header("Authorization", format!("Bearer {}", h.admin_token))
        .body(Body::empty())
        .unwrap();
    let zero_resp = h.app.clone().oneshot(zero_req).await.unwrap();
    assert_eq!(zero_resp.status(), StatusCode::BAD_REQUEST);
}

/// Security checks:
/// - Missing signature, invalid signature, and no configured webhook secret all
///   reject `pull_request` webhooks with 401 and create zero `analyze_pull_request` jobs.
/// - A project Viewer is refused (403) on `POST /projects/:id/sync-pull-requests`
///   and creates zero `sync_pull_requests` jobs.
#[tokio::test]
async fn unsigned_or_bad_webhook_creates_no_job_and_viewer_denied_backfill() {
    let h = build_harness().await;
    let payload_bytes = pr_webhook_body("opened", 301, "Spoofed PR", "open", false, None, None);

    // 1. Missing signature header -> 401, no job, no PR row.
    let missing_sig_req = Request::builder()
        .method("POST")
        .uri(format!("/webhooks/github/{}", h.project_id))
        .header("Content-Type", "application/json")
        .header("X-GitHub-Event", "pull_request")
        .header("X-GitHub-Delivery", "deliv-no-sig")
        .body(Body::from(payload_bytes.clone()))
        .unwrap();
    let missing_sig_resp = h.app.clone().oneshot(missing_sig_req).await.unwrap();
    assert_eq!(missing_sig_resp.status(), StatusCode::UNAUTHORIZED);

    // 2. Bad signature -> 401, no job, no PR row.
    let bad_sig_req = Request::builder()
        .method("POST")
        .uri(format!("/webhooks/github/{}", h.project_id))
        .header("Content-Type", "application/json")
        .header("X-GitHub-Event", "pull_request")
        .header("X-GitHub-Delivery", "deliv-bad-sig")
        .header("X-Hub-Signature-256", sign_github(&payload_bytes, "wrong-secret"))
        .body(Body::from(payload_bytes.clone()))
        .unwrap();
    let bad_sig_resp = h.app.clone().oneshot(bad_sig_req).await.unwrap();
    assert_eq!(bad_sig_resp.status(), StatusCode::UNAUTHORIZED);

    let jobs = db::list_project_jobs_of_type(
        &h.pool,
        &h.project_id,
        JobType::AnalyzePullRequest,
        10,
    )
    .await
    .unwrap();
    assert!(
        jobs.is_empty(),
        "rejected webhooks must create zero analyze_pull_request jobs"
    );
    assert!(db::get_git_pull_request(&h.pool, &h.project_id, 301)
        .await
        .unwrap()
        .is_none());

    // 3. Project with NO webhook secret configured -> 401, no job.
    let nosecret_id = Uuid::new_v4().to_string();
    db::create_project(
        &h.pool,
        db::CreateProject {
            id: nosecret_id.clone(),
            slug: format!("nosecret-{}", &nosecret_id[..8]),
            name: "No Secret Repo".to_string(),
            description: None,
            provider: "github".to_string(),
            root_path: "/tmp/nosecret".to_string(),
            remote_owner: Some("demo-org".to_string()),
            remote_repo: Some("nosecret".to_string()),
            remote_branch: Some("main".to_string()),
            access_token: Some("ghp_test".to_string()),
            connected_account_id: None,
            project_group: None,
            index_patterns: None,
            ignore_patterns: None,
        },
    )
    .await
    .unwrap();

    let nosecret_req = Request::builder()
        .method("POST")
        .uri(format!("/webhooks/github/{nosecret_id}"))
        .header("Content-Type", "application/json")
        .header("X-GitHub-Event", "pull_request")
        .header("X-GitHub-Delivery", "deliv-no-secret")
        .header("X-Hub-Signature-256", sign_github(&payload_bytes, "anything"))
        .body(Body::from(payload_bytes))
        .unwrap();
    let nosecret_resp = h.app.clone().oneshot(nosecret_req).await.unwrap();
    assert_eq!(nosecret_resp.status(), StatusCode::UNAUTHORIZED);

    let nosecret_jobs =
        db::list_project_jobs_of_type(&h.pool, &nosecret_id, JobType::AnalyzePullRequest, 10)
            .await
            .unwrap();
    assert!(
        nosecret_jobs.is_empty(),
        "project without webhook secret must create zero analyze_pull_request jobs"
    );

    // 4. Project Viewer gets 403 on POST /projects/:id/sync-pull-requests and creates zero jobs.
    let viewer_id = "viewer-user-pr-test";
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
         VALUES (?, 'github', 'viewer-pr-sub', 'viewer@example.com', 'Viewer', 'member', datetime('now'))",
    )
    .bind(viewer_id)
    .execute(&h.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO project_members (user_id, project_id, role) VALUES (?, ?, 'viewer')",
    )
    .bind(viewer_id)
    .bind(&h.project_id)
    .execute(&h.pool)
    .await
    .unwrap();

    let viewer_scope = serde_json::to_string(&vec![&h.project_id]).unwrap();
    let viewer_token = common::create_test_token(&h.pool, viewer_id, Some(&viewer_scope)).await;

    let viewer_req = Request::builder()
        .method("POST")
        .uri(format!("/projects/{}/sync-pull-requests", h.project_id))
        .header("Authorization", format!("Bearer {viewer_token}"))
        .body(Body::empty())
        .unwrap();
    let viewer_resp = h.app.clone().oneshot(viewer_req).await.unwrap();
    assert_eq!(
        viewer_resp.status(),
        StatusCode::FORBIDDEN,
        "viewer must be denied write access to sync-pull-requests"
    );

    let backfill_jobs =
        db::list_project_jobs_of_type(&h.pool, &h.project_id, JobType::SyncPullRequests, 10)
            .await
            .unwrap();
    assert!(
        backfill_jobs.is_empty(),
        "denied viewer backfill request must create zero sync_pull_requests jobs"
    );
}

fn push_body(branch: &str, author: &str, added: &[&str]) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "ref": format!("refs/heads/{branch}"),
        "repository": {
            "id": 1001,
            "name": "demo-repo",
            "full_name": "demo-org/demo-repo",
            "default_branch": "main"
        },
        "sender": { "id": 1, "login": "octocat" },
        "commits": [{
            "id": "c0ffee",
            "message": "Say why the limit is 500",
            "author": { "name": author, "email": format!("{author}@example.com") },
            "added": added,
            "removed": [],
            "modified": []
        }]
    }))
    .unwrap()
}

/// A push turns its commits into memories as well as its files. Before, only
/// the files were indexed, and a project kept the commits it had on the day it
/// was created.
#[tokio::test]
async fn a_push_queues_one_bounded_commit_sync() {
    let h = build_harness().await;
    let jobs = |job_type| {
        let (pool, project) = (h.pool.clone(), h.project_id.clone());
        async move {
            db::list_project_jobs_of_type(&pool, &project, job_type, 10)
                .await
                .unwrap()
        }
    };

    // Not the tracked branch, or only the server's own metadata commits.
    for (delivery, body) in [
        ("push-other-branch", push_body("feature", "alice", &["a.md"])),
        ("push-own-bot", push_body("main", "fold-meta-bot", &["a.md"])),
    ] {
        let (status, _) = h.send_webhook("push", delivery, body).await;
        assert_eq!(status, StatusCode::OK);
        assert!(jobs(JobType::SyncCommits).await.is_empty(), "{delivery}");
    }

    let body = push_body("main", "alice", &["a.md"]);
    h.send_webhook("push", "push-1", body).await;
    assert_eq!(jobs(JobType::IndexRepo).await.len(), 1);
    // A commit can say something and touch no file that is indexed.
    let body = push_body("main", "alice", &[]);
    h.send_webhook("push", "push-2", body).await;

    let syncs = jobs(JobType::SyncCommits).await;
    assert_eq!(syncs.len(), 1, "the second push joins the waiting sync");
    let payload: Value = serde_json::from_str(syncs[0].payload.as_deref().unwrap()).unwrap();
    assert_eq!(payload["limit"], json!(500), "a long backlog is not started");
    assert_eq!(payload["force"], json!(false), "what is indexed stays as is");
}

/// The sync moves its cursor past every commit it was given, so one it passed
/// over in an outage would never be indexed.
#[tokio::test]
async fn an_embedding_outage_stops_the_commit_sync_and_loses_nothing() {
    let h = build_harness().await;
    let project = db::get_project(&h.pool, &h.project_id).await.unwrap();
    db::create_job(
        &h.pool,
        db::CreateJob::new("commits".to_string(), JobType::SyncCommits)
            .with_project(&h.project_id),
    )
    .await
    .unwrap();
    let commits: Vec<GitHubCommit> = ["Raise the limit", "Say why it is 500"]
        .iter()
        .enumerate()
        .map(|(i, message)| {
            let who = json!({
                "name": "alice", "email": "alice@example.com", "date": "2026-12-01T10:00:00Z"
            });
            serde_json::from_value(json!({
                "sha": format!("{i}234567890"),
                "commit": { "message": message, "author": who, "committer": who }
            }))
            .unwrap()
        })
        .collect();

    // Nothing listens here, so every embedding call fails as an outage does.
    let unreachable = Arc::new(
        EmbeddingService::from_config(&EmbeddingConfig {
            providers: vec![EmbeddingProvider {
                name: "openai".to_string(),
                base_url: "http://127.0.0.1:1".to_string(),
                model: "text-embedding-3-small".to_string(),
                api_key: "test-key".to_string(),
                priority: 1,
                search_priority: None,
            }],
            dimension: 768,
        })
        .unwrap(),
    );
    let memory = MemoryService::new(
        h.pool.clone(),
        h.state.qdrant.clone(),
        unreachable,
        h.state.llm.clone(),
        h.state.fold_storage.clone(),
    );
    let result = CommitIndexerService::new(h.pool.clone(), memory)
        .index_commits(&project, &commits, false, None, "commits")
        .await;
    assert!(
        matches!(result, Err(fold_core::Error::EmbeddingUnavailable(_))),
        "{result:?}"
    );

    let result = CommitIndexerService::new(h.pool.clone(), h.state.memory.clone())
        .index_commits(&project, &commits, false, None, "commits")
        .await
        .unwrap();
    assert_eq!((result.indexed, result.skipped), (2, 0));
}
