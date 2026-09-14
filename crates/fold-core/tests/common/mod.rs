//! Common test utilities and helpers.
//!
//! Compiled into every test target that declares `mod common;`; each
//! target uses its own subset, so unused-item lints are silenced here.
#![allow(unused)]

use axum::body::Body;
use axum::http::{HeaderValue, Request, Response};
use axum::Router;
use axum_test::TestServer;
use fold_core::config::{AuthConfig, EmbeddingConfig, LlmConfig, QdrantConfig};
use fold_core::db::{self, DbPool};
use fold_core::services::{
    AuthService, EmbeddingService, FoldStorageService, GitHubService, GitLabService,
    GitLocalService, GitService, GraphService, IndexerService, LinkerService, LlmService,
    MemoryService, MetaStorageService, ProjectService, ProviderRegistry, QdrantService,
};
use fold_core::{api, AppState};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tower::ServiceExt;

/// Extract JSON body from response
pub async fn extract_json(response: Response<Body>) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("Failed to read body");
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// Create a GET request
pub fn get_request(uri: &str, token: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header("Authorization", format!("Bearer {}", token))
        .body(Body::empty())
        .unwrap()
}

/// Create a POST request with JSON body
pub fn post_json(uri: &str, token: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", token))
        .body(Body::from(serde_json::to_string(&body).unwrap()))
        .unwrap()
}

/// Create a PUT request with JSON body
pub fn put_json(uri: &str, token: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("PUT")
        .uri(uri)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", token))
        .body(Body::from(serde_json::to_string(&body).unwrap()))
        .unwrap()
}

/// Create a DELETE request
pub fn delete_request(uri: &str, token: &str) -> Request<Body> {
    Request::builder()
        .method("DELETE")
        .uri(uri)
        .header("Authorization", format!("Bearer {}", token))
        .body(Body::empty())
        .unwrap()
}

// ============================================================================
// Shared test-app builder (moved out of api_integration.rs for issue #46
// so the provider-dependent endpoint tests in provider_integration.rs can
// reuse the same setup instead of duplicating it).
// ============================================================================

/// Helper function to create a Bearer Authorization header value
pub fn bearer_auth(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {}", token)).unwrap()
}

/// Create a test database with migrations applied
pub async fn setup_test_db() -> DbPool {
    let pool = db::init_pool(":memory:")
        .await
        .expect("Failed to create test database");
    db::migrate(&pool).await.expect("Failed to run migrations");
    pool
}

/// Create a test API token and return the token string
pub async fn create_test_token(pool: &DbPool, user_id: &str, project_ids: Option<&str>) -> String {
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
pub async fn create_test_project(pool: &DbPool, slug: &str, name: &str) -> String {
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
pub async fn build_test_state(pool: DbPool) -> AppState {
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
        events: Arc::new(fold_core::services::EventBroadcaster::new()),
        index_guard,
    }
}

/// Build a test router with the API routes
pub async fn build_test_app() -> (TestServer, DbPool) {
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
