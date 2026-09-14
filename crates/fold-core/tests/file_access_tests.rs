//! File Access Integration Tests
//!
//! Tests the file_read REST endpoint and MCP tool, including
//! line slicing, path traversal protection, and binary detection.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

use fold_core::api;
use fold_core::config::{AuthConfig, EmbeddingConfig, LlmConfig};
use fold_core::db::{self, DbPool};
use fold_core::services::{
    AuthService, ContentResolverService, EmbeddingService, EventBroadcaster, FoldStorageService,
    GitHubService, GitLabService, GitLocalService, GitService, GraphService, IndexerService,
    LinkerService, LlmService, MemoryService, MetaStorageService, ProjectService, ProviderRegistry,
    QdrantService,
};
use fold_core::AppState;

// ============================================================================
// Test Setup
// ============================================================================

async fn setup_test_db() -> DbPool {
    let pool = db::init_pool(":memory:")
        .await
        .expect("Failed to create test database");
    db::migrate(&pool).await.expect("Failed to run migrations");
    pool
}

async fn create_test_user(pool: &DbPool) -> String {
    let user_id = "file-test-user";
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at) \
         VALUES (?, 'test', 'test-subject', 'test@test.com', 'Test User', 'admin', datetime('now'))",
    )
    .bind(user_id)
    .execute(pool)
    .await
    .expect("Failed to create test user");
    user_id.to_string()
}

async fn create_test_token(pool: &DbPool, user_id: &str) -> String {
    let token_prefix = "filetpfx";
    let token_secret = "secretpart123456";
    let raw_token = format!("fold_{}_{}", token_prefix, token_secret);

    let mut hasher = Sha256::new();
    hasher.update(raw_token.as_bytes());
    let token_hash = hex::encode(hasher.finalize());

    sqlx::query(
        "INSERT INTO api_tokens (id, user_id, name, token_prefix, token_hash, project_ids, created_at) \
         VALUES ('file-test-token', ?, 'Test Token', ?, ?, '[]', datetime('now'))",
    )
    .bind(user_id)
    .bind(token_prefix)
    .bind(&token_hash)
    .execute(pool)
    .await
    .expect("Failed to create test token");

    raw_token
}

async fn create_project_with_root(pool: &DbPool, root_path: &str) -> String {
    let project = db::create_project(
        pool,
        db::CreateProject {
            id: "file-test-project".to_string(),
            slug: "file-test".to_string(),
            name: "File Test Project".to_string(),
            description: Some("Test project for file access".to_string()),
            provider: "local".to_string(),
            root_path: root_path.to_string(),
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
    .expect("Failed to create test project");

    // Add user as project member
    sqlx::query(
        "INSERT INTO project_members (project_id, user_id, role, created_at) \
         VALUES (?, 'file-test-user', 'member', datetime('now'))",
    )
    .bind(&project.id)
    .execute(pool)
    .await
    .expect("Failed to add project member");

    project.id
}

/// Create a temp directory with test files.
fn create_test_files(dir: &TempDir) {
    let root = dir.path();

    // Text file with numbered lines
    let lines: Vec<String> = (1..=20).map(|i| format!("Line {}", i)).collect();
    std::fs::write(root.join("test.txt"), lines.join("\n")).unwrap();

    // Source file
    std::fs::write(
        root.join("main.rs"),
        "fn main() {\n    println!(\"hello\");\n}\n",
    )
    .unwrap();

    // Binary file (contains null bytes)
    let mut binary = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]; // PNG header
    binary.extend_from_slice(&[0u8; 100]);
    std::fs::write(root.join("image.png"), &binary).unwrap();

    // Nested file
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src").join("lib.rs"), "pub fn hello() {}\n").unwrap();
}

async fn build_test_state(pool: DbPool) -> AppState {
    // new_unchecked: no eager connect. The eager `new` retries with backoff
    // against localhost:6334, so on a runner without Qdrant every test in
    // this target hung ~60s and failed; nothing here exercises vectors.
    let qdrant = Arc::new(
        QdrantService::new_unchecked(&fold_qdrant::QdrantConfig::new(
            "http://localhost:6334",
            "test_",
        ))
        .expect("Failed to configure Qdrant client"),
    );
    let embeddings = Arc::new(
        EmbeddingService::new(
            pool.clone(),
            &EmbeddingConfig {
                providers: vec![],
                dimension: 768,
            },
        )
        .await
        .expect("Failed to create embedding service"),
    );
    let llm = Arc::new(
        LlmService::new(pool.clone(), &LlmConfig { providers: vec![] })
            .await
            .expect("Failed to create LLM service"),
    );
    let github = Arc::new(GitHubService::new());
    let gitlab = Arc::new(GitLabService::new());
    let git_local = Arc::new(GitLocalService::new());
    let meta_storage = Arc::new(MetaStorageService::new(std::path::PathBuf::from(
        "./test_fold",
    )));
    let fold_storage = Arc::new(FoldStorageService::new());
    let content_resolver = Arc::new(ContentResolverService::new(
        pool.clone(),
        meta_storage.clone(),
    ));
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
    let linker = LinkerService::new(
        pool.clone(),
        memory.clone(),
        llm.clone(),
        qdrant.clone(),
        embeddings.clone(),
    );
    let auth = AuthService::new(
        pool.clone(),
        AuthConfig {
            providers: std::collections::HashMap::new(),
            bootstrap_token: None,
            admin_api_key: None,
        },
    );
    let providers = Arc::new(ProviderRegistry::with_defaults());
    let events = Arc::new(EventBroadcaster::new());

    let index_guard = fold_core::services::IndexGuard::new(llm.clone(), embeddings.clone());

    AppState {
        db: pool,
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
        linker: Arc::new(linker),
        auth,
        content_resolver,
        fold_storage,
        events,
        index_guard,
    }
}

/// Build test app and return (router, pool, token, temp_dir).
async fn setup() -> (Router, DbPool, String, TempDir) {
    let pool = setup_test_db().await;
    let user_id = create_test_user(&pool).await;
    let token = create_test_token(&pool, &user_id).await;

    let dir = TempDir::new().expect("Failed to create temp dir");
    create_test_files(&dir);

    let root_path = dir.path().to_str().unwrap();
    create_project_with_root(&pool, root_path).await;

    let state = build_test_state(pool.clone()).await;
    let app = Router::new()
        .merge(api::routes(state.clone()))
        .with_state(state);

    (app, pool, token, dir)
}

fn get_request(uri: &str, token: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header("Authorization", format!("Bearer {}", token))
        .body(Body::empty())
        .unwrap()
}

fn mcp_request(token: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", token))
        .body(Body::from(serde_json::to_string(&body).unwrap()))
        .unwrap()
}

async fn body_string(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("Failed to read body");
    String::from_utf8(bytes.to_vec()).expect("Response is not valid UTF-8")
}

async fn body_json(response: axum::response::Response) -> Value {
    let text = body_string(response).await;
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

// ============================================================================
// REST Endpoint Tests
// ============================================================================

#[tokio::test]
async fn test_read_file_full() {
    let (app, _pool, token, _dir) = setup().await;

    let resp = app
        .oneshot(get_request("/projects/file-test/files/test.txt", &token))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("x-total-lines")
            .unwrap()
            .to_str()
            .unwrap(),
        "20"
    );
    assert!(resp.headers().get("x-file-size").is_some());

    let body = body_string(resp).await;
    assert!(body.contains("Line 1"));
    assert!(body.contains("Line 20"));
}

#[tokio::test]
async fn test_read_file_offset_limit() {
    let (app, _pool, token, _dir) = setup().await;

    let resp = app
        .oneshot(get_request(
            "/projects/file-test/files/test.txt?offset=5&limit=3",
            &token,
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    assert!(body.contains("Line 5"));
    assert!(body.contains("Line 6"));
    assert!(body.contains("Line 7"));
    assert!(!body.contains("Line 4"));
    assert!(!body.contains("Line 8"));
}

#[tokio::test]
async fn test_read_file_head() {
    let (app, _pool, token, _dir) = setup().await;

    let resp = app
        .oneshot(get_request(
            "/projects/file-test/files/test.txt?head=3",
            &token,
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    assert!(body.contains("Line 1"));
    assert!(body.contains("Line 3"));
    assert!(!body.contains("Line 4"));
}

#[tokio::test]
async fn test_read_file_tail() {
    let (app, _pool, token, _dir) = setup().await;

    let resp = app
        .oneshot(get_request(
            "/projects/file-test/files/test.txt?tail=3",
            &token,
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    assert!(body.contains("Line 18"));
    assert!(body.contains("Line 20"));
    assert!(!body.contains("Line 17"));
}

#[tokio::test]
async fn test_read_file_numbered() {
    let (app, _pool, token, _dir) = setup().await;

    let resp = app
        .oneshot(get_request(
            "/projects/file-test/files/test.txt?head=3&numbered=true",
            &token,
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    // Should contain tab-separated line numbers
    assert!(body.contains("\t"));
    assert!(body.contains("1\tLine 1"));
}

#[tokio::test]
async fn test_read_nested_file() {
    let (app, _pool, token, _dir) = setup().await;

    let resp = app
        .oneshot(get_request("/projects/file-test/files/src/lib.rs", &token))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    assert!(body.contains("pub fn hello()"));
}

#[tokio::test]
async fn test_read_file_path_traversal_blocked() {
    let (app, _pool, token, _dir) = setup().await;

    let resp = app
        .oneshot(get_request(
            "/projects/file-test/files/../../etc/passwd",
            &token,
        ))
        .await
        .unwrap();

    // Should be rejected (either 400 or 404, depending on canonicalization)
    assert!(
        resp.status() == StatusCode::BAD_REQUEST || resp.status() == StatusCode::NOT_FOUND,
        "Path traversal should be blocked, got {}",
        resp.status()
    );
}

#[tokio::test]
async fn test_read_file_not_found() {
    let (app, _pool, token, _dir) = setup().await;

    let resp = app
        .oneshot(get_request(
            "/projects/file-test/files/nonexistent.txt",
            &token,
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_read_binary_file() {
    let (app, _pool, token, _dir) = setup().await;

    let resp = app
        .oneshot(get_request("/projects/file-test/files/image.png", &token))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp).await;
    assert_eq!(json["binary"], true);
    assert!(json["file_size"].as_u64().unwrap() > 0);
    assert!(json["content_type"].as_str().unwrap().contains("png"));
}

#[tokio::test]
async fn test_read_file_mutually_exclusive_params() {
    let (app, _pool, token, _dir) = setup().await;

    let resp = app
        .oneshot(get_request(
            "/projects/file-test/files/test.txt?head=3&offset=1",
            &token,
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_read_file_no_auth() {
    let (app, _pool, _token, _dir) = setup().await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/projects/file-test/files/test.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

// ============================================================================
// MCP Tool Tests
// ============================================================================

fn build_tools_call(tool_name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": tool_name,
            "arguments": arguments
        }
    })
}

#[tokio::test]
async fn test_mcp_file_read_success() {
    let (app, _pool, token, _dir) = setup().await;

    let body = build_tools_call(
        "file_read",
        json!({
            "project": "file-test",
            "path": "test.txt"
        }),
    );

    let resp = app.oneshot(mcp_request(&token, body)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let json = body_json(resp).await;
    let result = &json["result"];
    let content_text = result["content"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(content_text).unwrap();

    assert_eq!(parsed["total_lines"], 20);
    assert!(parsed["content"].as_str().unwrap().contains("Line 1"));
    assert!(parsed["content"].as_str().unwrap().contains("Line 20"));
}

#[tokio::test]
async fn test_mcp_file_read_with_line_range() {
    let (app, _pool, token, _dir) = setup().await;

    let body = build_tools_call(
        "file_read",
        json!({
            "project": "file-test",
            "path": "test.txt",
            "offset": 5,
            "limit": 3
        }),
    );

    let resp = app.oneshot(mcp_request(&token, body)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let json = body_json(resp).await;
    let content_text = json["result"]["content"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(content_text).unwrap();

    let content = parsed["content"].as_str().unwrap();
    assert!(content.contains("Line 5"));
    assert!(content.contains("Line 7"));
    assert!(!content.contains("Line 4"));
    assert!(!content.contains("Line 8"));
}

#[tokio::test]
async fn test_mcp_file_read_path_traversal() {
    let (app, _pool, token, _dir) = setup().await;

    let body = build_tools_call(
        "file_read",
        json!({
            "project": "file-test",
            "path": "../../etc/passwd"
        }),
    );

    let resp = app.oneshot(mcp_request(&token, body)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let json = body_json(resp).await;
    let result = &json["result"];
    // MCP wraps errors in is_error: true
    let is_error = result["isError"].as_bool().unwrap_or(false);
    let content_text = result["content"][0]["text"].as_str().unwrap_or("");
    // Either is_error is true OR the content contains an error message
    assert!(
        is_error || content_text.contains("Error"),
        "Path traversal should be blocked via MCP"
    );
}

#[tokio::test]
async fn test_mcp_file_read_numbered() {
    let (app, _pool, token, _dir) = setup().await;

    let body = build_tools_call(
        "file_read",
        json!({
            "project": "file-test",
            "path": "test.txt",
            "head": 3,
            "numbered": true
        }),
    );

    let resp = app.oneshot(mcp_request(&token, body)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let json = body_json(resp).await;
    let content_text = json["result"]["content"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(content_text).unwrap();

    let content = parsed["content"].as_str().unwrap();
    assert!(
        content.contains("\t"),
        "Should contain tab-separated line numbers"
    );
}
