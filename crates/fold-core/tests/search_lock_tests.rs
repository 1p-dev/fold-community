//! Tests for foreign-key index migrations and non-blocking search bookkeeping
//! under an active SQLite write lock.

mod common;

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::routing::post;
use axum::{Json, Router};
use fold_core::config::{EmbeddingConfig, EmbeddingProvider, LlmConfig};
use fold_core::db::{self, DbPool};
use fold_core::middleware::require_token;
use fold_core::services::{
    EmbeddingService, FoldStorageService, LlmService, MemoryService, QdrantService,
    VectorSearchResult,
};
use fold_core::AppState;
use fold_qdrant::QdrantConfig;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Connection, SqliteConnection};
use tempfile::NamedTempFile;
use tower::ServiceExt;

async fn open_wal_pool(path: &str, max_connections: u32, busy_timeout: Duration) -> DbPool {
    let options = SqliteConnectOptions::from_str(path)
        .expect("valid sqlite path")
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(busy_timeout)
        .foreign_keys(true);

    SqlitePoolOptions::new()
        .max_connections(max_connections)
        .min_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect_with(options)
        .await
        .expect("connect sqlite pool")
}

async fn open_locker_connection(path: &str) -> SqliteConnection {
    let options = SqliteConnectOptions::from_str(path)
        .expect("valid sqlite path")
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5))
        .foreign_keys(true);

    SqliteConnection::connect_with(&options)
        .await
        .expect("connect locker sqlite connection")
}

async fn start_mock_embeddings_server(
    tokens_per_call: i64,
) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().route(
        "/embeddings",
        post(move || async move {
            Json(json!({
                "data": [{
                    "embedding": vec![0.1_f32; 768],
                    "index": 0
                }],
                "usage": {
                    "prompt_tokens": tokens_per_call,
                    "total_tokens": tokens_per_call
                }
            }))
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock embeddings listener");
    let address = listener.local_addr().expect("listener local addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    (format!("http://{address}"), handle)
}

async fn start_failing_embeddings_server() -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().route(
        "/embeddings",
        post(|| async {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": { "message": "upstream provider error" } })),
            )
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind failing embeddings listener");
    let address = listener.local_addr().expect("listener local addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    (format!("http://{address}"), handle)
}

async fn seed_project_and_memories(pool: &DbPool, project_id: &str, project_slug: &str) {
    sqlx::query(
        "INSERT INTO projects (id, slug, name, provider, root_path)
         VALUES (?, ?, ?, 'local', '/tmp/search-lock-test')",
    )
    .bind(project_id)
    .bind(project_slug)
    .bind(project_slug)
    .execute(pool)
    .await
    .expect("insert project");

    for (id, title, content) in [
        ("mem-1", "First hit", "First searchable memory body"),
        ("mem-2", "Second hit", "Second searchable memory body"),
        ("mem-unreturned", "Other memory", "Not returned by vector search"),
    ] {
        sqlx::query(
            "INSERT INTO memories (id, project_id, type, source, title, content, content_storage)
             VALUES (?, ?, 'general', 'agent', ?, ?, 'sqlite')",
        )
        .bind(id)
        .bind(project_id)
        .bind(title)
        .bind(content)
        .execute(pool)
        .await
        .expect("insert memory");
    }
}

async fn index_columns(pool: &DbPool, index_name: &str) -> Vec<String> {
    let exists: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?",
    )
    .bind(index_name)
    .fetch_one(pool)
    .await
    .expect("query sqlite_master");

    if exists == 0 {
        return Vec::new();
    }

    let pragma = format!("PRAGMA index_info('{index_name}')");
    let rows: Vec<(i64, i64, String)> = sqlx::query_as(&pragma)
        .fetch_all(pool)
        .await
        .expect("pragma index_info");
    rows.into_iter().map(|(_, _, col)| col).collect()
}

async fn query_plan_uses_index(pool: &DbPool, query: &str, index_name: &str) -> bool {
    let explain = format!("EXPLAIN QUERY PLAN {query}");
    let rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(&explain)
        .fetch_all(pool)
        .await
        .expect("explain query plan");
    rows.iter().any(|(_, _, _, detail)| detail.contains(index_name))
}

#[tokio::test]
async fn migration_creates_git_memory_fk_indexes_on_fresh_and_existing_databases() {
    // Fresh database via initialize_schema
    let fresh_pool = db::init_pool(":memory:").await.expect("init fresh pool");
    db::initialize_schema(&fresh_pool)
        .await
        .expect("initialize fresh schema");

    assert_eq!(
        index_columns(&fresh_pool, "idx_git_commits_summary_memory").await,
        vec!["summary_memory_id".to_string()],
        "fresh schema must index git_commits(summary_memory_id)"
    );
    assert_eq!(
        index_columns(&fresh_pool, "idx_git_pull_requests_memory").await,
        vec!["memory_id".to_string()],
        "fresh schema must index git_pull_requests(memory_id)"
    );
    assert!(
        query_plan_uses_index(
            &fresh_pool,
            "SELECT id FROM git_commits WHERE summary_memory_id = 'm1'",
            "idx_git_commits_summary_memory",
        )
        .await,
        "git_commits FK lookup should use idx_git_commits_summary_memory"
    );
    assert!(
        query_plan_uses_index(
            &fresh_pool,
            "SELECT id FROM git_pull_requests WHERE memory_id = 'm1'",
            "idx_git_pull_requests_memory",
        )
        .await,
        "git_pull_requests FK lookup should use idx_git_pull_requests_memory"
    );

    // Existing database created before these indexes existed
    let legacy_pool = db::init_pool(":memory:").await.expect("init legacy pool");
    for statement in [
        "CREATE TABLE projects (id TEXT PRIMARY KEY, slug TEXT UNIQUE NOT NULL, name TEXT NOT NULL, provider TEXT NOT NULL DEFAULT 'local', root_path TEXT NOT NULL)",
        "CREATE TABLE memories (id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE)",
        "CREATE TABLE git_commits (
            id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            sha TEXT NOT NULL,
            message TEXT NOT NULL,
            committed_at TEXT NOT NULL,
            indexed_at TEXT NOT NULL DEFAULT (datetime('now')),
            summary_memory_id TEXT REFERENCES memories(id) ON DELETE SET NULL,
            UNIQUE(project_id, sha)
        )",
        "CREATE TABLE git_pull_requests (
            id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            number INTEGER NOT NULL,
            title TEXT NOT NULL,
            state TEXT NOT NULL,
            created_at TEXT NOT NULL,
            indexed_at TEXT NOT NULL DEFAULT (datetime('now')),
            memory_id TEXT REFERENCES memories(id) ON DELETE SET NULL,
            UNIQUE(project_id, number)
        )",
    ] {
        sqlx::query(statement)
            .execute(&legacy_pool)
            .await
            .expect("create legacy table");
    }

    assert!(
        index_columns(&legacy_pool, "idx_git_commits_summary_memory")
            .await
            .is_empty()
    );
    assert!(
        index_columns(&legacy_pool, "idx_git_pull_requests_memory")
            .await
            .is_empty()
    );

    db::initialize_schema(&legacy_pool)
        .await
        .expect("migrate legacy schema");

    assert_eq!(
        index_columns(&legacy_pool, "idx_git_commits_summary_memory").await,
        vec!["summary_memory_id".to_string()],
        "existing database must receive idx_git_commits_summary_memory on start"
    );
    assert_eq!(
        index_columns(&legacy_pool, "idx_git_pull_requests_memory").await,
        vec!["memory_id".to_string()],
        "existing database must receive idx_git_pull_requests_memory on start"
    );
}

#[tokio::test]
async fn search_returns_while_write_lock_held_and_updates_bookkeeping_after_unlock() {
    let temp_db = NamedTempFile::new().expect("create temp sqlite file");
    let db_path = temp_db.path().to_str().expect("utf8 temp path");

    // Match the low-memory pool cap (3 connections) so this also proves
    // background writes cannot saturate the pool and starve concurrent reads.
    let pool = open_wal_pool(db_path, 3, Duration::from_secs(5)).await;
    db::initialize_schema(&pool)
        .await
        .expect("initialize schema");
    seed_project_and_memories(&pool, "proj-lock", "proj-lock").await;

    let (base_url, embed_server) = start_mock_embeddings_server(7).await;
    let embeddings = Arc::new(
        EmbeddingService::new(
            pool.clone(),
            &EmbeddingConfig {
                providers: vec![EmbeddingProvider {
                    name: "openai".to_string(),
                    base_url,
                    model: "text-embedding-3-small".to_string(),
                    api_key: "test-key".to_string(),
                    priority: 1,
                    search_priority: Some(1),
                }],
                dimension: 768,
            },
        )
        .await
        .expect("init db-backed embeddings"),
    );

    let qdrant = Arc::new(
        QdrantService::new_with_stub_search(
            &QdrantConfig::new("http://127.0.0.1:1", "test_"),
            vec![
                VectorSearchResult {
                    id: "mem-1".to_string(),
                    score: 0.95,
                    payload: HashMap::new(),
                },
                VectorSearchResult {
                    id: "mem-2".to_string(),
                    score: 0.85,
                    payload: HashMap::new(),
                },
            ],
        )
        .expect("init stub qdrant"),
    );
    let llm = Arc::new(LlmService::from_config(&LlmConfig { providers: vec![] }));
    let memory_service = MemoryService::new(
        pool.clone(),
        qdrant,
        embeddings,
        llm,
        Arc::new(FoldStorageService::new()),
    );

    // Hold SQLite's exclusive write lock on a connection from the SAME
    // 3-connection pool (matching a live re-index worker).
    let mut locker = pool.acquire().await.expect("acquire writer from pool");
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *locker)
        .await
        .expect("acquire write lock");

    // Two sequential/overlapping searches while locked must both return
    // promptly without waiting on on_provider_used, record_scoped_usage, or
    // track_search_access.
    for _ in 0..2 {
        let results = tokio::time::timeout(
            Duration::from_millis(500),
            memory_service.search("proj-lock", "proj-lock", "search while locked", 10),
        )
        .await
        .expect("search must not stall on SQLite write lock")
        .expect("search should succeed while write lock is held");

        let ids: Vec<&str> = results.iter().map(|r| r.memory.id.as_str()).collect();
        assert_eq!(ids, vec!["mem-1", "mem-2"]);
    }

    // Release the write lock and verify all three background writes land.
    sqlx::query("COMMIT")
        .execute(&mut *locker)
        .await
        .expect("release write lock");
    drop(locker);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let (c1, la1): (i32, Option<String>) =
            sqlx::query_as("SELECT retrieval_count, last_accessed FROM memories WHERE id = 'mem-1'")
                .fetch_one(&pool)
                .await
                .expect("read mem-1");
        let (c2, la2): (i32, Option<String>) =
            sqlx::query_as("SELECT retrieval_count, last_accessed FROM memories WHERE id = 'mem-2'")
                .fetch_one(&pool)
                .await
                .expect("read mem-2");
        let provider_last_used: Option<String> = sqlx::query_scalar(
            "SELECT last_used_at FROM embedding_providers WHERE name = 'openai'",
        )
        .fetch_one(&pool)
        .await
        .expect("read embedding provider");
        let (usage_rows, usage_tokens): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(total_tokens), 0)
             FROM project_token_usage_events
             WHERE project_id = 'proj-lock'
               AND usage_kind = 'semantic'
               AND operation_kind = 'search'",
        )
        .fetch_one(&pool)
        .await
        .expect("read token usage");

        if c1 == 2
            && la1.is_some()
            && c2 == 2
            && la2.is_some()
            && provider_last_used.is_some()
            && usage_rows == 2
            && usage_tokens == 14
        {
            break;
        }

        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for background writes: mem-1=({c1}, {la1:?}), mem-2=({c2}, {la2:?}), provider_last_used={provider_last_used:?}, usage=({usage_rows}, {usage_tokens})"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Unreturned memory must not have its access tracking modified.
    let (unreturned_count, unreturned_last): (i32, Option<String>) = sqlx::query_as(
        "SELECT retrieval_count, last_accessed FROM memories WHERE id = 'mem-unreturned'",
    )
    .fetch_one(&pool)
    .await
    .expect("read unreturned memory");
    assert_eq!(unreturned_count, 0);
    assert!(unreturned_last.is_none());

    embed_server.abort();
}

#[tokio::test]
async fn search_usage_accounting_retries_past_busy_timeout_and_never_surfaces_db_errors() {
    let temp_db = NamedTempFile::new().expect("create temp sqlite file");
    let db_path = temp_db.path().to_str().expect("utf8 temp path");

    // Short busy_timeout (40ms) so holding the lock for 130ms forces initial
    // background attempts to hit SQLITE_BUSY. Search must still succeed
    // immediately, and search usage accounting must retry and persist once
    // the lock clears.
    let pool = open_wal_pool(db_path, 3, Duration::from_millis(40)).await;
    db::initialize_schema(&pool)
        .await
        .expect("initialize schema");
    seed_project_and_memories(&pool, "proj-retry", "proj-retry").await;

    let (base_url, embed_server) = start_mock_embeddings_server(11).await;
    let embeddings = Arc::new(
        EmbeddingService::new(
            pool.clone(),
            &EmbeddingConfig {
                providers: vec![EmbeddingProvider {
                    name: "openai".to_string(),
                    base_url,
                    model: "text-embedding-3-small".to_string(),
                    api_key: "test-key".to_string(),
                    priority: 1,
                    search_priority: Some(1),
                }],
                dimension: 768,
            },
        )
        .await
        .expect("init db-backed embeddings"),
    );

    let qdrant = Arc::new(
        QdrantService::new_with_stub_search(
            &QdrantConfig::new("http://127.0.0.1:1", "test_"),
            vec![VectorSearchResult {
                id: "mem-1".to_string(),
                score: 0.9,
                payload: HashMap::new(),
            }],
        )
        .expect("init stub qdrant"),
    );
    let llm = Arc::new(LlmService::from_config(&LlmConfig { providers: vec![] }));
    let memory_service = MemoryService::new(
        pool.clone(),
        qdrant,
        embeddings,
        llm,
        Arc::new(FoldStorageService::new()),
    );

    let mut locker = open_locker_connection(db_path).await;
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut locker)
        .await
        .expect("acquire write lock");

    let results = tokio::time::timeout(
        Duration::from_millis(500),
        memory_service.search("proj-retry", "proj-retry", "retry test", 10),
    )
    .await
    .expect("search must return immediately under write lock")
    .expect("background write errors must never surface to caller");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].memory.id, "mem-1");

    // Keep the write lock past the 40ms busy_timeout so the first usage write
    // attempt fails with SQLITE_BUSY before unlocking.
    tokio::time::sleep(Duration::from_millis(130)).await;
    sqlx::query("COMMIT")
        .execute(&mut locker)
        .await
        .expect("release write lock");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let (usage_rows, usage_tokens): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(total_tokens), 0)
             FROM project_token_usage_events
             WHERE project_id = 'proj-retry'
               AND usage_kind = 'semantic'
               AND operation_kind = 'search'",
        )
        .fetch_one(&pool)
        .await
        .expect("read retried token usage");

        if usage_rows == 1 && usage_tokens == 11 {
            break;
        }

        assert!(
            tokio::time::Instant::now() < deadline,
            "expected retried search usage row after lock release, got ({usage_rows}, {usage_tokens})"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    embed_server.abort();
}

#[tokio::test]
async fn concurrent_searches_through_require_token_do_not_starve_same_three_connection_pool() {
    let temp_db = NamedTempFile::new().expect("create temp sqlite file");
    let db_path = temp_db.path().to_str().expect("utf8 temp path");

    // Low-memory pool cap (3 connections): connection 1 holds the write lock
    // (re-index), at most connection 2 is held by the background write gate,
    // leaving connection 3 free for concurrent search reads and auth lookups.
    let pool = open_wal_pool(db_path, 3, Duration::from_secs(5)).await;
    db::initialize_schema(&pool)
        .await
        .expect("initialize schema");
    seed_project_and_memories(&pool, "proj-mw", "proj-mw").await;

    let raw_token = "fold_abcd1234_testsecretvalue";
    let token_hash = hex::encode(Sha256::digest(raw_token.as_bytes()));
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role)
         VALUES ('user-mw', 'local', 'sub-mw', 'mw@example.com', 'MW User', 'admin')",
    )
    .execute(&pool)
    .await
    .expect("insert user");
    sqlx::query(
        "INSERT INTO api_tokens (id, user_id, name, token_hash, token_prefix, project_ids)
         VALUES ('tok-mw', 'user-mw', 'mw-token', ?, 'abcd1234', '[]')",
    )
    .bind(&token_hash)
    .execute(&pool)
    .await
    .expect("insert api token");

    let mut state = common::build_test_state(pool.clone()).await;
    let (base_url, embed_server) = start_mock_embeddings_server(7).await;
    let embeddings = Arc::new(
        EmbeddingService::new(
            pool.clone(),
            &EmbeddingConfig {
                providers: vec![EmbeddingProvider {
                    name: "openai".to_string(),
                    base_url,
                    model: "text-embedding-3-small".to_string(),
                    api_key: "test-key".to_string(),
                    priority: 1,
                    search_priority: Some(1),
                }],
                dimension: 768,
            },
        )
        .await
        .expect("init db-backed embeddings"),
    );
    let qdrant = Arc::new(
        QdrantService::new_with_stub_search(
            &QdrantConfig::new("http://127.0.0.1:1", "test_"),
            vec![
                VectorSearchResult {
                    id: "mem-1".to_string(),
                    score: 0.95,
                    payload: HashMap::new(),
                },
                VectorSearchResult {
                    id: "mem-2".to_string(),
                    score: 0.85,
                    payload: HashMap::new(),
                },
            ],
        )
        .expect("init stub qdrant"),
    );
    let memory = MemoryService::new(
        pool.clone(),
        qdrant.clone(),
        embeddings.clone(),
        state.llm.clone(),
        state.fold_storage.clone(),
    );
    state.embeddings = embeddings;
    state.qdrant = qdrant;
    state.memory = memory;

    let app = Router::new()
        .route(
            "/search",
            post(|State(state): State<AppState>| async move {
                let results = state
                    .memory
                    .search("proj-mw", "proj-mw", "concurrent search", 10)
                    .await
                    .expect("search should succeed");
                let ids: Vec<String> = results.into_iter().map(|r| r.memory.id).collect();
                Json(json!({ "ids": ids }))
            }),
        )
        .layer(from_fn_with_state(state.clone(), require_token))
        .with_state(state);

    // Hold SQLite's write lock on connection 1 of the SAME 3-connection pool.
    let mut locker = pool.acquire().await.expect("acquire writer from same pool");
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *locker)
        .await
        .expect("hold write lock on pool connection");

    // Fire 4 concurrent requests through require_token while locked.
    // Without gating require_token's last_used write, spawned writes occupy
    // the remaining pool connections and stall concurrent SELECTs at pool.acquire().
    let requests = (0..4).map(|_| {
        let router = app.clone();
        async move {
            let req = Request::builder()
                .method("POST")
                .uri("/search")
                .header("Authorization", format!("Bearer {raw_token}"))
                .body(Body::empty())
                .expect("build request");
            let resp = router.oneshot(req).await.expect("router response");
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .expect("read body");
            let body: serde_json::Value = serde_json::from_slice(&bytes).expect("parse json");
            assert_eq!(body["ids"], json!(["mem-1", "mem-2"]));
        }
    });

    tokio::time::timeout(
        Duration::from_millis(800),
        futures::future::join_all(requests),
    )
    .await
    .expect("concurrent require_token searches must not starve the 3-connection pool");

    sqlx::query("COMMIT")
        .execute(&mut *locker)
        .await
        .expect("release write lock");
    drop(locker);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let (c1, c2): (i32, i32) = (
            sqlx::query_scalar("SELECT retrieval_count FROM memories WHERE id = 'mem-1'")
                .fetch_one(&pool)
                .await
                .expect("read mem-1"),
            sqlx::query_scalar("SELECT retrieval_count FROM memories WHERE id = 'mem-2'")
                .fetch_one(&pool)
                .await
                .expect("read mem-2"),
        );
        let (usage_rows, usage_tokens): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(total_tokens), 0)
             FROM project_token_usage_events
             WHERE project_id = 'proj-mw'
               AND usage_kind = 'semantic'
               AND operation_kind = 'search'",
        )
        .fetch_one(&pool)
        .await
        .expect("read usage");

        if c1 == 4 && c2 == 4 && usage_rows == 4 && usage_tokens == 28 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for queued writes: c1={c1}, c2={c2}, usage=({usage_rows}, {usage_tokens})"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // With the lock released and gate idle, a normal request updates api_tokens.last_used.
    let req = Request::builder()
        .method("POST")
        .uri("/search")
        .header("Authorization", format!("Bearer {raw_token}"))
        .body(Body::empty())
        .expect("build unlocked request");
    let resp = app.clone().oneshot(req).await.expect("unlocked response");
    assert_eq!(resp.status(), StatusCode::OK);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let last_used: Option<String> =
            sqlx::query_scalar("SELECT last_used FROM api_tokens WHERE id = 'tok-mw'")
                .fetch_one(&pool)
                .await
                .expect("read token last_used");
        if last_used.is_some() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected api_tokens.last_used to update when gate is idle"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    embed_server.abort();
}

#[tokio::test]
async fn provider_error_fallback_does_not_stall_search_under_write_lock() {
    let temp_db = NamedTempFile::new().expect("create temp sqlite file");
    let db_path = temp_db.path().to_str().expect("utf8 temp path");

    let pool = open_wal_pool(db_path, 3, Duration::from_secs(5)).await;
    db::initialize_schema(&pool)
        .await
        .expect("initialize schema");
    seed_project_and_memories(&pool, "proj-err", "proj-err").await;

    let (bad_url, bad_server) = start_failing_embeddings_server().await;
    let (good_url, good_server) = start_mock_embeddings_server(9).await;

    let embeddings = Arc::new(
        EmbeddingService::new(
            pool.clone(),
            &EmbeddingConfig {
                providers: vec![
                    EmbeddingProvider {
                        name: "openai".to_string(),
                        base_url: bad_url,
                        model: "text-embedding-3-small".to_string(),
                        api_key: "test-key".to_string(),
                        priority: 1,
                        search_priority: Some(1),
                    },
                    EmbeddingProvider {
                        name: "openrouter".to_string(),
                        base_url: good_url,
                        model: "text-embedding-3-small".to_string(),
                        api_key: "test-key".to_string(),
                        priority: 2,
                        search_priority: Some(2),
                    },
                ],
                dimension: 768,
            },
        )
        .await
        .expect("init dual-provider embeddings"),
    );

    let qdrant = Arc::new(
        QdrantService::new_with_stub_search(
            &QdrantConfig::new("http://127.0.0.1:1", "test_"),
            vec![VectorSearchResult {
                id: "mem-1".to_string(),
                score: 0.9,
                payload: HashMap::new(),
            }],
        )
        .expect("init stub qdrant"),
    );
    let llm = Arc::new(LlmService::from_config(&LlmConfig { providers: vec![] }));
    let memory_service = MemoryService::new(
        pool.clone(),
        qdrant,
        embeddings,
        llm,
        Arc::new(FoldStorageService::new()),
    );

    // Hold SQLite's write lock on connection 1 of the SAME 3-connection pool.
    let mut locker = pool.acquire().await.expect("acquire writer from same pool");
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *locker)
        .await
        .expect("hold write lock");

    // Primary provider fails (500) -> on_provider_error must not block fallback
    // to the secondary provider on SQLite's write lock.
    let results = tokio::time::timeout(
        Duration::from_millis(800),
        memory_service.search("proj-err", "proj-err", "fallback query", 10),
    )
    .await
    .expect("provider error recording must not stall search fallback under write lock")
    .expect("search should fall back to healthy provider");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].memory.id, "mem-1");

    sqlx::query("COMMIT")
        .execute(&mut *locker)
        .await
        .expect("release write lock");
    drop(locker);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let (error_count, last_error): (i32, Option<String>) = sqlx::query_as(
            "SELECT error_count, last_error FROM embedding_providers WHERE name = 'openai'",
        )
        .fetch_one(&pool)
        .await
        .expect("read failing provider row");
        if error_count >= 1 && last_error.is_some() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected failing provider error to persist after unlock, got ({error_count}, {last_error:?})"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    bad_server.abort();
    good_server.abort();
}
