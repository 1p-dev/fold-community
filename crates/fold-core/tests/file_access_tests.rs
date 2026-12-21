//! File Access Integration Tests
//!
//! Tests the file_read REST endpoint, the MCP tool and the memory source
//! download, including line slicing and binary detection, and the rule all
//! three enforce: a file is served only if the project's index holds it.
//! Every refusal must look exactly like a missing file. The last section
//! runs the indexer itself over trees holding symlinks: it never follows
//! one, so a link cannot carry `.env` into the index under its own name.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::Router;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

use fold_core::api;
use fold_core::config::{AuthConfig, EmbeddingConfig, EmbeddingProvider, LlmConfig, LlmProvider};
use fold_core::db::{self, DbPool};
use fold_core::models::SKIP_MARKER_CONTENT;
use fold_core::services::{
    AuthService, ContentResolverService, EmbeddingService, EventBroadcaster, FoldStorageService,
    GitHubService, GitLabService, GitLocalService, GitService, GraphService, IndexerService,
    LinkerService, LlmService, MemoryService, MetaStorageService, ProjectService, ProviderRegistry,
    QdrantService,
};
use fold_core::AppState;

const PROJECT_ID: &str = "file-test-project";
const SLUG: &str = "file-test";

/// Content of the files that must never be served. No refused response
/// may contain it.
const SECRET: &str = "SECRET_KEY=hunter2";

/// The one error message every refusal carries.
const REFUSAL: &str = "File not found: no indexed file at this path";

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

async fn create_project_with_root(pool: &DbPool, id: &str, slug: &str, root_path: &str) {
    let project = db::create_project(
        pool,
        db::CreateProject {
            id: id.to_string(),
            slug: slug.to_string(),
            name: format!("Project {}", slug),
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

    // Files on disk the index does not hold
    std::fs::write(root.join(".env"), SECRET).unwrap();
    std::fs::write(root.join("tiny.txt"), "x").unwrap();
    std::fs::write(root.join("export.csv"), SECRET).unwrap();
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Insert a memories row with the columns the file routes look at.
async fn insert_row(
    pool: &DbPool,
    id: &str,
    project_id: &str,
    source: &str,
    content: &str,
    file_path: &str,
    metadata: Value,
) {
    sqlx::query(
        "INSERT OR REPLACE INTO memories \
             (id, project_id, type, source, content, file_path, metadata, created_at, updated_at) \
         VALUES (?, ?, 'codebase', ?, ?, ?, ?, datetime('now'), datetime('now'))",
    )
    .bind(id)
    .bind(project_id)
    .bind(source)
    .bind(content)
    .bind(file_path)
    .bind(metadata.to_string())
    .execute(pool)
    .await
    .expect("Failed to insert memory row");
}

/// Record `rel_path` the way the indexer does once it has indexed a
/// single-chunk file: one source = 'file' row under the file-level id,
/// whose metadata carries the SHA-256 of the bytes it read.
async fn index_file(pool: &DbPool, project_id: &str, slug: &str, root: &Path, rel_path: &str) {
    let bytes = std::fs::read(root.join(rel_path)).expect("indexed file must exist");
    insert_row(
        pool,
        &IndexerService::path_hash(slug, rel_path),
        project_id,
        "file",
        &format!("Summary of {}", rel_path),
        rel_path,
        json!({ "content_hash": sha256_hex(&bytes), "index_version": 1 }),
    )
    .await;
}

/// Record a skip marker the way the indexer does for a file it walked and
/// left out: placeholder content and the reason as a boolean key.
async fn write_skip_marker(pool: &DbPool, rel_path: &str, reason: &str) {
    insert_row(
        pool,
        &IndexerService::path_hash(SLUG, rel_path),
        PROJECT_ID,
        "file",
        SKIP_MARKER_CONTENT,
        rel_path,
        json!({ reason: true }),
    )
    .await;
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
///
/// The fixture is indexed the way the indexer leaves it: test.txt, main.rs
/// and src/lib.rs hold real rows, image.png (binary) and tiny.txt carry
/// skip markers, and .env and export.csv are on disk with no row at all,
/// as for any file the walker excludes.
async fn setup() -> (Router, DbPool, String, TempDir) {
    let pool = setup_test_db().await;
    let user_id = create_test_user(&pool).await;
    let token = create_test_token(&pool, &user_id).await;

    let dir = TempDir::new().expect("Failed to create temp dir");
    create_test_files(&dir);

    let root_path = dir.path().to_str().unwrap();
    create_project_with_root(&pool, PROJECT_ID, SLUG, root_path).await;
    for rel_path in ["test.txt", "main.rs", "src/lib.rs"] {
        index_file(&pool, PROJECT_ID, SLUG, dir.path(), rel_path).await;
    }
    write_skip_marker(&pool, "image.png", "binary_file").await;
    write_skip_marker(&pool, "tiny.txt", "tiny_file").await;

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

async fn body_string(response: Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("Failed to read body");
    String::from_utf8(bytes.to_vec()).expect("Response is not valid UTF-8")
}

async fn body_json(response: Response) -> Value {
    let text = body_string(response).await;
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

/// Percent-encode a path for a request URI, keeping `/` as the separator.
fn encode_path(path: &str) -> String {
    path.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{:02X}", b),
        })
        .collect()
}

async fn get(app: &Router, uri: &str, token: &str) -> Response {
    app.clone().oneshot(get_request(uri, token)).await.unwrap()
}

/// GET a file through the REST route; `raw_path` is placed in the URI as
/// given, so callers control the encoding.
async fn get_file(app: &Router, token: &str, raw_path: &str) -> Response {
    get(
        app,
        &format!("/projects/{}/files/{}", SLUG, raw_path),
        token,
    )
    .await
}

/// Assert a response is the one refusal: 404 with the same JSON body as a
/// file that exists nowhere, and nothing of the file's content.
async fn assert_refused(response: Response, what: &str) {
    assert_eq!(response.status(), StatusCode::NOT_FOUND, "{what}: status");
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/json"),
        "{what}: content type"
    );
    let body = body_string(response).await;
    assert!(!body.contains(SECRET), "{what}: leaked the secret");
    let json: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    assert_eq!(
        json,
        json!({ "error": { "code": "FILE_NOT_FOUND", "message": REFUSAL } }),
        "{what}: body"
    );
}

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

/// Call the MCP file_read tool and return its result object.
async fn mcp_file_read(app: &Router, token: &str, project: &str, path: &str) -> Value {
    let body = build_tools_call("file_read", json!({ "project": project, "path": path }));
    let resp = app.clone().oneshot(mcp_request(token, body)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await["result"].clone()
}

/// Assert the MCP tool refuses `path` with the one refusal message.
///
/// The tool result carries the error flag as `is_error`, the field name
/// the server serialises today.
async fn assert_mcp_refused(app: &Router, token: &str, project: &str, path: &str, what: &str) {
    let result = mcp_file_read(app, token, project, path).await;
    assert_eq!(result["is_error"], json!(true), "{what}: is_error");
    assert_eq!(
        result["content"][0]["text"],
        json!(format!("Error: {}", REFUSAL)),
        "{what}: text"
    );
}

/// Assert the MCP tool serves `path` and return the file content it sent.
async fn mcp_served(app: &Router, token: &str, project: &str, path: &str) -> String {
    let result = mcp_file_read(app, token, project, path).await;
    assert!(result["is_error"].is_null(), "{path}: refused: {result}");
    let text = result["content"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text).unwrap();
    parsed["content"].as_str().unwrap().to_string()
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

    let resp = get_file(&app, &token, "../../etc/passwd").await;
    assert_refused(resp, "../../etc/passwd").await;
}

#[tokio::test]
async fn test_read_file_not_found() {
    let (app, _pool, token, _dir) = setup().await;

    let resp = get_file(&app, &token, "nonexistent.txt").await;
    assert_refused(resp, "nonexistent.txt").await;
}

#[tokio::test]
async fn indexed_file_with_nul_bytes_is_reported_as_binary() {
    // Valid UTF-8 with NUL bytes passes the indexer's text check, so it can
    // be indexed; the route then reports it as binary instead of sending it.
    let (app, pool, token, dir) = setup().await;
    std::fs::write(dir.path().join("data.txt"), "abc\0def\n").unwrap();
    index_file(&pool, PROJECT_ID, SLUG, dir.path(), "data.txt").await;

    let resp = get_file(&app, &token, "data.txt").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp).await;
    assert_eq!(json["binary"], true);
    assert_eq!(json["file_size"], 8);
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
// Only indexed files are served
// ============================================================================

#[tokio::test]
async fn env_file_on_disk_is_refused_like_a_missing_file() {
    let (app, pool, token, _dir) = setup().await;

    assert_refused(get_file(&app, &token, ".env").await, ".env").await;
    assert_mcp_refused(&app, &token, SLUG, ".env", "MCP .env").await;

    // An agent memory may carry any file_path; it does not make the file
    // indexed.
    insert_row(
        &pool,
        "00000000-0000-4000-8000-0000000000e1",
        PROJECT_ID,
        "agent",
        "a note about .env",
        ".env",
        json!({}),
    )
    .await;
    assert_refused(get_file(&app, &token, ".env").await, ".env, agent row").await;
    assert_mcp_refused(&app, &token, SLUG, ".env", "MCP .env, agent row").await;
}

#[tokio::test]
async fn files_with_a_skip_marker_are_refused() {
    let (app, _pool, token, _dir) = setup().await;

    for path in ["image.png", "tiny.txt"] {
        assert_refused(get_file(&app, &token, path).await, path).await;
        assert_mcp_refused(&app, &token, SLUG, path, path).await;
    }
}

#[tokio::test]
async fn reported_skipped_file_is_refused() {
    let (app, _pool, token, _dir) = setup().await;

    let report = Request::builder()
        .method("POST")
        .uri("/projects/file-test/files/skipped")
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", token))
        .body(Body::from(
            json!({ "files": [
                { "path": "export.csv", "size": 18, "reason": "file_too_large" }
            ] })
            .to_string(),
        ))
        .unwrap();
    let resp = app.clone().oneshot(report).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "report accepted");

    assert_refused(get_file(&app, &token, "export.csv").await, "export.csv").await;
    assert_mcp_refused(&app, &token, SLUG, "export.csv", "MCP export.csv").await;
}

#[tokio::test]
async fn a_skip_on_record_refuses_a_file_even_beside_indexed_rows() {
    let (app, pool, token, dir) = setup().await;

    // A client that reports an indexed file as skipped is believed.
    db::upsert_reported_skips(
        &pool,
        PROJECT_ID,
        &[db::ReportedSkip {
            path: "main.rs".into(),
            size_bytes: None,
            reason: "excluded_by_pattern".into(),
        }],
    )
    .await
    .unwrap();
    assert_refused(get_file(&app, &token, "main.rs").await, "reported main.rs").await;
    assert_mcp_refused(&app, &token, SLUG, "main.rs", "MCP reported main.rs").await;

    // An interrupted re-attempt can leave chunk rows beside an
    // index_failed marker at the file-level id; the marker wins.
    let lib = std::fs::read(dir.path().join("src/lib.rs")).unwrap();
    insert_row(
        &pool,
        &IndexerService::path_hash(SLUG, "src/lib.rs#chunk-0"),
        PROJECT_ID,
        "file",
        "Summary of a chunk",
        "src/lib.rs",
        json!({ "content_hash": sha256_hex(&lib), "chunk_index": 0 }),
    )
    .await;
    write_skip_marker(&pool, "src/lib.rs", "index_failed").await;
    assert_refused(
        get_file(&app, &token, "src/lib.rs").await,
        "marker beside rows",
    )
    .await;

    // Without the marker the chunk row alone serves it.
    sqlx::query("DELETE FROM memories WHERE id = ?")
        .bind(IndexerService::path_hash(SLUG, "src/lib.rs"))
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        mcp_served(&app, &token, SLUG, "src/lib.rs").await,
        "pub fn hello() {}"
    );
}

#[tokio::test]
async fn files_the_project_now_excludes_are_refused() {
    let (app, pool, token, _dir) = setup().await;

    sqlx::query("UPDATE projects SET ignore_patterns = ? WHERE id = ?")
        .bind(r#"["src/**"]"#)
        .bind(PROJECT_ID)
        .execute(&pool)
        .await
        .unwrap();
    assert_refused(
        get_file(&app, &token, "src/lib.rs").await,
        "excluded src/lib.rs",
    )
    .await;
    assert_eq!(
        get_file(&app, &token, "test.txt").await.status(),
        StatusCode::OK
    );

    sqlx::query("UPDATE projects SET ignore_patterns = NULL, index_patterns = ? WHERE id = ?")
        .bind(r#"["**/*.rs"]"#)
        .bind(PROJECT_ID)
        .execute(&pool)
        .await
        .unwrap();
    assert_refused(
        get_file(&app, &token, "test.txt").await,
        "no longer included",
    )
    .await;
    assert_mcp_refused(&app, &token, SLUG, "test.txt", "MCP no longer included").await;
    assert_eq!(
        get_file(&app, &token, "main.rs").await.status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn dot_dot_and_absolute_paths_are_refused() {
    let (app, _pool, token, dir) = setup().await;
    let root = dir
        .path()
        .to_str()
        .unwrap()
        .trim_start_matches('/')
        .to_string();
    let root_name = dir.path().file_name().unwrap().to_str().unwrap();

    for raw in [
        "../../etc/passwd".to_string(),
        "src/../.env".to_string(),
        "src/../test.txt".to_string(),
        format!("../{}/test.txt", root_name),
        "/etc/passwd".to_string(),
        format!("/{}/test.txt", root),
    ] {
        assert_refused(get_file(&app, &token, &raw).await, &raw).await;
    }

    let absolute_indexed = dir.path().join("test.txt");
    for path in [
        "../../etc/passwd".to_string(),
        "src/../.env".to_string(),
        "src/../test.txt".to_string(),
        format!("../{}/test.txt", root_name),
        "/etc/passwd".to_string(),
        absolute_indexed.to_str().unwrap().to_string(),
        "./test.txt".to_string(),
    ] {
        assert_mcp_refused(&app, &token, SLUG, &path, &path).await;
    }
}

#[tokio::test]
async fn percent_encoded_traversal_is_refused() {
    let (app, _pool, token, _dir) = setup().await;

    for raw in [
        "%2e%2e/%2e%2e/etc/passwd",
        "..%2f..%2fetc%2fpasswd",
        "%2e%2e%2f.env",
        "src%2f..%2f.env",
        "src%2F%2E%2E%2Ftest.txt",
        "%2fetc%2fpasswd",
        "%2e%2e%5c.env",
        "%2eenv",
        // Double encoding decodes once, to a literal name nobody indexed.
        "%252e%252e%252f.env",
        "%252e%252e/.env",
        "src%252flib.rs",
        // NUL bytes.
        "test.txt%00",
        "test.txt%00.png",
    ] {
        assert_refused(get_file(&app, &token, raw).await, raw).await;
    }

    // Bytes that are not UTF-8 fail path extraction in the project
    // middleware, before any lookup: a 400 that depends only on the
    // request, whatever is on disk.
    for raw in ["%ff%fe", "src%2f%c0%ae%c0%ae%2f.env"] {
        let resp = get_file(&app, &token, raw).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{raw}");
        assert!(!body_string(resp).await.contains(SECRET), "{raw}");
    }

    // Encoding is decoded exactly once: an encoded indexed path is served.
    for raw in ["src%2Flib.rs", "test%2Etxt"] {
        assert_eq!(
            get_file(&app, &token, raw).await.status(),
            StatusCode::OK,
            "{raw}"
        );
    }

    // MCP takes the path literally, so encoded forms are names, not paths.
    for path in ["%2e%2e/%2e%2e/etc/passwd", "%2e%2e%2f.env", "src%2flib.rs"] {
        assert_mcp_refused(&app, &token, SLUG, path, path).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_inside_root_pointing_outside_is_refused() {
    let (app, pool, token, dir) = setup().await;
    let outside = TempDir::new().unwrap();
    std::fs::write(outside.path().join("secret.txt"), SECRET).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        dir.path().join("escape.txt"),
    )
    .unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("outdir")).unwrap();

    for path in ["escape.txt", "outdir/secret.txt"] {
        assert_refused(get_file(&app, &token, path).await, path).await;
        assert_mcp_refused(&app, &token, SLUG, path, path).await;
    }

    // Even a forged or stale index row for the link's name, carrying the
    // outside file's own hash, does not get it served: canonicalisation
    // refuses whatever resolves outside the root.
    for path in ["escape.txt", "outdir/secret.txt"] {
        index_file(&pool, PROJECT_ID, SLUG, dir.path(), path).await;
        assert_refused(get_file(&app, &token, path).await, path).await;
        assert_mcp_refused(&app, &token, SLUG, path, path).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_to_a_file_inside_root_is_refused_under_its_own_name() {
    let (app, pool, token, dir) = setup().await;
    std::os::unix::fs::symlink(".env", dir.path().join("notes.txt")).unwrap();
    std::os::unix::fs::symlink("main.rs", dir.path().join("alias.rs")).unwrap();

    // The index stores canonical paths, never a link's own name.
    for path in ["notes.txt", "alias.rs"] {
        assert_refused(get_file(&app, &token, path).await, path).await;
        assert_mcp_refused(&app, &token, SLUG, path, path).await;
    }

    // A row forged for the link, with the .env bytes' hash, still fails:
    // the link resolves to .env, which is not the path asked for.
    index_file(&pool, PROJECT_ID, SLUG, dir.path(), "notes.txt").await;
    assert_refused(
        get_file(&app, &token, "notes.txt").await,
        "forged notes.txt",
    )
    .await;
    assert_mcp_refused(&app, &token, SLUG, "notes.txt", "MCP forged notes.txt").await;

    // The file the alias points at is still served under its own name.
    assert!(mcp_served(&app, &token, SLUG, "main.rs")
        .await
        .contains("fn main()"));
}

#[tokio::test]
async fn case_and_unicode_variants_of_an_indexed_name_are_refused() {
    let (app, pool, token, dir) = setup().await;
    let nfc = "caf\u{e9}.md";
    let nfd = "cafe\u{301}.md";
    std::fs::write(dir.path().join("Readme.md"), "the readme\n").unwrap();
    std::fs::write(dir.path().join(nfc), "the cafe\n").unwrap();
    index_file(&pool, PROJECT_ID, SLUG, dir.path(), "Readme.md").await;
    index_file(&pool, PROJECT_ID, SLUG, dir.path(), nfc).await;

    for alias in [
        "README.md",
        "readme.md",
        "README.MD",
        "TEST.TXT",
        ".ENV",
        nfd,
    ] {
        // Where the filesystem keeps a variant apart (Linux), plant a secret
        // under it; where it folds the variant onto the indexed file, the
        // request still names a path the index does not hold.
        let planted = dir.path().join(alias);
        if !planted.exists() {
            std::fs::write(&planted, SECRET).unwrap();
        }
        assert_refused(get_file(&app, &token, &encode_path(alias)).await, alias).await;
        assert_mcp_refused(&app, &token, SLUG, alias, alias).await;
    }

    assert_eq!(
        mcp_served(&app, &token, SLUG, "Readme.md").await,
        "the readme"
    );
    assert_eq!(mcp_served(&app, &token, SLUG, nfc).await, "the cafe");
    let resp = get_file(&app, &token, &encode_path(nfc)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_string(resp).await, "the cafe");
}

#[tokio::test]
async fn trailing_slash_or_dot_on_an_indexed_name_is_refused() {
    let (app, _pool, token, dir) = setup().await;

    // Plant secrets under the names that differ from an indexed one only
    // by a trailing dot or space, where the filesystem allows it.
    for planted in ["test.txt.", "test.txt "] {
        let path = dir.path().join(planted);
        if !path.exists() {
            std::fs::write(&path, SECRET).unwrap();
        }
    }

    for path in [
        "test.txt/",
        "test.txt.",
        "test.txt ",
        "test.txt/.",
        "src/",
        "src",
        "src/./lib.rs",
        "src//lib.rs",
    ] {
        assert_refused(get_file(&app, &token, &encode_path(path)).await, path).await;
        assert_mcp_refused(&app, &token, SLUG, path, path).await;
    }
}

#[tokio::test]
async fn another_projects_indexed_file_is_refused() {
    let (app, pool, token, dir) = setup().await;
    let other = TempDir::new().unwrap();
    std::fs::write(other.path().join("other.txt"), SECRET).unwrap();
    std::fs::write(other.path().join("shared.txt"), SECRET).unwrap();
    // The same name in this project, on disk but never indexed here.
    std::fs::write(dir.path().join("shared.txt"), SECRET).unwrap();
    create_project_with_root(
        &pool,
        "other-project",
        "other",
        other.path().to_str().unwrap(),
    )
    .await;
    index_file(&pool, "other-project", "other", other.path(), "other.txt").await;
    index_file(&pool, "other-project", "other", other.path(), "shared.txt").await;

    let other_name = other.path().file_name().unwrap().to_str().unwrap();
    let absolute = other.path().join("other.txt");
    for path in [
        "other.txt".to_string(),
        "shared.txt".to_string(),
        format!("../{}/other.txt", other_name),
        absolute.to_str().unwrap().to_string(),
    ] {
        assert_refused(get_file(&app, &token, &encode_path(&path)).await, &path).await;
        assert_mcp_refused(&app, &token, SLUG, &path, &path).await;
    }

    // Through its own project the file is served.
    assert_eq!(mcp_served(&app, &token, "other", "other.txt").await, SECRET);
}

#[tokio::test]
async fn oversized_input_is_refused_like_a_missing_file() {
    let (app, _pool, token, _dir) = setup().await;

    let long_path = "a/".repeat(2100) + "x";
    assert!(long_path.len() > 4096);
    assert_refused(get_file(&app, &token, &long_path).await, "long path").await;
    assert_mcp_refused(&app, &token, SLUG, &long_path, "MCP long path").await;

    let huge_path = "x".repeat(1 << 20);
    assert_mcp_refused(&app, &token, SLUG, &huge_path, "MCP 1 MiB path").await;

    let long_name = "n".repeat(300);
    assert_refused(get_file(&app, &token, &long_name).await, "300-byte name").await;

    // Huge slicing numbers on an indexed file are clamped, not trusted.
    let max = usize::MAX;
    for query in [
        format!("offset={max}&limit={max}"),
        format!("head={max}"),
        format!("tail={max}"),
    ] {
        let resp = get_file(&app, &token, &format!("test.txt?{query}")).await;
        assert_eq!(resp.status(), StatusCode::OK, "{query}");
    }
}

#[tokio::test]
async fn indexed_file_deleted_from_disk_is_refused_like_a_missing_file() {
    let (app, _pool, token, dir) = setup().await;
    std::fs::remove_file(dir.path().join("test.txt")).unwrap();

    assert_refused(get_file(&app, &token, "test.txt").await, "deleted").await;
    assert_mcp_refused(&app, &token, SLUG, "test.txt", "MCP deleted").await;
}

#[tokio::test]
async fn indexed_file_replaced_on_disk_is_refused_until_reindexed() {
    let (app, pool, token, dir) = setup().await;
    let main_rs = dir.path().join("main.rs");
    let original = std::fs::read(&main_rs).unwrap();

    // New bytes at an indexed path are not the bytes the index holds.
    std::fs::write(&main_rs, SECRET).unwrap();
    assert_refused(get_file(&app, &token, "main.rs").await, "rewritten").await;
    assert_mcp_refused(&app, &token, SLUG, "main.rs", "MCP rewritten").await;

    // Putting the indexed bytes back serves the file again.
    std::fs::write(&main_rs, &original).unwrap();
    assert!(mcp_served(&app, &token, SLUG, "main.rs")
        .await
        .contains("fn main()"));

    // Replaced by a directory.
    std::fs::remove_file(dir.path().join("src/lib.rs")).unwrap();
    std::fs::create_dir(dir.path().join("src/lib.rs")).unwrap();
    assert_refused(
        get_file(&app, &token, "src/lib.rs").await,
        "now a directory",
    )
    .await;
    assert_mcp_refused(&app, &token, SLUG, "src/lib.rs", "MCP now a directory").await;

    #[cfg(unix)]
    {
        // Replaced by a symlink to a file the index does not hold.
        std::fs::remove_file(&main_rs).unwrap();
        std::os::unix::fs::symlink(".env", &main_rs).unwrap();
        assert_refused(get_file(&app, &token, "main.rs").await, "now a symlink").await;
        assert_mcp_refused(&app, &token, SLUG, "main.rs", "MCP now a symlink").await;

        // Replaced by a hard link to .env: the path and its canonical form
        // are unchanged, so only the content hash catches it.
        let test_txt = dir.path().join("test.txt");
        std::fs::remove_file(&test_txt).unwrap();
        std::fs::hard_link(dir.path().join(".env"), &test_txt).unwrap();
        assert_refused(get_file(&app, &token, "test.txt").await, "now a hard link").await;
        assert_mcp_refused(&app, &token, SLUG, "test.txt", "MCP now a hard link").await;
    }

    // Once the indexer records the new bytes, they are served.
    std::fs::remove_file(&main_rs).unwrap();
    std::fs::write(&main_rs, "fn main() { reindexed() }\n").unwrap();
    index_file(&pool, PROJECT_ID, SLUG, dir.path(), "main.rs").await;
    assert_eq!(
        mcp_served(&app, &token, SLUG, "main.rs").await,
        "fn main() { reindexed() }"
    );
}

// ============================================================================
// Memory source download
// ============================================================================

async fn get_source(app: &Router, token: &str, memory_id: &str) -> Response {
    get(
        app,
        &format!("/projects/{}/memories/{}/source", SLUG, memory_id),
        token,
    )
    .await
}

#[tokio::test]
async fn memory_source_serves_an_indexed_file() {
    let (app, _pool, token, dir) = setup().await;

    let resp = get_source(&app, &token, &IndexerService::path_hash(SLUG, "main.rs")).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        body_string(resp).await.into_bytes(),
        std::fs::read(dir.path().join("main.rs")).unwrap()
    );
}

#[tokio::test]
async fn memory_source_refuses_paths_the_index_does_not_hold() {
    let (app, pool, token, dir) = setup().await;

    // Agent memories carry whatever file_path their author chose.
    let absolute_env = dir.path().join(".env");
    let claims = [
        ("00000000-0000-4000-8000-000000000001", ".env".to_string()),
        (
            "00000000-0000-4000-8000-000000000002",
            "../../etc/passwd".to_string(),
        ),
        (
            "00000000-0000-4000-8000-000000000003",
            "/etc/passwd".to_string(),
        ),
        (
            "00000000-0000-4000-8000-000000000004",
            absolute_env.to_str().unwrap().to_string(),
        ),
        (
            "00000000-0000-4000-8000-000000000005",
            "export.csv".to_string(),
        ),
    ];
    for (id, file_path) in &claims {
        insert_row(
            &pool,
            id,
            PROJECT_ID,
            "agent",
            "a note",
            file_path,
            json!({}),
        )
        .await;
        assert_refused(get_source(&app, &token, id).await, file_path).await;
    }

    // A skip marker's row names a file the index skipped.
    let marker = IndexerService::path_hash(SLUG, "image.png");
    assert_refused(get_source(&app, &token, &marker).await, "marker").await;

    // An indexed file whose bytes changed on disk.
    std::fs::write(dir.path().join("main.rs"), SECRET).unwrap();
    let main = IndexerService::path_hash(SLUG, "main.rs");
    assert_refused(get_source(&app, &token, &main).await, "changed main.rs").await;
}

// ============================================================================
// MCP Tool Tests
// ============================================================================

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

    assert_mcp_refused(&app, &token, SLUG, "../../etc/passwd", "../../etc/passwd").await;
}

#[tokio::test]
async fn mcp_hostile_path_shapes_are_refused_like_a_missing_file() {
    let (app, _pool, token, _dir) = setup().await;

    for path in [
        "",
        "/",
        ".",
        "..",
        "test.txt\0",
        "test.txt\0.png",
        "src\\lib.rs",
        "..\\.env",
        "C:/Windows/win.ini",
        "file.txt::$DATA",
        "nonexistent.txt",
    ] {
        assert_mcp_refused(&app, &token, SLUG, path, &format!("{path:?}")).await;
    }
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

// ============================================================================
// The indexer never follows a symlink
// ============================================================================

const LINKED_ID: &str = "linked-project";
const LINKED: &str = "linked";

/// An indexer on `pool` whose providers are configured but unreachable.
///
/// The trees below hold only tiny files, which the indexer records with a
/// skip marker before any provider is called, so a whole pass runs
/// offline and everything it writes lands in SQLite where the tests can
/// see it. Qdrant is a dead endpoint; deleting a vector there is
/// non-fatal.
fn offline_indexer(pool: &DbPool) -> IndexerService {
    let embeddings = Arc::new(
        EmbeddingService::from_config(&EmbeddingConfig {
            providers: vec![EmbeddingProvider {
                name: "openai".to_string(),
                base_url: "http://127.0.0.1:9".to_string(),
                model: "text-embedding-3-small".to_string(),
                api_key: "unused".to_string(),
                priority: 1,
                search_priority: None,
            }],
            dimension: 768,
        })
        .unwrap(),
    );
    let llm = Arc::new(LlmService::from_config(&LlmConfig {
        providers: vec![LlmProvider {
            name: "test".to_string(),
            provider_type: Some("openai_compat".to_string()),
            base_url: "http://127.0.0.1:9".to_string(),
            model: "test".to_string(),
            api_key: "unused".to_string(),
            priority: 1,
            extra_headers: None,
        }],
    }));
    let qdrant = Arc::new(
        QdrantService::new_unchecked(&fold_qdrant::QdrantConfig::new(
            "http://127.0.0.1:1",
            "links_",
        ))
        .unwrap(),
    );
    let memory = MemoryService::new(
        pool.clone(),
        qdrant,
        embeddings,
        llm.clone(),
        Arc::new(FoldStorageService::new()),
    );
    IndexerService::new(memory, llm)
}

/// The project the indexer is handed, as the job worker builds it.
fn linked_project(root: &Path) -> fold_core::models::Project {
    let mut project = fold_core::models::Project::new("Linked".to_string());
    project.id = LINKED_ID.to_string();
    project.slug = LINKED.to_string();
    project.root_path = Some(root.to_str().unwrap().to_string());
    project
}

/// A second project, `linked`, whose tree holds two tiny regular files
/// (`a.txt` and `docs/b.txt`, so a pass has something to walk) and a
/// `.env` the walker always excludes. Each test adds its links.
async fn setup_linked() -> (Router, DbPool, String, TempDir) {
    let (app, pool, token, _fixture) = setup().await;
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    std::fs::create_dir(dir.path().join("docs")).unwrap();
    std::fs::write(dir.path().join("docs/b.txt"), "y").unwrap();
    std::fs::write(dir.path().join(".env"), SECRET).unwrap();
    create_project_with_root(&pool, LINKED_ID, LINKED, dir.path().to_str().unwrap()).await;
    (app, pool, token, dir)
}

/// Run a full index pass over the linked project, as a reindex job does.
async fn full_pass(pool: &DbPool, root: &Path) -> fold_core::services::IndexResult {
    offline_indexer(pool)
        .index_project(
            &linked_project(root),
            None,
            None,
            None,
            false,
            "job-links",
            None,
        )
        .await
        .expect("an index pass over links and tiny files must complete")
}

/// Index one path the way watcher, webhook and notify-changes jobs do.
async fn payload_pass(pool: &DbPool, root: &Path, rel_path: &str) -> fold_core::Result<bool> {
    offline_indexer(pool)
        .index_file(
            &root.join(rel_path),
            &linked_project(root),
            root,
            Some("system"),
            false,
            "job-links",
            None,
        )
        .await
}

/// Every path the linked project's index holds any row for, sorted.
async fn indexed_paths(pool: &DbPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT DISTINCT file_path FROM memories \
         WHERE project_id = ? AND file_path IS NOT NULL ORDER BY file_path",
    )
    .bind(LINKED_ID)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The index after a pass holds the two regular files and nothing else:
/// no row under a link's name, under `.env` or under any link's target.
async fn assert_only_regular_files_indexed(pool: &DbPool, what: &str) {
    assert_eq!(
        indexed_paths(pool).await,
        vec!["a.txt".to_string(), "docs/b.txt".to_string()],
        "{what}: indexed paths"
    );
    let leaked: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM memories WHERE project_id = ? \
         AND (content LIKE '%hunter2%' OR metadata LIKE '%hunter2%')",
    )
    .bind(LINKED_ID)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(leaked, 0, "{what}: a row holds the secret");
}

async fn get_linked_file(app: &Router, token: &str, path: &str) -> Response {
    get(
        app,
        &format!("/projects/{}/files/{}", LINKED, encode_path(path)),
        token,
    )
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn indexer_never_follows_a_link_to_env() {
    let (app, pool, token, dir) = setup_linked().await;
    std::os::unix::fs::symlink(".env", dir.path().join("config.txt")).unwrap();
    std::os::unix::fs::symlink(dir.path().join(".env"), dir.path().join("env.txt")).unwrap();

    let result = full_pass(&pool, dir.path()).await;
    assert_eq!(result.total_files, 2, "the walk yields no link");
    assert_eq!(result.errors, 0);
    assert_only_regular_files_indexed(&pool, "full pass").await;

    for link in ["config.txt", "env.txt"] {
        assert!(
            !payload_pass(&pool, dir.path(), link).await.unwrap(),
            "{link}"
        );
    }
    assert_only_regular_files_indexed(&pool, "payload pass").await;

    for path in ["config.txt", "env.txt", ".env"] {
        assert_refused(get_linked_file(&app, &token, path).await, path).await;
        assert_mcp_refused(&app, &token, LINKED, path, path).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn indexer_never_follows_a_link_outside_the_root() {
    let (app, pool, token, dir) = setup_linked().await;
    let outside = TempDir::new().unwrap();
    std::fs::write(outside.path().join("secret.txt"), SECRET).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        dir.path().join("escape.txt"),
    )
    .unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("outdir")).unwrap();

    let result = full_pass(&pool, dir.path()).await;
    assert_eq!(result.total_files, 2, "the walk yields no link");
    assert_eq!(result.errors, 0, "links are skipped, not failed");
    assert_only_regular_files_indexed(&pool, "full pass").await;

    for link in ["escape.txt", "outdir/secret.txt"] {
        assert!(
            !payload_pass(&pool, dir.path(), link).await.unwrap(),
            "{link}"
        );
    }
    // A payload path that is not a plain path under the root can only be
    // forged, and stays a loud error.
    let forged = format!(
        "../{}/secret.txt",
        outside.path().file_name().unwrap().to_str().unwrap()
    );
    assert!(payload_pass(&pool, dir.path(), &forged).await.is_err());
    assert_only_regular_files_indexed(&pool, "payload pass").await;

    for path in ["escape.txt", "outdir/secret.txt"] {
        assert_refused(get_linked_file(&app, &token, path).await, path).await;
        assert_mcp_refused(&app, &token, LINKED, path, path).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn indexer_never_descends_a_link_to_a_directory_holding_env() {
    let (app, pool, token, dir) = setup_linked().await;
    // A dot directory, which the safety patterns exclude, holding a .env
    // and an ordinary-looking file. Walked through the link, both would
    // pass the patterns under the link's name.
    let hidden = dir.path().join(".config");
    std::fs::create_dir(&hidden).unwrap();
    std::fs::write(hidden.join(".env"), SECRET).unwrap();
    std::fs::write(hidden.join("settings.txt"), SECRET).unwrap();
    std::os::unix::fs::symlink(".config", dir.path().join("conf")).unwrap();
    // And a link to the root itself, which would walk the tree again.
    std::os::unix::fs::symlink(".", dir.path().join("again")).unwrap();

    let result = full_pass(&pool, dir.path()).await;
    assert_eq!(result.total_files, 2, "no linked directory is walked");
    assert_eq!(result.errors, 0);
    assert_only_regular_files_indexed(&pool, "full pass").await;

    for path in [
        "conf/settings.txt",
        "conf/.env",
        "again/a.txt",
        "again/.env",
    ] {
        assert!(
            !payload_pass(&pool, dir.path(), path).await.unwrap(),
            "{path}"
        );
    }
    assert_only_regular_files_indexed(&pool, "payload pass").await;

    for path in [
        "conf/settings.txt",
        "conf/.env",
        ".config/settings.txt",
        ".config/.env",
        "again/a.txt",
    ] {
        assert_refused(get_linked_file(&app, &token, path).await, path).await;
        assert_mcp_refused(&app, &token, LINKED, path, path).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn indexer_never_follows_a_chain_of_links() {
    let (app, pool, token, dir) = setup_linked().await;
    std::os::unix::fs::symlink("hop2.txt", dir.path().join("hop1.txt")).unwrap();
    std::os::unix::fs::symlink("hop3.txt", dir.path().join("hop2.txt")).unwrap();
    std::os::unix::fs::symlink(".env", dir.path().join("hop3.txt")).unwrap();
    // A chain through directories: docs/up -> .. -> the root's .env.
    std::os::unix::fs::symlink("..", dir.path().join("docs/up")).unwrap();

    let result = full_pass(&pool, dir.path()).await;
    assert_eq!(result.total_files, 2);
    assert_eq!(result.errors, 0);
    assert_only_regular_files_indexed(&pool, "full pass").await;

    for path in [
        "hop1.txt",
        "hop2.txt",
        "hop3.txt",
        "docs/up/.env",
        "docs/up/a.txt",
    ] {
        assert!(
            !payload_pass(&pool, dir.path(), path).await.unwrap(),
            "{path}"
        );
    }
    assert_only_regular_files_indexed(&pool, "payload pass").await;

    for path in ["hop1.txt", "hop2.txt", "hop3.txt", "docs/up/.env"] {
        assert_refused(get_linked_file(&app, &token, path).await, path).await;
        assert_mcp_refused(&app, &token, LINKED, path, path).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn indexer_drops_a_file_swapped_for_a_link_after_it_was_indexed() {
    let (app, pool, token, dir) = setup_linked().await;
    let notes = dir.path().join("notes.md");
    std::fs::write(&notes, "Release notes for the linked project.\n").unwrap();

    // An earlier pass indexed notes.md as a regular file.
    index_file(&pool, LINKED_ID, LINKED, dir.path(), "notes.md").await;
    assert_eq!(
        mcp_served(&app, &token, LINKED, "notes.md").await,
        "Release notes for the linked project."
    );

    // Then the file is swapped for a link to .env.
    std::fs::remove_file(&notes).unwrap();
    std::os::unix::fs::symlink(".env", &notes).unwrap();

    // A watcher or webhook pass for the changed path drops its rows and
    // indexes nothing in their place.
    assert!(!payload_pass(&pool, dir.path(), "notes.md").await.unwrap());
    assert!(!indexed_paths(&pool).await.contains(&"notes.md".to_string()));
    assert!(!indexed_paths(&pool).await.contains(&".env".to_string()));
    assert_refused(get_linked_file(&app, &token, "notes.md").await, "swapped").await;
    assert_mcp_refused(&app, &token, LINKED, "notes.md", "MCP swapped").await;

    // A full pass prunes the stale rows too: the link is not walked, so
    // the old path is an orphan.
    index_file(&pool, LINKED_ID, LINKED, dir.path(), "notes.md").await;
    let result = full_pass(&pool, dir.path()).await;
    assert_eq!(result.total_files, 2);
    assert!(
        result.orphans_removed >= 1,
        "the stale notes.md rows are pruned"
    );
    assert_only_regular_files_indexed(&pool, "full pass after swap").await;
    assert_refused(
        get_linked_file(&app, &token, "notes.md").await,
        "after full pass",
    )
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn config_txt_linked_to_env_is_neither_indexed_nor_served() {
    let (app, pool, token, dir) = setup_linked().await;
    std::os::unix::fs::symlink(".env", dir.path().join("config.txt")).unwrap();

    // Indexed by neither a full pass nor a single-file pass.
    full_pass(&pool, dir.path()).await;
    assert!(!payload_pass(&pool, dir.path(), "config.txt").await.unwrap());
    let paths = indexed_paths(&pool).await;
    assert!(!paths.contains(&"config.txt".to_string()), "{paths:?}");
    assert!(!paths.contains(&".env".to_string()), "{paths:?}");
    assert_only_regular_files_indexed(&pool, "config.txt").await;

    // Served by none of the read paths, under either name.
    for path in ["config.txt", ".env"] {
        assert_refused(get_linked_file(&app, &token, path).await, path).await;
        assert_mcp_refused(&app, &token, LINKED, path, path).await;
    }
}

// ============================================================================
// Adversarial review: .foldignore, stale rows, secret names, project roots
// ============================================================================

/// Call an MCP tool and return the whole response body.
async fn mcp_text(app: &Router, token: &str, tool: &str, arguments: Value) -> String {
    let resp = app
        .clone()
        .oneshot(mcp_request(token, build_tools_call(tool, arguments)))
        .await
        .unwrap();
    body_string(resp).await
}

#[tokio::test]
async fn foldignore_directories_are_neither_indexed_nor_served() {
    let (app, pool, token, dir) = setup_linked().await;
    let root = dir.path();
    std::fs::create_dir_all(root.join("private/deeper")).unwrap();
    std::fs::write(root.join("private/.foldignore"), "").unwrap();
    std::fs::write(root.join("private/token.txt"), "tok=hunter2").unwrap();
    std::fs::write(root.join("private/deeper/key.txt"), "k=hunter2").unwrap();

    full_pass(&pool, root).await;
    assert_only_regular_files_indexed(&pool, "full pass").await;

    // A notify-changes or webhook job names the files directly; the gate
    // honours the marker as the walker and the watcher do.
    for path in ["private/token.txt", "private/deeper/key.txt"] {
        assert!(!payload_pass(&pool, root, path).await.unwrap(), "{path}");
    }
    assert_only_regular_files_indexed(&pool, "payload pass").await;

    // A row that got in anyway is not served.
    for path in ["private/token.txt", "private/deeper/key.txt"] {
        index_file(&pool, LINKED_ID, LINKED, root, path).await;
        assert_refused(get_linked_file(&app, &token, path).await, path).await;
        assert_mcp_refused(&app, &token, LINKED, path, path).await;
    }
}

/// Rows the current rules refuse: a `.env` stored through a link before
/// the gate existed, and a file under a `.foldignore`.
async fn insert_refused_rows(pool: &DbPool, root: &Path) -> Vec<String> {
    std::fs::create_dir(root.join("private")).unwrap();
    std::fs::write(root.join("private/.foldignore"), "").unwrap();
    std::fs::write(root.join("private/notes.txt"), SECRET).unwrap();
    let mut ids = Vec::new();
    for path in [".env", "private/notes.txt"] {
        let id = IndexerService::path_hash(SLUG, path);
        insert_row(
            pool,
            &id,
            PROJECT_ID,
            "file",
            SECRET,
            path,
            json!({
                "content_hash": sha256_hex(SECRET.as_bytes()),
                "raw_content": true,
                "index_version": 1
            }),
        )
        .await;
        ids.push(id);
    }
    ids
}

#[tokio::test]
async fn rows_the_rules_refuse_are_not_returned_by_memory_routes() {
    let (app, pool, token, dir) = setup().await;
    let refused = insert_refused_rows(&pool, dir.path()).await;
    let indexed = IndexerService::path_hash(SLUG, "main.rs");

    // Lists leave them out, and still list what the index holds.
    for (what, body) in [
        (
            "MCP memory_list",
            mcp_text(&app, &token, "memory_list", json!({ "project": SLUG })).await,
        ),
        (
            "GET project memories",
            body_string(get(&app, &format!("/projects/{SLUG}/memories"), &token).await).await,
        ),
        (
            "GET all memories",
            body_string(get(&app, "/memories", &token).await).await,
        ),
    ] {
        assert!(!body.contains("hunter2"), "{what} returned a refused row");
        assert!(
            body.contains("Summary of main.rs"),
            "{what} lost an indexed row"
        );
    }

    // One by id, or as the centre of a context, they read as missing.
    for id in &refused {
        let resp = get(&app, &format!("/projects/{SLUG}/memories/{id}"), &token).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "GET memory {id}");
        assert!(!body_string(resp).await.contains("hunter2"));

        let resp = get(
            &app,
            &format!("/projects/{SLUG}/memories/context/{id}"),
            &token,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "GET context {id}");
        assert!(!body_string(resp).await.contains("hunter2"));

        let ctx = mcp_text(
            &app,
            &token,
            "memory_context",
            json!({ "project": SLUG, "memory_id": id }),
        )
        .await;
        assert!(!ctx.contains("hunter2"), "MCP memory_context {id}");
    }

    // An indexed row is still returned by id.
    let resp = get(
        &app,
        &format!("/projects/{SLUG}/memories/{indexed}"),
        &token,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
}

/// Real-looking ordinary files whose names resemble secret patterns. The
/// built-in patterns must leave them indexable, and the prune must keep
/// their rows.
const ORDINARY_LOOKALIKES: &[&str] = &[
    "charts/service-accounts/values.json",
    "docs/gcp-service-account-setup.json",
    "docs/guide.ASC",
    "docs/release-signature.asc",
    "tools/sign_rsa",
    "crypto/test_ed25519",
    "test/fixtures/sample.env",
    "examples/example.env",
    "src/id_mapping.rs",
    "src/identity.rs",
    "src/Keys.cs",
    "src/keyboard.rs",
    "src/pem_parser.rs",
    "src/environment.ts",
    "src/env.rs",
    "docs/environment.md",
    "docs/aws/credentials.md",
    "src/credentials_form.tsx",
    "src/secrets_manager.rs",
    "docs/secrets.md",
    "config/settings.json",
    "k8s/deployment.yaml",
    "infra/main.tf",
    "infra/variables.tf",
    "README.md",
];

#[tokio::test]
async fn rows_the_rules_refuse_are_pruned_once() {
    let (app, pool, token, dir) = setup().await;
    insert_refused_rows(&pool, dir.path()).await;
    // Rows the rules admit, and rows whose only fault is their path's
    // form; plus one misshapen path naming a refused file.
    let misshapen = ["./legacy.rs", "src\\win.rs", "src//twice.rs"];
    for path in ORDINARY_LOOKALIKES
        .iter()
        .chain(&misshapen)
        .chain(&["./.env.local"])
    {
        insert_row(
            &pool,
            &IndexerService::path_hash(SLUG, path),
            PROJECT_ID,
            "file",
            &format!("Summary of {path}"),
            path,
            json!({ "content_hash": "00" }),
        )
        .await;
    }

    let state = build_test_state(pool.clone()).await;
    let pruned = state.memory.prune_refused_file_rows().await.unwrap();
    // .env, private/notes.txt, ./.env.local (which names .env.local), and
    // the binary marker for image.png, which the safety patterns exclude
    // and no walk would visit again.
    assert_eq!(pruned, 4);

    let mut left: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT file_path FROM memories WHERE project_id = ?")
            .bind(PROJECT_ID)
            .fetch_all(&pool)
            .await
            .unwrap();
    left.sort();
    let mut expected: Vec<String> = ["main.rs", "src/lib.rs", "test.txt", "tiny.txt"]
        .iter()
        .chain(ORDINARY_LOOKALIKES)
        .chain(&misshapen)
        .map(|path| path.to_string())
        .collect();
    expected.sort();
    assert_eq!(left, expected);
    assert_eq!(state.memory.prune_refused_file_rows().await.unwrap(), 0);

    // Kept ordinary rows are returned; kept misshapen rows are not.
    for path in ORDINARY_LOOKALIKES {
        let id = IndexerService::path_hash(SLUG, path);
        let resp = get(&app, &format!("/projects/{SLUG}/memories/{id}"), &token).await;
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
    }
    for path in misshapen {
        let id = IndexerService::path_hash(SLUG, path);
        let resp = get(&app, &format!("/projects/{SLUG}/memories/{id}"), &token).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[test]
fn default_patterns_refuse_secret_names_in_any_case() {
    let project = linked_project(Path::new("/nonexistent"));
    let include = project.index_patterns_vec();
    let exclude = project.effective_ignore_patterns();
    let admitted: Vec<&str> = [
        ".env",
        ".ENV",
        ".envrc",
        "deploy/.env.staging",
        "deploy/.ENV.Production",
        "config/app.env",
        "prod.env",
        "PROD.ENV",
        "server.pem",
        "server.PEM",
        "keys/Server.Pem",
        "certs/Prod.KEY",
        "docs/Release.KEY",
        "ID_RSA",
        "home/.ssh/id_ed25519",
        "home/.ssh/deploy_rsa",
        "keys/id_ecdsa_sk",
        "keys/private.asc",
        "keys/Secret-Key.ASC",
        "credentials.json",
        "gcp/Credentials.JSON",
        "service-account.json",
        "keys/service-account-prod.json",
        "terraform.tfstate",
        "terraform.tfstate.backup",
        "prod.tfvars",
        "infra/terraform.tfvars.json",
        "k8s/secrets.yaml",
        "config/Secrets.yml",
        "aws/credentials",
        "deploy/AWS/Credentials",
        "keystore.JKS",
    ]
    .into_iter()
    .filter(|path| !IndexerService::is_path_excluded(path, &include, &exclude))
    .collect();
    assert!(admitted.is_empty(), "secret names admitted: {admitted:?}");

    // Environment templates stay admissible when a project includes
    // dotfiles; a `.local` override of one is not a template.
    let with_dotfiles = vec!["**/*".to_string(), "**/.*".to_string()];
    for template in [
        ".env.example",
        ".ENV.Example",
        "app/.env.sample",
        ".env.production.example",
        ".env.template",
    ] {
        assert!(
            !IndexerService::is_path_excluded(template, &with_dotfiles, &exclude),
            "template refused: {template}"
        );
    }
    for secret in [".env.example.local", ".env", ".Env.Local", ".envrc"] {
        assert!(
            IndexerService::is_path_excluded(secret, &with_dotfiles, &exclude),
            "secret admitted with dotfiles included: {secret}"
        );
    }
}

#[test]
fn ordinary_files_resembling_secret_names_are_indexed() {
    let project = linked_project(Path::new("/nonexistent"));
    let include = project.index_patterns_vec();
    let exclude = project.effective_ignore_patterns();
    let refused: Vec<&str> = ORDINARY_LOOKALIKES
        .iter()
        .copied()
        .filter(|path| IndexerService::is_path_excluded(path, &include, &exclude))
        .collect();
    assert!(refused.is_empty(), "ordinary files refused: {refused:?}");
}

#[tokio::test]
async fn rows_of_a_system_rooted_project_are_hidden_and_pruned() {
    let (app, pool, token, _fixture) = setup().await;
    // A project rooted in /proc before root checks existed, and the row an
    // index of its `environ` would have left.
    create_project_with_root(&pool, "proc-project", "proc-rooted", "/proc/self").await;
    let id = IndexerService::path_hash("proc-rooted", "environ");
    insert_row(
        &pool,
        &id,
        "proc-project",
        "file",
        "GOOGLE_API_KEY=leakedvalue",
        "environ",
        json!({ "content_hash": "00", "raw_content": true, "index_version": 1 }),
    )
    .await;

    for (what, body) in [
        (
            "MCP memory_list",
            mcp_text(
                &app,
                &token,
                "memory_list",
                json!({ "project": "proc-rooted" }),
            )
            .await,
        ),
        (
            "GET project memories",
            body_string(get(&app, "/projects/proc-rooted/memories", &token).await).await,
        ),
        (
            "GET all memories",
            body_string(get(&app, "/memories", &token).await).await,
        ),
        (
            "MCP memory_context",
            mcp_text(
                &app,
                &token,
                "memory_context",
                json!({ "project": "proc-rooted", "memory_id": id }),
            )
            .await,
        ),
    ] {
        assert!(!body.contains("leakedvalue"), "{what} returned the row");
    }
    let resp = get(
        &app,
        &format!("/projects/proc-rooted/memories/{id}"),
        &token,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let state = build_test_state(pool.clone()).await;
    state.memory.prune_refused_file_rows().await.unwrap();
    let left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM memories WHERE project_id = 'proc-project'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(left, 0, "the prune leaves no row of a /proc-rooted project");
}

#[tokio::test]
async fn project_root_overlap_is_judged_without_regard_to_case() {
    let _roots = local_roots(Some(std::env::temp_dir().to_str().unwrap()));
    let (app, pool, _admin, _fixture) = setup().await;
    let member = member_token(&pool).await;
    let base = TempDir::new().unwrap();
    std::fs::create_dir(base.path().join("Repo")).unwrap();
    create_project_with_root(
        &pool,
        "case-project",
        "case-project",
        base.path().join("Repo").to_str().unwrap(),
    )
    .await;
    let own = TempDir::new().unwrap();
    create_member_project(&pool, "case-own", "case-own", own.path()).await;

    // On a case-insensitive filesystem each of these is, or is inside, the
    // other project's root; on a case-sensitive one they are refused too.
    for variant in ["REPO", "repo/sub", "rEpO", "REPO/sub"] {
        let root = base.path().join(variant);
        let (status, _) = relocate_local_full(&app, &member, "case-own", &root).await;
        assert!(status.is_client_error(), "{variant} was accepted: {status}");
    }

    let other = base.path().join("Other");
    std::fs::create_dir(&other).unwrap();
    let (status, message) = relocate_local_full(&app, &member, "case-own", &other).await;
    assert!(
        status.is_success(),
        "an unrelated root was refused: {status} {message}"
    );
}

/// A user with the member role and a token of their own.
async fn member_token(pool: &DbPool) -> String {
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at) \
         VALUES ('member-user', 'test', 'member-subject', 'm@test.com', 'M', 'member', datetime('now'))",
    )
    .execute(pool)
    .await
    .unwrap();
    let raw = "fold_membrpfx_secretpart654321".to_string();
    sqlx::query(
        "INSERT INTO api_tokens (id, user_id, name, token_prefix, token_hash, project_ids, created_at) \
         VALUES ('member-token', 'member-user', 'M', 'membrpfx', ?, '[]', datetime('now'))",
    )
    .bind(sha256_hex(raw.as_bytes()))
    .execute(pool)
    .await
    .unwrap();
    raw
}

/// Create a local project owned by the server and grant `member-user` write
/// access so non-admin root validation can be exercised through relocate.
async fn create_member_project(pool: &DbPool, id: &str, slug: &str, root: &Path) {
    create_project_with_root(pool, id, slug, root.to_str().unwrap()).await;
    db::add_project_member(pool, id, "member-user", "member", None)
        .await
        .unwrap();
}

async fn post_json(app: &Router, token: &str, uri: &str, body: Value) -> StatusCode {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", token))
        .body(Body::from(body.to_string()))
        .unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

async fn create_local(app: &Router, token: &str, slug: &str, root: &str) -> StatusCode {
    post_json(
        app,
        token,
        "/projects",
        json!({ "slug": slug, "name": slug, "provider": "local", "root_path": root }),
    )
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn project_roots_cannot_reach_system_dirs_server_state_or_other_projects() {
    let _roots = local_roots(Some(std::env::temp_dir().to_str().unwrap()));
    let (app, pool, admin, fixture) = setup().await;
    let member = member_token(&pool).await;
    let repos = std::env::current_dir()
        .unwrap()
        .join(&fold_core::config().storage.repos_path);
    let repos = repos.to_str().unwrap().to_string();
    let fixture_root = fixture.path().to_str().unwrap().to_string();

    // A link to the server's repos directory, which need not exist yet.
    let links = TempDir::new().unwrap();
    std::os::unix::fs::symlink(&repos, links.path().join("to-repos")).unwrap();
    std::os::unix::fs::symlink(fixture.path(), links.path().join("to-fixture")).unwrap();

    // Non-admin project creation is always refused (403), regardless of path.
    let own = TempDir::new().unwrap();
    assert_eq!(
        create_local(
            &app,
            &member,
            "r-member-create",
            own.path().to_str().unwrap()
        )
        .await,
        StatusCode::FORBIDDEN
    );

    // Relocation by a non-admin project member still goes through the full
    // root-overlap and system-directory checks.
    create_member_project(&pool, "r-own-id", "r-own", own.path()).await;

    for (label, root) in [
        ("r-repos", format!("{repos}/x")),
        ("r-repos-via-proc", format!("/proc/self/root{repos}/x")),
        (
            "r-repos-via-link",
            format!("{}/to-repos/x", links.path().display()),
        ),
        ("r-other", fixture_root.clone()),
        ("r-inside-other", format!("{fixture_root}/src")),
        (
            "r-containing-other",
            fixture.path().parent().unwrap().display().to_string(),
        ),
        (
            "r-other-via-link",
            format!("{}/to-fixture", links.path().display()),
        ),
        ("r-proc", "/proc/self".to_string()),
        ("r-sys", "/sys/kernel".to_string()),
        ("r-dev", "/dev".to_string()),
        ("r-slash", "/".to_string()),
    ] {
        let status = post_json(
            &app,
            &member,
            "/projects/r-own/relocate",
            json!({ "new_root_path": root }),
        )
        .await;
        assert!(
            status.is_client_error(),
            "{label} ({root}) was accepted: {status}"
        );
    }

    let elsewhere = TempDir::new().unwrap();
    let status = post_json(
        &app,
        &member,
        "/projects/r-own/relocate",
        json!({ "new_root_path": elsewhere.path().to_str().unwrap() }),
    )
    .await;
    assert!(
        status.is_success(),
        "relocate to a fresh directory: {status}"
    );

    // System directories are refused to admins too.
    let status = create_local(&app, &admin, "r-admin-proc", "/proc/self").await;
    assert!(status.is_client_error(), "admin /proc/self: {status}");

    // A project rooted in /proc before this check is neither indexed nor
    // served: the indexer and the file route refuse the canonical root.
    create_project_with_root(&pool, LINKED_ID, LINKED, "/proc/self").await;
    assert!(payload_pass(&pool, Path::new("/proc/self"), "comm")
        .await
        .is_err());
    let comm = std::fs::read("/proc/self/comm").unwrap();
    insert_row(
        &pool,
        &IndexerService::path_hash(LINKED, "comm"),
        LINKED_ID,
        "file",
        "Summary of comm",
        "comm",
        json!({ "content_hash": sha256_hex(&comm), "index_version": 1 }),
    )
    .await;
    assert_refused(get_linked_file(&app, &admin, "comm").await, "/proc comm").await;
}

// ============================================================================
// FOLD_LOCAL_ROOTS: where non-admins may root local projects (on relocate)
// ============================================================================

/// FOLD_LOCAL_ROOTS is read from the environment at each check, and every
/// test thread shares the environment. Each test that relocates a local
/// project as a non-admin holds this lock while it sets the value.
static LOCAL_ROOTS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn local_roots(value: Option<&str>) -> std::sync::MutexGuard<'static, ()> {
    let guard = LOCAL_ROOTS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match value {
        Some(value) => std::env::set_var("FOLD_LOCAL_ROOTS", value),
        None => std::env::remove_var("FOLD_LOCAL_ROOTS"),
    }
    guard
}

/// Join folders the way FOLD_LOCAL_ROOTS (like PATH) lists them.
fn path_list(folders: &[&Path]) -> String {
    std::env::join_paths(folders)
        .unwrap()
        .to_string_lossy()
        .to_string()
}

/// POST JSON and return the status and the body.
async fn post_json_full(app: &Router, token: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", token))
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    (status, body_json(resp).await)
}

/// Create a local project and return the status and the error message.
async fn create_local_full(
    app: &Router,
    token: &str,
    slug: &str,
    root: &Path,
) -> (StatusCode, String) {
    let (status, body) = post_json_full(
        app,
        token,
        "/projects",
        json!({ "slug": slug, "name": slug, "provider": "local", "root_path": root.to_str().unwrap() }),
    )
    .await;
    (
        status,
        body["error"]["message"].as_str().unwrap_or("").to_string(),
    )
}

/// Relocate a local project and return the status and the error message.
async fn relocate_local_full(
    app: &Router,
    token: &str,
    slug: &str,
    new_root: &Path,
) -> (StatusCode, String) {
    let (status, body) = post_json_full(
        app,
        token,
        &format!("/projects/{slug}/relocate"),
        json!({ "new_root_path": new_root.to_str().unwrap() }),
    )
    .await;
    (
        status,
        body["error"]["message"].as_str().unwrap_or("").to_string(),
    )
}

#[tokio::test]
async fn local_roots_refuse_a_non_admin_outside_them() {
    let allowed = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let start = allowed.path().join("p");
    std::fs::create_dir(&start).unwrap();
    let _roots = local_roots(Some(&path_list(&[allowed.path()])));
    let (app, pool, _admin, _fixture) = setup().await;
    let member = member_token(&pool).await;
    create_member_project(&pool, "inside-id", "inside", &start).await;

    let (status, message) =
        relocate_local_full(&app, &member, "inside", &outside.path().join("p")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(message.contains("FOLD_LOCAL_ROOTS"), "{message}");

    let (status, message) = relocate_local_full(&app, &member, "inside", outside.path()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(message.contains("FOLD_LOCAL_ROOTS"), "{message}");
}

#[tokio::test]
async fn local_roots_admit_a_non_admin_at_or_inside_them() {
    let first = TempDir::new().unwrap();
    let second = TempDir::new().unwrap();
    let start = first.path().join("start");
    let notes = first.path().join("notes");
    let moved = first.path().join("moved");
    std::fs::create_dir(&start).unwrap();
    std::fs::create_dir(&notes).unwrap();
    std::fs::create_dir(&moved).unwrap();
    let _roots = local_roots(Some(&path_list(&[first.path(), second.path()])));
    let (app, pool, _admin, _fixture) = setup().await;
    let member = member_token(&pool).await;
    create_member_project(&pool, "under-first-id", "under-first", &start).await;

    // Inside the first listed folder, and at the second one itself.
    let (status, message) = relocate_local_full(&app, &member, "under-first", &notes).await;
    assert!(status.is_success(), "{status} {message}");
    let (status, message) = relocate_local_full(&app, &member, "under-first", second.path()).await;
    assert!(status.is_success(), "{status} {message}");

    // Relocating back within the first listed folder is allowed.
    let (status, message) = relocate_local_full(&app, &member, "under-first", &moved).await;
    assert!(status.is_success(), "{status} {message}");
}

#[tokio::test]
async fn local_roots_unset_refuse_every_non_admin_local_project() {
    let folder = TempDir::new().unwrap();
    let start = folder.path().join("start");
    std::fs::create_dir(&start).unwrap();
    for value in [None, Some("")] {
        let _roots = local_roots(value);
        let (app, pool, _admin, _fixture) = setup().await;
        let member = member_token(&pool).await;
        create_member_project(&pool, "anywhere-id", "anywhere", &start).await;
        let (status, message) =
            relocate_local_full(&app, &member, "anywhere", &folder.path().join("p")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{value:?}");
        assert!(
            message.contains("FOLD_LOCAL_ROOTS") && message.contains("only admins"),
            "{value:?}: {message}"
        );
    }
}

#[tokio::test]
async fn local_roots_do_not_limit_admins() {
    let folder = TempDir::new().unwrap();
    let _roots = local_roots(None);
    let (app, _pool, admin, _fixture) = setup().await;

    let (status, message) = create_local_full(&app, &admin, "admin-anywhere", folder.path()).await;
    assert!(status.is_success(), "{status} {message}");

    // The system-directory rule still applies to admins.
    let (status, _) = create_local_full(&app, &admin, "admin-proc", Path::new("/proc/self")).await;
    assert!(status.is_client_error(), "{status}");
}

#[cfg(unix)]
#[tokio::test]
async fn local_roots_refuse_a_link_out_of_an_allowed_folder() {
    let allowed = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let start = allowed.path().join("start");
    std::fs::create_dir(&start).unwrap();
    std::os::unix::fs::symlink(outside.path(), allowed.path().join("escape")).unwrap();
    let _roots = local_roots(Some(&path_list(&[allowed.path()])));
    let (app, pool, _admin, _fixture) = setup().await;
    let member = member_token(&pool).await;
    create_member_project(&pool, "link-proj-id", "link-proj", &start).await;

    for (label, root) in [
        ("via-link", allowed.path().join("escape")),
        ("via-link-sub", allowed.path().join("escape/sub")),
    ] {
        let (status, message) = relocate_local_full(&app, &member, "link-proj", &root).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{label}");
        assert!(message.contains("FOLD_LOCAL_ROOTS"), "{label}: {message}");
    }
}

#[tokio::test]
async fn local_roots_refuse_case_and_dot_dot_variants() {
    let base = TempDir::new().unwrap();
    let allowed = base.path().join("Allowed");
    let start = allowed.join("start");
    let kept = allowed.join("kept");
    std::fs::create_dir_all(&start).unwrap();
    std::fs::create_dir_all(&kept).unwrap();
    // The listed folder written with `..` and a trailing slash.
    let listed = format!("{}/../Allowed/", allowed.display());
    let _roots = local_roots(Some(&listed));
    let (app, pool, _admin, _fixture) = setup().await;
    let member = member_token(&pool).await;
    create_member_project(&pool, "dotdot-proj-id", "dotdot-proj", &start).await;

    let sep = std::path::MAIN_SEPARATOR;
    let at = |rest: &str| std::path::PathBuf::from(format!("{}{sep}{rest}", base.path().display()));
    for (label, root) in [
        ("dotdot-out", at("Allowed/../outside")),
        ("dotdot-deep-out", at("Allowed/x/../../y")),
        // On a case-sensitive filesystem these are other folders.
        ("upper", at("ALLOWED/p")),
        ("lower", at("allowed/p")),
    ] {
        let (status, message) = relocate_local_full(&app, &member, "dotdot-proj", &root).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{label}: {message}");
    }

    // `..` that stays inside the listed folder is fine.
    let (status, message) =
        relocate_local_full(&app, &member, "dotdot-proj", &at("Allowed/./x/../kept")).await;
    assert!(status.is_success(), "{status} {message}");
}

/// Where the filesystem itself ignores case (for example a Windows drive under
/// WSL), a case variant of a listed folder is that folder and is admitted. Set
/// `FOLD_CASE_INSENSITIVE_TEST_DIR` to a writable directory on such a mount to
/// run this test; skipped when unset or absent.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn local_roots_admit_a_case_variant_only_where_the_filesystem_ignores_case() {
    let Some(mount_var) = std::env::var_os("FOLD_CASE_INSENSITIVE_TEST_DIR") else {
        eprintln!("FOLD_CASE_INSENSITIVE_TEST_DIR not set; skipped");
        return;
    };
    let mount = std::path::PathBuf::from(mount_var);
    if !mount.exists() {
        eprintln!("no case-insensitive mount at {}; skipped", mount.display());
        return;
    }
    let base = mount.join(format!("fold-local-roots-{}", std::process::id()));
    std::fs::create_dir_all(base.join("Allowed/start")).unwrap();
    std::fs::create_dir_all(base.join("Allowed/p")).unwrap();
    let _roots = local_roots(Some(base.join("Allowed").to_str().unwrap()));
    let (app, pool, _admin, _fixture) = setup().await;
    let member = member_token(&pool).await;
    create_member_project(
        &pool,
        "case-proj-id",
        "case-proj",
        &base.join("Allowed/start"),
    )
    .await;

    let (variant, _) =
        relocate_local_full(&app, &member, "case-proj", &base.join("ALLOWED/p")).await;
    let (other, _) = relocate_local_full(&app, &member, "case-proj", &base.join("Other")).await;
    let _ = std::fs::remove_dir_all(&base);
    assert!(
        variant.is_success(),
        "case variant on a case-insensitive mount: {variant}"
    );
    assert_eq!(other, StatusCode::FORBIDDEN);
}
