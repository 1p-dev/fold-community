//! API Integration Tests for Fold Server
//!
//! Tests the REST API endpoints using axum-test.
//! Uses in-memory SQLite and mock services where needed.

mod common;

use axum::{
    http::{header::AUTHORIZATION, HeaderValue, StatusCode},
    Router,
};
use axum_test::TestServer;
use fold_core::api;
use fold_core::config::{AuthConfig, EmbeddingConfig, LlmConfig, QdrantConfig};
use fold_core::db::{self, DbPool};
use fold_core::services::{
    AuthService, EmbeddingService, FoldStorageService, GitHubService, GitLabService,
    GitLocalService, GitService, GraphService, IndexerService, LinkerService, LlmService,
    MemoryService, MetaStorageService, ProjectService, ProviderRegistry, QdrantService,
};
use fold_core::AppState;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// Helper function to create a Bearer Authorization header value
fn bearer_auth(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {}", token)).unwrap()
}

// ============================================================================
// Test Setup Helpers
// ============================================================================

/// Create a test database with migrations applied
async fn setup_test_db() -> DbPool {
    let pool = db::init_pool(":memory:")
        .await
        .expect("Failed to create test database");
    db::migrate(&pool).await.expect("Failed to run migrations");
    pool
}

/// Create a test user and return the user ID
#[allow(dead_code)]
async fn create_test_user(pool: &DbPool) -> String {
    let user_id = nanoid::nanoid!();
    let email = format!("{}@test.invalid", nanoid::nanoid!(8));
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at) VALUES (?, 'github', ?, ?, 'Test User', 'member', datetime('now'))"
    )
    .bind(&user_id)
    .bind(nanoid::nanoid!())
    .bind(email)
    .execute(pool)
    .await
    .expect("Failed to create test user");
    user_id
}

/// Create a test API token and return the token string
async fn create_test_token(pool: &DbPool, user_id: &str, project_ids: Option<&str>) -> String {
    let prefix = nanoid::nanoid!(8);
    let token = format!("fold_{}_{}", prefix, nanoid::nanoid!(16));
    let hash = hex::encode(Sha256::digest(token.as_bytes()));

    // project_ids is NOT NULL in schema, use empty array if not provided
    let project_ids_json = project_ids.unwrap_or("[]");

    sqlx::query(
        r#"
        INSERT INTO api_tokens (id, user_id, name, token_prefix, token_hash, project_ids, created_at)
        VALUES (?, ?, 'Test Token', ?, ?, ?, datetime('now'))
        "#,
    )
    .bind(nanoid::nanoid!())
    .bind(user_id)
    .bind(&prefix)
    .bind(&hash)
    .bind(project_ids_json)
    .execute(pool)
    .await
    .expect("Failed to create test token");

    token
}

/// Create a test project in the database
async fn create_test_project(pool: &DbPool, slug: &str, name: &str) -> String {
    let project = db::create_project(
        pool,
        db::CreateProject {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            slug: slug.to_string(),
            description: Some(format!("Test project: {}", name)),
            provider: "local".to_string(),
            root_path: "/tmp/test".to_string(),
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

    project.id
}

/// Build a test AppState with mocked services
async fn build_test_state(pool: DbPool) -> AppState {
    // Create mock/minimal service configurations
    let qdrant_config = QdrantConfig {
        url: "http://localhost:6334".to_string(),
        collection_prefix: "test_".to_string(),
    };

    let embedding_config = EmbeddingConfig {
        providers: vec![], // Use hash fallback
        dimension: 768,
    };

    let llm_config = LlmConfig {
        providers: vec![], // No providers = stub responses
    };

    let auth_config = AuthConfig {
        providers: std::collections::HashMap::new(),
        bootstrap_token: None,
        admin_api_key: None,
    };

    // Initialize services (some will be mocked/stubbed)
    let qdrant = Arc::new(
        QdrantService::new_unchecked(&fold_qdrant::QdrantConfig {
            url: qdrant_config.url.clone(),
            collection_prefix: qdrant_config.collection_prefix.clone(),
        })
        .expect("Failed to create Qdrant test client"),
    );
    let embeddings = Arc::new(
        EmbeddingService::new(pool.clone(), &embedding_config)
            .await
            .expect("Failed to create embedding service"),
    );
    // Keep integration tests independent of credentials installed on the host.
    let llm = Arc::new(LlmService::from_config(&llm_config));
    let github = Arc::new(GitHubService::new());
    let gitlab = Arc::new(GitLabService::new());
    let git_local = Arc::new(GitLocalService::new());

    // Initialize storage services
    let meta_storage = Arc::new(MetaStorageService::new(std::path::PathBuf::from(
        "./test_fold",
    )));
    let fold_storage = Arc::new(FoldStorageService::new());
    let content_resolver = Arc::new(fold_core::services::ContentResolverService::new(
        pool.clone(),
        meta_storage.clone(),
    ));

    // Initialize agentic memory service
    let memory = MemoryService::new(
        pool.clone(),
        qdrant.clone(),
        embeddings.clone(),
        llm.clone(),
        fold_storage.clone(),
    );

    let project = ProjectService::new(pool.clone(), qdrant.clone(), embeddings.clone());

    // Initialize git service
    let git_service = Arc::new(GitService::new(
        pool.clone(),
        memory.clone(),
        fold_storage.clone(),
        qdrant.clone(),
        embeddings.clone(),
    ));

    let indexer = IndexerService::new(memory.clone(), llm.clone());

    // git_sync removed - no longer in AppState

    let graph = GraphService::new(pool.clone());

    let linker = LinkerService::new(
        pool.clone(),
        memory.clone(),
        llm.clone(),
        qdrant.clone(),
        embeddings.clone(),
    );

    let auth = AuthService::new(pool.clone(), auth_config);

    let providers = Arc::new(ProviderRegistry::with_defaults());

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
        events: Arc::new(fold_core::services::EventBroadcaster::new()),
    }
}

/// Build a test router with the API routes
async fn build_test_app() -> (TestServer, DbPool) {
    let pool = setup_test_db().await;

    // Create a default test user for token authentication
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at) VALUES ('test-user', 'github', 'test-subject', 'test@test.com', 'Test User', 'admin', datetime('now'))"
    )
    .execute(&pool)
    .await
    .expect("Failed to create test user");

    let state = build_test_state(pool.clone()).await;

    let app = Router::new()
        .merge(api::routes(state.clone()))
        .with_state(state);

    let server = TestServer::new(app).expect("Failed to create test server");

    (server, pool)
}

// ============================================================================
// Health Endpoint Tests
// ============================================================================

#[tokio::test]
async fn test_health_check_returns_healthy() {
    let (server, _pool) = build_test_app().await;

    let response = server.get("/health").await;

    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["status"], "healthy");
    assert!(body["version"].is_string());
    assert!(body["timestamp"].is_string());
}

#[tokio::test]
async fn test_liveness_check_returns_ok() {
    let (server, _pool) = build_test_app().await;

    let response = server.get("/health/live").await;

    response.assert_status_ok();
}

#[tokio::test]
async fn test_readiness_check_returns_checks() {
    let (server, _pool) = build_test_app().await;

    let response = server.get("/health/ready").await;

    // Should return 200 or 503 depending on dependencies
    let status = response.status_code();
    assert!(status == StatusCode::OK || status == StatusCode::SERVICE_UNAVAILABLE);

    let body: Value = response.json();
    assert!(body["ready"].is_boolean());
    assert!(body["checks"].is_array());
}

// ============================================================================
// Projects Endpoint Tests
// ============================================================================

#[tokio::test]
async fn test_list_projects_requires_auth() {
    let (server, _pool) = build_test_app().await;

    let response = server.get("/projects").await;

    response.assert_status_unauthorized();
}

#[tokio::test]
async fn test_list_projects_with_valid_token() {
    let (server, pool) = build_test_app().await;

    let token = create_test_token(&pool, "test-user", None).await;

    let response = server
        .get("/projects")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;

    response.assert_status_ok();
    let body: Value = response.json();
    assert!(body["projects"].is_array());
    assert_eq!(body["total"], 0);
}

#[tokio::test]
async fn test_create_project_success() {
    let (server, pool) = build_test_app().await;

    let token = create_test_token(&pool, "test-user", None).await;

    let response = server
        .post("/projects")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({
            "slug": "my-project",
            "name": "My Test Project",
            "description": "A test project for integration tests",
            "provider": "local",
            "root_path": "/tmp/test-project"
        }))
        .await;

    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["slug"], "my-project");
    assert_eq!(body["name"], "My Test Project");
    assert!(body["id"].is_string());
}

#[tokio::test]
async fn test_create_project_invalid_slug() {
    let (server, pool) = build_test_app().await;

    let token = create_test_token(&pool, "test-user", None).await;

    let response = server
        .post("/projects")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({
            "slug": "INVALID_SLUG!",
            "name": "Invalid Project",
            "provider": "local",
            "root_path": "/tmp/test-invalid"
        }))
        .await;

    response.assert_status_bad_request();
    let body: Value = response.json();
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("lowercase"));
}

#[tokio::test]
async fn test_create_project_missing_required_fields() {
    let (server, pool) = build_test_app().await;

    let token = create_test_token(&pool, "test-user", None).await;

    // Missing slug - Axum returns 422 for JSON validation errors
    let response = server
        .post("/projects")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({
            "name": "Missing Slug Project"
        }))
        .await;

    assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn test_get_project_not_found() {
    let (server, pool) = build_test_app().await;

    let token = create_test_token(&pool, "test-user", None).await;

    let response = server
        .get("/projects/nonexistent-project")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;

    response.assert_status_not_found();
}

// ============================================================================
// Memories Endpoint Tests
// ============================================================================

#[tokio::test]
async fn test_list_memories_requires_auth() {
    let (server, pool) = build_test_app().await;

    let project_id = create_test_project(&pool, "mem-test", "Memory Test").await;

    let response = server
        .get(&format!("/projects/{}/memories", project_id))
        .await;

    response.assert_status_unauthorized();
}

#[tokio::test]
async fn test_list_memories_empty_project() {
    let (server, pool) = build_test_app().await;

    let token = create_test_token(&pool, "test-user", None).await;
    let project_id = create_test_project(&pool, "mem-test", "Memory Test").await;

    let response = server
        .get(&format!("/projects/{}/memories", project_id))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;

    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["memories"], json!([]));
    assert_eq!(body["total"], 0);
}

#[tokio::test]
async fn test_create_memory_success() {
    let (server, pool) = build_test_app().await;

    let token = create_test_token(&pool, "test-user", None).await;
    let project_id = create_test_project(&pool, "mem-create", "Memory Create Test").await;

    let response = server
        .post(&format!("/projects/{}/memories", project_id))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({
            "content": "This is a test memory content that should be stored.",
            "type": "general",
            "title": "Test Memory",
            "tags": ["test", "integration"]
        }))
        .await;

    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["title"], "Test Memory");
    assert_eq!(body["type"], "general");
    assert!(body["id"].is_string());
}

#[tokio::test]
async fn test_create_memory_empty_content_fails() {
    let (server, pool) = build_test_app().await;

    let token = create_test_token(&pool, "test-user", None).await;
    let project_id = create_test_project(&pool, "mem-empty", "Memory Empty Test").await;

    let response = server
        .post(&format!("/projects/{}/memories", project_id))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({
            "content": "",
            "type": "general"
        }))
        .await;

    response.assert_status_bad_request();
    let body: Value = response.json();
    assert!(body["error"]["message"].as_str().unwrap().contains("empty"));
}

#[tokio::test]
async fn test_search_memories_empty_query_fails() {
    let (server, pool) = build_test_app().await;

    let token = create_test_token(&pool, "test-user", None).await;
    let project_id = create_test_project(&pool, "mem-search", "Memory Search Test").await;

    let response = server
        .post(&format!("/projects/{}/memories/search", project_id))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({
            "query": ""
        }))
        .await;

    response.assert_status_bad_request();
}

#[tokio::test]
async fn test_search_memories_with_query() {
    let (server, pool) = build_test_app().await;

    let token = create_test_token(&pool, "test-user", None).await;
    let project_id = create_test_project(&pool, "mem-search-2", "Memory Search Test 2").await;

    let response = server
        .post(&format!("/projects/{}/memories/search", project_id))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({
            "query": "authentication implementation",
            "limit": 10
        }))
        .await;

    response.assert_status_ok();
    let body: Value = response.json();
    assert!(body["results"].is_array());
    assert_eq!(body["query"], "authentication implementation");
}

// ============================================================================
// Search Endpoint Tests
// ============================================================================

#[tokio::test]
async fn test_unified_search_requires_auth() {
    let (server, pool) = build_test_app().await;

    let project_id = create_test_project(&pool, "search-test", "Search Test").await;

    let response = server
        .post(&format!("/projects/{}/search", project_id))
        .json(&json!({
            "query": "test query"
        }))
        .await;

    response.assert_status_unauthorized();
}

#[tokio::test]
async fn test_unified_search_success() {
    let (server, pool) = build_test_app().await;

    let token = create_test_token(&pool, "test-user", None).await;
    let project_id = create_test_project(&pool, "search-test-2", "Search Test 2").await;

    let response = server
        .post(&format!("/projects/{}/search", project_id))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({
            "query": "database connection handling",
            "include_code": true,
            "include_memories": true,
            "limit": 20
        }))
        .await;

    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["query"], "database connection handling");
    assert!(body["results"].is_array());
    assert!(body["took_ms"].is_number());
}

#[tokio::test]
async fn test_context_endpoint_success() {
    let (server, pool) = build_test_app().await;

    let token = create_test_token(&pool, "test-user", None).await;
    let project_id = create_test_project(&pool, "context-test", "Context Test").await;

    let response = server
        .post(&format!("/projects/{}/context", project_id))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({
            "task": "Implement user authentication with OAuth2",
            "include_code": true,
            "include_sessions": true,
            "limit": 15
        }))
        .await;

    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["task"], "Implement user authentication with OAuth2");
    assert!(body["context"].is_array());
    assert!(body["suggestions"].is_array());
}

#[tokio::test]
async fn test_list_sessions_requires_auth() {
    let (server, pool) = build_test_app().await;

    let project_id = create_test_project(&pool, "session-test", "Session Test").await;

    let response = server
        .get(&format!("/projects/{}/sessions", project_id))
        .await;

    response.assert_status_unauthorized();
}

// ============================================================================
// Token Authentication Tests
// ============================================================================

#[tokio::test]
async fn test_invalid_token_format_rejected() {
    let (server, _pool) = build_test_app().await;

    let response = server
        .get("/projects")
        .add_header(
            AUTHORIZATION,
            HeaderValue::from_static("Bearer invalid-token-format"),
        )
        .await;

    response.assert_status_unauthorized();
}

#[tokio::test]
async fn test_expired_token_rejected() {
    let (server, pool) = build_test_app().await;

    // test-user already created by build_test_app
    // Create an expired token
    let token = format!("fold_test1234_{}", nanoid::nanoid!(16));
    let prefix = &token[5..13];
    let hash = hex::encode(Sha256::digest(token.as_bytes()));

    sqlx::query(
        r#"
        INSERT INTO api_tokens (id, user_id, name, token_prefix, token_hash, project_ids, expires_at, created_at)
        VALUES (?, 'test-user', 'Expired Token', ?, ?, '[]', datetime('now', '-1 day'), datetime('now', '-2 days'))
        "#,
    )
    .bind(nanoid::nanoid!())
    .bind(prefix)
    .bind(&hash)
    .execute(&pool)
    .await
    .expect("Failed to create expired token");

    let response = server
        .get("/projects")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;

    response.assert_status_unauthorized();
}

#[tokio::test]
async fn test_nonexistent_token_rejected() {
    let (server, _pool) = build_test_app().await;

    // Use a valid format token that doesn't exist in DB
    let token = format!("fold_test1234_{}", nanoid::nanoid!(16));

    let response = server
        .get("/projects")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;

    response.assert_status_unauthorized();
}

#[tokio::test]
async fn scoped_admin_token_is_limited_across_project_surfaces() {
    let (server, pool) = build_test_app().await;
    let project_a = create_test_project(&pool, "scope-a", "Scope A").await;
    let project_b = create_test_project(&pool, "scope-b", "Scope B").await;
    sqlx::query("UPDATE projects SET project_group = 'group-a' WHERE id = ?")
        .bind(&project_a)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE projects SET project_group = 'group-b' WHERE id = ?")
        .bind(&project_b)
        .execute(&pool)
        .await
        .unwrap();

    let stored_scope = serde_json::to_string(&vec![project_a.clone()]).unwrap();
    let token = create_test_token(&pool, "test-user", Some(&stored_scope)).await;

    server
        .get(&format!("/projects/{project_a}"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_ok();
    server
        .get("/projects/scope-a")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_ok();
    server
        .get(&format!("/projects/{project_b}"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_not_found();
    server
        .get("/projects/scope-b")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_not_found();

    let response = server
        .get("/projects")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["total"], 1);
    assert_eq!(body["projects"][0]["id"], project_a);

    let response = server
        .get("/projects/groups")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["groups"], json!(["group-a"]));

    server
        .get("/memories")
        .add_query_param("project", "scope-b")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_not_found();

    let job_a = uuid::Uuid::new_v4().to_string();
    let job_b = uuid::Uuid::new_v4().to_string();
    db::create_job(
        &pool,
        db::CreateJob::new(job_a.clone(), db::JobType::IndexRepo).with_project(&project_a),
    )
    .await
    .unwrap();
    db::create_job(
        &pool,
        db::CreateJob::new(job_b.clone(), db::JobType::IndexRepo).with_project(&project_b),
    )
    .await
    .unwrap();

    let response = server
        .get("/status/jobs")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["total"], 1);
    assert_eq!(body["counts"]["total"], 1);
    assert_eq!(body["jobs"][0]["project_id"], project_a);
    server
        .get(&format!("/status/jobs/{job_b}"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_not_found();

    let response = server
        .post("/mcp")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "project_list", "arguments": {} }
        }))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    let projects: Value = serde_json::from_str(text).unwrap();
    assert_eq!(projects["count"], 1);
    assert_eq!(projects["projects"][0]["id"], project_a);
    assert!(!text.contains("Scope B"));

    for path in [
        "/auth/tokens",
        "/auth/connections",
        "/status",
        "/users",
        "/groups",
    ] {
        server
            .get(path)
            .add_header(AUTHORIZATION, bearer_auth(&token))
            .await
            .assert_status(StatusCode::FORBIDDEN);
    }
    server
        .post("/auth/tokens")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({ "name": "scope escape" }))
        .await
        .assert_status(StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn scoped_member_token_intersects_scope_with_live_membership() {
    let (server, pool) = build_test_app().await;
    let project_a = create_test_project(&pool, "member-a", "Member A").await;
    let project_b = create_test_project(&pool, "member-b", "Member B").await;
    let project_c = create_test_project(&pool, "member-c", "Member C").await;
    let user_id = create_test_user(&pool).await;
    db::add_project_member(&pool, &project_a, &user_id, "member", None)
        .await
        .unwrap();
    db::add_project_member(&pool, &project_b, &user_id, "member", None)
        .await
        .unwrap();

    // Legacy CSV remains supported. C is in token scope but membership must
    // still deny it, while B membership cannot widen the token to B.
    let stored_scope = format!("{project_a},{project_c}");
    let token = create_test_token(&pool, &user_id, Some(&stored_scope)).await;

    server
        .get("/projects/member-a")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_ok();
    server
        .get("/projects/member-b")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_not_found();
    server
        .get("/projects/member-c")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_not_found();

    let response = server
        .get("/projects")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["total"], 1);
    assert_eq!(body["projects"][0]["id"], project_a);
}

#[tokio::test]
async fn bearer_and_session_credentials_cannot_be_spliced() {
    let (server, pool) = build_test_app().await;
    let project_id = create_test_project(&pool, "mixed-principals", "Mixed Principals").await;
    let token_owner = create_test_user(&pool).await;
    let stored_scope = serde_json::to_string(&vec![project_id.clone()]).unwrap();
    let token = create_test_token(&pool, &token_owner, Some(&stored_scope)).await;

    let session_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO sessions (id, user_id, expires_at) VALUES (?, 'test-user', datetime('now', '+1 hour'))",
    )
    .bind(&session_id)
    .execute(&pool)
    .await
    .unwrap();
    let cookie = HeaderValue::from_str(&format!("fold_session={session_id}")).unwrap();

    // The cookie user is an administrator, but the bearer owner has no project
    // membership. The request must use the bearer as one indivisible identity.
    server
        .get(&format!("/projects/{project_id}"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .add_header(axum::http::header::COOKIE, cookie.clone())
        .await
        .assert_status_not_found();
    server
        .get("/users")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .add_header(axum::http::header::COOKIE, cookie.clone())
        .await
        .assert_status(StatusCode::FORBIDDEN);

    // An invalid explicit bearer must not fall back to the valid admin session.
    server
        .get("/status")
        .add_header(
            AUTHORIZATION,
            HeaderValue::from_static("Bearer fold_missing1_invalid"),
        )
        .add_header(axum::http::header::COOKIE, cookie)
        .await
        .assert_status_unauthorized();
}

#[tokio::test]
async fn canonical_empty_scope_remains_unrestricted() {
    let (server, pool) = build_test_app().await;
    let project_a = create_test_project(&pool, "unscoped-a", "Unscoped A").await;
    let project_b = create_test_project(&pool, "unscoped-b", "Unscoped B").await;
    let token = create_test_token(&pool, "test-user", Some("[]")).await;

    for project_id in [&project_a, &project_b] {
        server
            .get(&format!("/projects/{project_id}"))
            .add_header(AUTHORIZATION, bearer_auth(&token))
            .await
            .assert_status_ok();
    }
    let response = server
        .get("/projects")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["total"], 2);
}

#[tokio::test]
async fn malformed_stored_project_scope_fails_closed() {
    let (server, pool) = build_test_app().await;
    let project_id = create_test_project(&pool, "malformed-scope", "Malformed Scope").await;
    let token = create_test_token(&pool, "test-user", Some(",")).await;

    server
        .get(&format!("/projects/{project_id}"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_not_found();
    let response = server
        .get("/projects")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["total"], 0);
}

#[tokio::test]
async fn project_pause_health_and_resume_accept_an_omitted_body() {
    let (server, pool) = build_test_app().await;
    let project_id = create_test_project(&pool, "pause-health", "Pause Health").await;
    let token = create_test_token(&pool, "test-user", None).await;
    let pause_path = format!("/projects/{project_id}/pause");

    let response = server
        .put(&pause_path)
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["pause"]["paused"], true);
    assert_eq!(body["pause"]["phase"], "paused");

    server
        .put(&pause_path)
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_ok();
    let pause_version: i64 =
        sqlx::query_scalar("SELECT pause_version FROM project_runtime_state WHERE project_id = ?")
            .bind(&project_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pause_version, 1);

    // Repeating pause with the equivalent empty object is idempotent.
    server
        .put(&pause_path)
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({}))
        .await
        .assert_status_ok();

    let response = server
        .get(&format!("/projects/{project_id}/health"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["status"], "indexing_paused");
    assert_eq!(body["activity"], "paused");
    assert!(body.get("token_usage").is_none());
    assert!(body["errors"]["issues"]
        .as_array()
        .unwrap()
        .iter()
        .any(|issue| issue["status"] == "indexing_paused"));

    for _ in 0..2 {
        let response = server
            .delete(&pause_path)
            .add_header(AUTHORIZATION, bearer_auth(&token))
            .await;
        response.assert_status_ok();
        let body: Value = response.json();
        assert_eq!(body["project_id"], project_id);
    }
}

#[tokio::test]
async fn project_health_is_read_scoped_and_pause_is_write_scoped() {
    let (server, pool) = build_test_app().await;
    let allowed_project = create_test_project(&pool, "health-allowed", "Health Allowed").await;
    let other_project = create_test_project(&pool, "health-other", "Health Other").await;
    let viewer_id = create_test_user(&pool).await;
    db::add_project_member(&pool, &allowed_project, &viewer_id, "viewer", None)
        .await
        .unwrap();
    let scope = serde_json::to_string(&vec![allowed_project.clone()]).unwrap();
    let token = create_test_token(&pool, &viewer_id, Some(&scope)).await;

    let runtime_before: (Option<String>, Option<String>, i64, i64, i64, String) = sqlx::query_as(
        r#"
            SELECT paused_at, paused_until, pause_version,
                   file_generation, commit_generation, updated_at
            FROM project_runtime_state
            WHERE project_id = ?
            "#,
    )
    .bind(&allowed_project)
    .fetch_one(&pool)
    .await
    .unwrap();

    let response = server
        .get(&format!("/projects/{allowed_project}/health"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert!(body.get("token_usage").is_none());
    let runtime_after: (Option<String>, Option<String>, i64, i64, i64, String) = sqlx::query_as(
        r#"
            SELECT paused_at, paused_until, pause_version,
                   file_generation, commit_generation, updated_at
            FROM project_runtime_state
            WHERE project_id = ?
            "#,
    )
    .bind(&allowed_project)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        runtime_after, runtime_before,
        "default health must remain read-only"
    );
    server
        .get(&format!("/projects/{allowed_project}/token-usage"))
        .add_query_param("range", "24h")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_ok();
    server
        .put(&format!("/projects/{allowed_project}/pause"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status(StatusCode::FORBIDDEN);

    for path in [
        format!("/projects/{other_project}/health"),
        format!("/projects/{other_project}/token-usage"),
    ] {
        server
            .get(&path)
            .add_header(AUTHORIZATION, bearer_auth(&token))
            .await
            .assert_status_not_found();
    }
    server
        .put(&format!("/projects/{other_project}/pause"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_not_found();
}

#[tokio::test]
async fn token_usage_endpoints_only_return_the_authorised_project() {
    let (server, pool) = build_test_app().await;
    let project_a = create_test_project(&pool, "usage-a", "Usage A").await;
    let project_b = create_test_project(&pool, "usage-b", "Usage B").await;
    let scope = serde_json::to_string(&vec![project_a.clone()]).unwrap();
    let token = create_test_token(&pool, "test-user", Some(&scope)).await;
    let recorded_at = chrono::Utc::now() - chrono::Duration::hours(2);

    db::record_project_token_usage(
        &pool,
        db::NewProjectTokenUsage {
            project_id: &project_a,
            kind: db::ProjectTokenUsageKind::Llm,
            operation: db::ProjectTokenUsageOperation::Other,
            job_id: None,
            input_tokens: 100,
            output_tokens: 25,
            total_tokens: 125,
            estimated: false,
            recorded_at,
        },
    )
    .await
    .unwrap();
    db::record_project_token_usage(
        &pool,
        db::NewProjectTokenUsage {
            project_id: &project_b,
            kind: db::ProjectTokenUsageKind::Semantic,
            operation: db::ProjectTokenUsageOperation::Other,
            job_id: None,
            input_tokens: 900,
            output_tokens: 0,
            total_tokens: 900,
            estimated: true,
            recorded_at,
        },
    )
    .await
    .unwrap();

    let response = server
        .get(&format!("/projects/{project_a}/token-usage"))
        .add_query_param("range", "24h")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["totals"]["total_tokens"], 125);
    assert_eq!(body["totals"]["llm_tokens"], 125);
    assert_eq!(body["totals"]["semantic_tokens"], 0);

    let response = server
        .get(&format!("/projects/{project_a}/health"))
        .add_query_params(&[("include_usage", "true"), ("range", "24h")])
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["token_usage"]["totals"]["total_tokens"], 125);

    let job_a = uuid::Uuid::new_v4().to_string();
    db::create_job(
        &pool,
        db::CreateJob::new(job_a.clone(), db::JobType::IndexRepo).with_project(&project_a),
    )
    .await
    .unwrap();
    db::record_project_token_usage(
        &pool,
        db::NewProjectTokenUsage {
            project_id: &project_a,
            kind: db::ProjectTokenUsageKind::Llm,
            operation: db::ProjectTokenUsageOperation::Indexing,
            job_id: Some(&job_a),
            input_tokens: 200,
            output_tokens: 50,
            total_tokens: 250,
            estimated: false,
            recorded_at: chrono::Utc::now(),
        },
    )
    .await
    .unwrap();

    let response = server
        .get(&format!("/projects/{project_a}/jobs/{job_a}/token-usage"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["operation"], "indexing");
    assert_eq!(body["total_tokens"], 250);
    assert_eq!(body["accuracy"], "measured");

    let response = server
        .get(&format!("/projects/{project_a}/health"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["indexing"]["job_id"], job_a);
    assert_eq!(body["indexing"]["token_usage"]["total_tokens"], 250);
    assert!(body.get("token_usage").is_none());

    server
        .get(&format!("/projects/{project_b}/token-usage"))
        .add_query_param("range", "24h")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_not_found();
}

#[tokio::test]
async fn project_health_never_exposes_raw_job_or_provider_errors() {
    let (server, pool) = build_test_app().await;
    let project_id = create_test_project(&pool, "safe-health", "Safe Health").await;
    let token = create_test_token(&pool, "test-user", None).await;
    let job_id = uuid::Uuid::new_v4().to_string();
    db::create_job(
        &pool,
        db::CreateJob::new(job_id.clone(), db::JobType::IndexRepo).with_project(&project_id),
    )
    .await
    .unwrap();
    sqlx::query(
        r#"
        UPDATE jobs
        SET status = 'failed', completed_at = datetime('now'),
            error = 'Gemini credential abc-secret failed',
            last_error = 'OpenAI upstream exposed-sensitive-detail'
        WHERE id = ?
        "#,
    )
    .bind(job_id)
    .execute(&pool)
    .await
    .unwrap();

    let response = server
        .get(&format!("/projects/{project_id}/health"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["errors"]["count_last_24_hours"], 1);
    assert!(body["errors"]["issues"]
        .as_array()
        .unwrap()
        .iter()
        .any(|issue| issue["status"] == "indexing_error"));
    let serialised = serde_json::to_string(&body).unwrap().to_ascii_lowercase();
    for secret_or_provider in ["gemini", "openai", "abc-secret", "sensitive-detail"] {
        assert!(!serialised.contains(secret_or_provider));
    }
}

/// Sibling of the health leak test above (issue #47): the project status
/// endpoint (RecentJob rows and the heal status shape) and the project
/// detail response must not serialise raw job error or last_error text
/// either. Both are readable by every project member; provider error
/// strings can embed credentials.
#[tokio::test]
async fn project_status_and_detail_never_expose_raw_job_or_provider_errors() {
    let (server, pool) = build_test_app().await;
    let project_id = create_test_project(&pool, "safe-status", "Safe Status").await;
    let token = create_test_token(&pool, "test-user", None).await;

    // A failed index job with planted secrets in both error columns
    // (lands in recent_jobs on the status response).
    let index_job = uuid::Uuid::new_v4().to_string();
    db::create_job(
        &pool,
        db::CreateJob::new(index_job.clone(), db::JobType::IndexRepo).with_project(&project_id),
    )
    .await
    .unwrap();
    // A failed heal job with planted secrets (lands in the heal status
    // shape on the status response).
    let heal_job = uuid::Uuid::new_v4().to_string();
    db::create_job(
        &pool,
        db::CreateJob::new(heal_job.clone(), db::JobType::HealEmbeddings).with_project(&project_id),
    )
    .await
    .unwrap();
    for job_id in [&index_job, &heal_job] {
        sqlx::query(
            r#"
            UPDATE jobs
            SET status = 'failed', completed_at = datetime('now'),
                error = 'Gemini credential abc-secret failed',
                last_error = 'OpenAI upstream exposed-sensitive-detail'
            WHERE id = ?
            "#,
        )
        .bind(job_id)
        .execute(&pool)
        .await
        .unwrap();
    }

    let response = server
        .get(&format!("/projects/{project_id}/status"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    // Failure still signalled by status strings and counts.
    assert!(body["recent_jobs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|job| job["status"] == "failed"));
    assert_eq!(body["heal"]["status"], "failed");
    let serialised = serde_json::to_string(&body).unwrap().to_ascii_lowercase();
    for secret_or_provider in ["gemini", "openai", "abc-secret", "sensitive-detail"] {
        assert!(
            !serialised.contains(secret_or_provider),
            "status response leaked {secret_or_provider}"
        );
    }

    let response = server
        .get(&format!("/projects/{project_id}"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    let serialised = serde_json::to_string(&body).unwrap().to_ascii_lowercase();
    for secret_or_provider in ["gemini", "openai", "abc-secret", "sensitive-detail"] {
        assert!(
            !serialised.contains(secret_or_provider),
            "project detail response leaked {secret_or_provider}"
        );
    }
}

#[tokio::test]
async fn project_pause_rejects_a_non_future_until() {
    let (server, pool) = build_test_app().await;
    let project_id = create_test_project(&pool, "pause-until", "Pause Until").await;
    let token = create_test_token(&pool, "test-user", None).await;

    server
        .put(&format!("/projects/{project_id}/pause"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({
            "until": (chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339()
        }))
        .await
        .assert_status_bad_request();
}

// ============================================================================
// Metrics Endpoint Tests
// ============================================================================

#[tokio::test]
async fn test_metrics_endpoint_returns_prometheus_format() {
    let (server, _pool) = build_test_app().await;

    let response = server.get("/metrics").await;

    response.assert_status_ok();
    let body = response.text();
    assert!(body.contains("fold_requests_total"));
    assert!(body.contains("fold_errors_total"));
    assert!(body.contains("fold_up 1"));
}

// ============================================================================
// Status Endpoint Tests
// ============================================================================

#[tokio::test]
async fn test_system_status_returns_details() {
    let (server, pool) = build_test_app().await;

    let token = create_test_token(&pool, "test-user", None).await;

    let response = server
        .get("/status")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;

    response.assert_status_ok();
    let body: Value = response.json();
    assert!(body["status"].is_string());
    assert!(body["version"].is_string());
    assert!(body["database"]["connected"].is_boolean());
    assert!(body["embeddings"]["dimension"].is_number());
}

// ============================================================================
// Project Pause, Health and Token Usage Tests
// ============================================================================

#[tokio::test]
async fn paused_project_records_work_without_adding_jobs_and_resumes_in_place() {
    let (server, pool) = build_test_app().await;
    let project_a = create_test_project(&pool, "pause-a", "Pause A").await;
    let project_b = create_test_project(&pool, "pause-b", "Pause B").await;
    let stored_scope = serde_json::to_string(&vec![project_a.clone()]).unwrap();
    let token = create_test_token(&pool, "test-user", Some(&stored_scope)).await;

    // The request body is optional when no automatic resume time is needed.
    let response = server
        .put(&format!("/projects/{project_a}/pause"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["project_id"], project_a);
    assert_eq!(body["pause"]["paused"], true);
    assert_eq!(body["pause"]["phase"], "paused");

    // An authorised caller receives success, but no runnable job is created.
    let response = server
        .post(&format!("/projects/{project_a}/notify-changes"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({
            "changed": ["src/lib.rs"],
            "removed": ["src/old.rs"]
        }))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert!(body["job_id"].is_null());

    let response = server
        .post(&format!("/projects/{project_a}/reindex"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({ "force": false }))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert!(body["job_id"].is_null());
    assert_eq!(body["status"], "paused");

    let queued_while_paused: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE project_id = ?")
            .bind(&project_a)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(queued_while_paused, 0);

    let response = server
        .get(&format!("/projects/{project_a}/health"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["status"], "indexing_paused");
    assert_eq!(body["pause"]["deferred_work"]["files"], true);
    assert!(body.get("token_usage").is_none());

    // Project-scoped authority cannot inspect or mutate another project.
    server
        .get(&format!("/projects/{project_b}/health"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_not_found();
    server
        .put(&format!("/projects/{project_b}/pause"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_not_found();

    let response = server
        .delete(&format!("/projects/{project_a}/pause"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["queued_jobs"], 1);

    let materialised_file_jobs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM jobs WHERE project_id = ? AND type IN ('index_repo', 'reindex_repo')",
    )
    .bind(&project_a)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(materialised_file_jobs, 1);

    let response = server
        .delete(&format!("/projects/{project_a}/pause"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["queued_jobs"], 0);

    server
        .put(&format!("/projects/{project_a}/pause"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({ "until": "2000-01-01T00:00:00Z" }))
        .await
        .assert_status(StatusCode::BAD_REQUEST);

    let pause = db::get_project_pause(&pool, &project_a).await.unwrap();
    assert!(!pause.paused);
    assert!(pause.deferred_files);
}

#[tokio::test]
async fn project_pause_requires_write_access_but_health_allows_read_access() {
    let (server, pool) = build_test_app().await;
    let project_id = create_test_project(&pool, "pause-viewer", "Pause Viewer").await;
    let user_id = create_test_user(&pool).await;
    db::add_project_member(&pool, &project_id, &user_id, "viewer", None)
        .await
        .unwrap();
    let stored_scope = serde_json::to_string(&vec![project_id.clone()]).unwrap();
    let token = create_test_token(&pool, &user_id, Some(&stored_scope)).await;

    server
        .get(&format!("/projects/{project_id}/health"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_ok();
    server
        .get(&format!("/projects/{project_id}/token-usage"))
        .add_query_param("range", "24h")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_ok();
    server
        .put(&format!("/projects/{project_id}/pause"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status(StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn token_usage_and_health_are_project_scoped_and_provider_neutral() {
    let (server, pool) = build_test_app().await;
    let project_a = create_test_project(&pool, "usage-a", "Usage A").await;
    let project_b = create_test_project(&pool, "usage-b", "Usage B").await;
    let stored_scope = serde_json::to_string(&vec![project_a.clone()]).unwrap();
    let token = create_test_token(&pool, "test-user", Some(&stored_scope)).await;

    for (project_id, kind, input, output, total, estimated) in [
        (&project_a, "llm", 100_i64, 20_i64, 120_i64, 0_i64),
        (&project_a, "semantic", 40, 0, 40, 1),
        (&project_b, "llm", 9_000, 1_000, 10_000, 0),
    ] {
        sqlx::query(
            r#"
            INSERT INTO project_token_usage_events (
                project_id, usage_kind, input_tokens, output_tokens,
                total_tokens, estimated, recorded_at
            ) VALUES (?, ?, ?, ?, ?, ?, CAST(strftime('%s', 'now') AS INTEGER) * 1000 - 3600000)
            "#,
        )
        .bind(project_id)
        .bind(kind)
        .bind(input)
        .bind(output)
        .bind(total)
        .bind(estimated)
        .execute(&pool)
        .await
        .unwrap();
    }

    let response = server
        .get(&format!("/projects/{project_a}/token-usage"))
        .add_query_param("range", "24h")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["totals"]["input_tokens"], 140);
    assert_eq!(body["totals"]["output_tokens"], 20);
    assert_eq!(body["totals"]["total_tokens"], 160);
    assert_eq!(body["totals"]["llm_tokens"], 120);
    assert_eq!(body["totals"]["semantic_tokens"], 40);
    assert_eq!(body["totals"]["requests"], 2);
    assert_eq!(body["totals"]["estimated_requests"], 1);

    let response = server
        .get(&format!("/projects/{project_a}/health"))
        .add_query_params(&[("include_usage", "true"), ("range", "24h")])
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["token_usage"]["totals"]["total_tokens"], 160);
    assert_eq!(body["status"], "llm_not_available");
    let serialised = serde_json::to_string(&body).unwrap().to_lowercase();
    for provider_name in ["gemini", "openai", "anthropic", "ollama"] {
        assert!(!serialised.contains(provider_name));
    }

    server
        .get(&format!("/projects/{project_b}/token-usage"))
        .add_query_param("range", "24h")
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status_not_found();
    server
        .get(&format!("/projects/{project_a}/token-usage"))
        .add_query_params(&[
            ("range", "7d"),
            ("from", "2026-07-29T00:00:00Z"),
            ("until", "2026-07-30T00:00:00Z"),
        ])
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .await
        .assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn project_pattern_changes_enqueue_a_full_reindex() {
    let (server, pool) = build_test_app().await;
    let project_id = create_test_project(&pool, "reindex-patterns", "Reindex Patterns").await;
    let scope = serde_json::to_string(&vec![project_id.clone()]).unwrap();
    let token = create_test_token(&pool, "test-user", Some(&scope)).await;

    server
        .put(&format!("/projects/{project_id}"))
        .add_header(AUTHORIZATION, bearer_auth(&token))
        .json(&json!({ "include": ["**/*.rs"] }))
        .await
        .assert_status_ok();

    let (job_type, payload): (String, Option<String>) = sqlx::query_as(
        r#"
        SELECT type, payload
        FROM jobs
        WHERE project_id = ? AND status = 'pending'
        ORDER BY datetime(created_at) ASC
        LIMIT 1
        "#,
    )
    .bind(&project_id)
    .fetch_one(&pool)
    .await
    .unwrap();

    assert_eq!(job_type, "reindex_repo");
    let payload: Value = serde_json::from_str(payload.as_deref().unwrap()).unwrap();
    assert_eq!(payload["_work_lane"], "files");
    assert_eq!(payload["force"], false);
}
