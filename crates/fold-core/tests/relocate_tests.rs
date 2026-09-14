//! Relocate Endpoint Integration Tests
//!
//! Tests `POST /projects/:id/relocate`, which moves a local project's
//! `root_path` to a new directory without re-embedding anything.
//!
//! Like the other HTTP integration tests in this crate, these require a Qdrant
//! instance reachable at `http://localhost:6334`.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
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

use common::{extract_json, post_json};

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

async fn create_admin_user(pool: &DbPool) -> String {
    let user_id = "relocate-test-user";
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at) \
         VALUES (?, 'test', 'relocate-subject', 'relocate@test.com', 'Relocate User', 'admin', datetime('now'))",
    )
    .bind(user_id)
    .execute(pool)
    .await
    .expect("Failed to create test user");
    user_id.to_string()
}

async fn create_test_token(pool: &DbPool, user_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let token_prefix = "relocpfx";
    let token_secret = "secretpart123456";
    let raw_token = format!("fold_{}_{}", token_prefix, token_secret);

    let mut hasher = Sha256::new();
    hasher.update(raw_token.as_bytes());
    let token_hash = hex::encode(hasher.finalize());

    sqlx::query(
        "INSERT INTO api_tokens (id, user_id, name, token_prefix, token_hash, project_ids, created_at) \
         VALUES ('relocate-test-token', ?, 'Test Token', ?, ?, '[]', datetime('now'))",
    )
    .bind(user_id)
    .bind(token_prefix)
    .bind(&token_hash)
    .execute(pool)
    .await
    .expect("Failed to create test token");

    raw_token
}

async fn create_local_project(pool: &DbPool, id: &str, slug: &str, root_path: &str) -> String {
    let project = db::create_project(
        pool,
        db::CreateProject {
            id: id.to_string(),
            slug: slug.to_string(),
            name: format!("Project {slug}"),
            description: None,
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

    sqlx::query(
        "INSERT INTO project_members (project_id, user_id, role, created_at) \
         VALUES (?, 'relocate-test-user', 'member', datetime('now'))",
    )
    .bind(&project.id)
    .execute(pool)
    .await
    .expect("Failed to add project member");

    project.id
}

async fn build_test_state(pool: DbPool) -> AppState {
    // new_unchecked: no eager connect (see file_access_tests.rs — the eager
    // `new` hangs ~60s per test on a runner without Qdrant).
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
    let content_resolver = Arc::new(ContentResolverService::new(pool.clone(), meta_storage.clone()));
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

/// Build a test app with an admin token and one local project rooted at
/// `root_path`. Returns (router, token, project_id).
async fn setup(root_path: &str) -> (Router, String) {
    let pool = setup_test_db().await;
    let user_id = create_admin_user(&pool).await;
    let token = create_test_token(&pool, &user_id).await;
    create_local_project(&pool, "relocate-proj", "relocate-proj", root_path).await;

    let state = build_test_state(pool).await;
    let app = Router::new()
        .merge(api::routes(state.clone()))
        .with_state(state);
    (app, token)
}

// ============================================================================
// Tests
// ============================================================================

#[tokio::test]
async fn relocate_moves_root_without_reconcile_by_default() {
    let old_dir = TempDir::new().unwrap();
    let new_dir = TempDir::new().unwrap();
    let new_path = new_dir.path().to_str().unwrap();

    let (app, token) = setup(old_dir.path().to_str().unwrap()).await;

    let resp = app
        .oneshot(post_json(
            "/projects/relocate-proj/relocate",
            &token,
            json!({ "new_root_path": new_path }),
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = extract_json(resp).await;

    // root_path reflects the new location. The handler normalises `.`/`..` but
    // does NOT resolve symlinks, so the stored path equals the passed path
    // verbatim (important on macOS where temp dirs live under a symlinked
    // /var/folders). Relocation is metadata-only by default: no job is queued.
    let reported_root = body["project"]["root_path"].as_str().unwrap();
    assert_eq!(reported_root, new_path, "root_path should be the new directory");
    assert!(
        body.get("job_id").map(Value::is_null).unwrap_or(true),
        "default relocate must not queue a job, got: {body:?}"
    );
}

#[tokio::test]
async fn relocate_with_reindex_true_queues_reconcile() {
    let old_dir = TempDir::new().unwrap();
    let new_dir = TempDir::new().unwrap();
    let new_path = new_dir.path().to_str().unwrap();

    let (app, token) = setup(old_dir.path().to_str().unwrap()).await;

    let resp = app
        .oneshot(post_json(
            "/projects/relocate-proj/relocate",
            &token,
            json!({ "new_root_path": new_path, "reindex": true }),
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = extract_json(resp).await;

    // Opting in queues the incremental reconcile.
    assert_eq!(body["project"]["root_path"].as_str().unwrap(), new_path);
    assert!(
        body["job_id"].is_string(),
        "reindex=true should return a reconcile job_id, got: {body:?}"
    );
}

#[tokio::test]
async fn relocate_to_same_path_is_noop() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().to_str().unwrap();

    let (app, token) = setup(path).await;

    let resp = app
        .oneshot(post_json(
            "/projects/relocate-proj/relocate",
            &token,
            json!({ "new_root_path": path }),
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = extract_json(resp).await;
    // No job queued for a no-op move.
    assert!(
        body.get("job_id").map(Value::is_null).unwrap_or(true),
        "no job_id on a no-op relocate, got: {body:?}"
    );
}

#[tokio::test]
async fn relocate_to_missing_path_is_rejected() {
    let dir = TempDir::new().unwrap();
    let (app, token) = setup(dir.path().to_str().unwrap()).await;

    let resp = app
        .oneshot(post_json(
            "/projects/relocate-proj/relocate",
            &token,
            json!({ "new_root_path": "/definitely/does/not/exist/anywhere-12345" }),
        ))
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "a non-existent target path must be rejected"
    );
}

#[tokio::test]
async fn relocate_to_file_instead_of_dir_is_rejected() {
    let dir = TempDir::new().unwrap();
    let file_path = dir.path().join("a-file.txt");
    std::fs::write(&file_path, "not a dir").unwrap();

    let (app, token) = setup(dir.path().to_str().unwrap()).await;

    let resp = app
        .oneshot(post_json(
            "/projects/relocate-proj/relocate",
            &token,
            json!({ "new_root_path": file_path.to_str().unwrap() }),
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}
