//! Integration tests verifying that API tokens cannot link external OAuth
//! accounts (GitHub or GitLab):
//! - `GET /auth/connect/:provider` refuses `?token=` and `Authorization` headers
//!   with 403 Forbidden (for admin, member, viewer, and scoped tokens), never
//!   falls back to a session cookie when token credentials are presented, and
//!   creates no `oauth_states` row
//! - `GET /auth/connect/:provider` succeeds with a signed-in browser session
//!   cookie (`fold_session`) for both admin and non-admin users, and refuses
//!   missing or expired sessions with 401 Unauthorized
//! - MCP `connect_account` is absent from `tools/list` and refused with
//!   JSON-RPC `METHOD_NOT_FOUND` (-32601) on `tools/call`, without exposing any
//!   token or connect URL

mod common;

use axum::http::header::{AUTHORIZATION, COOKIE, LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum_extra::extract::CookieJar;
use chrono::{Duration, Utc};
use fold_core::api::auth::{connect_redirect_with_config, ConnectQuery};
use fold_core::config::{
    AuthConfig, Config, DatabaseConfig, EmbeddingConfig, IndexingConfig, JobHistoryConfig,
    LlmConfig, QdrantConfig, ServerConfig, SessionConfig, StorageConfig,
};
use fold_core::Error;
use serde_json::{json, Value};

fn test_config_with_github_and_gitlab() -> Config {
    let vars = vec![
        (
            "AUTH_PROVIDER_GITHUB_TYPE".to_string(),
            "github".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITHUB_CLIENT_ID".to_string(),
            "test-gh-client-id".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITHUB_CLIENT_SECRET".to_string(),
            "test-gh-client-secret".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITHUB_ENABLED".to_string(),
            "true".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITLAB_TYPE".to_string(),
            "gitlab".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITLAB_CLIENT_ID".to_string(),
            "test-gl-client-id".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITLAB_CLIENT_SECRET".to_string(),
            "test-gl-client-secret".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITLAB_ENABLED".to_string(),
            "true".to_string(),
        ),
    ];
    let providers = Config::parse_auth_providers_from_iter(vars);

    Config {
        server: ServerConfig {
            host: "127.0.0.1".to_string(),
            port: 8765,
            public_url: "http://localhost:8765".to_string(),
            tls_cert_path: None,
            tls_key_path: None,
        },
        database: DatabaseConfig {
            path: ":memory:".to_string(),
        },
        qdrant: QdrantConfig {
            url: "http://localhost:6334".to_string(),
            collection_prefix: "test_".to_string(),
        },
        embedding: EmbeddingConfig {
            providers: vec![],
            dimension: 768,
        },
        auth: AuthConfig {
            providers,
            bootstrap_token: None,
            admin_api_key: None,
        },
        llm: LlmConfig { providers: vec![] },
        llm_request_timeout_secs: 120,
        session: SessionConfig {
            secret: "test-session-secret".to_string(),
            max_age_seconds: 3600,
        },
        storage: StorageConfig {
            attachments_path: "/tmp/attachments".to_string(),
            summaries_path: "/tmp/summaries".to_string(),
            max_attachment_size: 1024,
            fold_path: "fold".to_string(),
            repos_path: "/tmp/repos".to_string(),
        },
        indexing: IndexingConfig {
            concurrency_limit: 4,
            max_concurrent_indexing: 2,
            file_watcher_enabled: false,
            chunk_summary_concurrency: 6,
            chunk_summary_concurrency_explicit: false,
            chunk_summary_batch: 7,
            min_file_chars: 20,
            max_file_bytes: 25 * 1024 * 1024,
            max_chunk_bytes: 16_000,
        },
        job_history: JobHistoryConfig {
            retention_days: None,
            failed_retention_days: None,
        },
    }
}

fn jar_with_session(session_id: &str) -> CookieJar {
    let mut headers = HeaderMap::new();
    headers.insert(
        COOKIE,
        HeaderValue::from_str(&format!("fold_session={session_id}")).unwrap(),
    );
    CookieJar::from_headers(&headers)
}

async fn insert_session(
    pool: &fold_core::db::DbPool,
    session_id: &str,
    user_id: &str,
    expires_in: Duration,
) {
    let expires = (Utc::now() + expires_in).to_rfc3339();
    sqlx::query("INSERT INTO sessions (id, user_id, expires_at) VALUES (?, ?, ?)")
        .bind(session_id)
        .bind(user_id)
        .bind(expires)
        .execute(pool)
        .await
        .expect("insert session");
}

#[tokio::test]
async fn connect_endpoint_refuses_api_tokens_via_query_and_bearer() {
    let (server, pool) = common::build_test_app().await;
    let project_id =
        common::create_test_project(&pool, "connect-sec-proj", "Connect Security Project").await;

    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES
            ('u-connect-member', 'local', 'u-connect-member', 'member@example.com', 'Member User', 'member', datetime('now')),
            ('u-connect-viewer', 'local', 'u-connect-viewer', 'viewer@example.com', 'Viewer User', 'member', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();
    fold_core::db::add_project_member(&pool, &project_id, "u-connect-viewer", "viewer", None)
        .await
        .unwrap();

    let admin_token = common::create_test_token(&pool, "test-user", None).await;
    let scoped_json = serde_json::to_string(&vec![project_id]).unwrap();
    let scoped_admin_token =
        common::create_test_token(&pool, "test-user", Some(&scoped_json)).await;
    let member_token = common::create_test_token(&pool, "u-connect-member", None).await;
    let viewer_token = common::create_test_token(&pool, "u-connect-viewer", None).await;

    insert_session(&pool, "sess-connect-admin", "test-user", Duration::days(1)).await;
    insert_session(
        &pool,
        "sess-connect-expired",
        "test-user",
        Duration::minutes(-5),
    )
    .await;
    let admin_cookie = HeaderValue::from_static("fold_session=sess-connect-admin");
    let expired_cookie = HeaderValue::from_static("fold_session=sess-connect-expired");

    // Query ?token= must be refused with 403 for all token types (admin, scoped, member, viewer),
    // including when ?install=true is requested.
    for (provider, token) in [
        ("github", admin_token.as_str()),
        ("gitlab", admin_token.as_str()),
        ("github", scoped_admin_token.as_str()),
        ("github", member_token.as_str()),
        ("gitlab", viewer_token.as_str()),
    ] {
        let resp = server
            .get(&format!("/auth/connect/{provider}"))
            .add_query_param("token", token)
            .await;
        assert_eq!(
            resp.status_code(),
            StatusCode::FORBIDDEN,
            "expected 403 for /auth/connect/{provider}?token=..."
        );
    }

    let install_query_token = server
        .get("/auth/connect/github")
        .add_query_param("install", "true")
        .add_query_param("token", admin_token.as_str())
        .add_header(COOKIE, admin_cookie.clone())
        .await;
    assert_eq!(install_query_token.status_code(), StatusCode::FORBIDDEN);

    let install_bearer = server
        .get("/auth/connect/github")
        .add_query_param("install", "true")
        .add_header(AUTHORIZATION, common::bearer_auth(&member_token))
        .add_header(COOKIE, admin_cookie.clone())
        .await;
    assert_eq!(install_bearer.status_code(), StatusCode::FORBIDDEN);

    let install_anon = server
        .get("/auth/connect/github")
        .add_query_param("install", "true")
        .await;
    assert_eq!(install_anon.status_code(), StatusCode::UNAUTHORIZED);

    // Query ?token= alongside a valid browser session cookie must not fall back to the cookie.
    let spliced_query = server
        .get("/auth/connect/github")
        .add_query_param("token", admin_token.as_str())
        .add_header(COOKIE, admin_cookie.clone())
        .await;
    assert_eq!(spliced_query.status_code(), StatusCode::FORBIDDEN);

    let empty_token_query = server
        .get("/auth/connect/github")
        .add_query_param("token", "")
        .add_header(COOKIE, admin_cookie.clone())
        .await;
    assert_eq!(empty_token_query.status_code(), StatusCode::FORBIDDEN);

    // Authorization header must be refused with 403 (with or without a session cookie).
    let bearer_admin = server
        .get("/auth/connect/github")
        .add_header(AUTHORIZATION, common::bearer_auth(&admin_token))
        .await;
    assert_eq!(bearer_admin.status_code(), StatusCode::FORBIDDEN);

    let bearer_member = server
        .get("/auth/connect/gitlab")
        .add_header(AUTHORIZATION, common::bearer_auth(&member_token))
        .await;
    assert_eq!(bearer_member.status_code(), StatusCode::FORBIDDEN);

    let spliced_bearer = server
        .get("/auth/connect/github")
        .add_header(AUTHORIZATION, common::bearer_auth(&member_token))
        .add_header(COOKIE, admin_cookie)
        .await;
    assert_eq!(spliced_bearer.status_code(), StatusCode::FORBIDDEN);

    // Missing or expired session cookie without token returns 401 Unauthorized.
    let anon = server.get("/auth/connect/github").await;
    assert_eq!(anon.status_code(), StatusCode::UNAUTHORIZED);

    let expired = server
        .get("/auth/connect/github")
        .add_header(COOKIE, expired_cookie)
        .await;
    assert_eq!(expired.status_code(), StatusCode::UNAUTHORIZED);

    // Confirm no OAuth connect state rows were created by any refused call.
    let (state_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM oauth_states")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state_count, 0);
}

#[tokio::test]
async fn connect_redirect_with_config_allows_session_cookie_and_refuses_query_token() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let config = test_config_with_github_and_gitlab();

    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES
            ('u-cfg-admin', 'local', 'u-cfg-admin', 'admin@example.com', 'Admin', 'admin', datetime('now')),
            ('u-cfg-member', 'local', 'u-cfg-member', 'member@example.com', 'Member', 'member', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    let admin_token = common::create_test_token(&pool, "u-cfg-admin", None).await;
    let member_token = common::create_test_token(&pool, "u-cfg-member", None).await;

    // Seed both RFC 3339 and SQLite naive timestamp session formats.
    insert_session(&pool, "sess-cfg-admin", "u-cfg-admin", Duration::days(1)).await;
    sqlx::query(
        "INSERT INTO sessions (id, user_id, expires_at) VALUES ('sess-cfg-member', 'u-cfg-member', datetime('now', '+1 day'))",
    )
    .execute(&pool)
    .await
    .unwrap();

    // Valid API tokens in ConnectQuery must be refused for both GitHub and GitLab,
    // even when providers are enabled and even alongside a valid session cookie.
    for (provider, token, jar) in [
        ("github", admin_token.as_str(), CookieJar::new()),
        ("gitlab", admin_token.as_str(), CookieJar::new()),
        ("github", member_token.as_str(), CookieJar::new()),
        ("gitlab", member_token.as_str(), CookieJar::new()),
        (
            "github",
            admin_token.as_str(),
            jar_with_session("sess-cfg-admin"),
        ),
    ] {
        let err = connect_redirect_with_config(
            state.clone(),
            jar,
            provider.to_string(),
            ConnectQuery {
                token: Some(token.to_string()),
                install: false,
            },
            &config,
        )
        .await
        .expect_err("API token must be refused on connect_redirect");
        assert!(
            matches!(err, Error::PermissionDenied(_)),
            "expected PermissionDenied for {provider}, got {err:?}"
        );
        assert_eq!(err.status_code(), StatusCode::FORBIDDEN);
    }

    let (before_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM oauth_states")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(before_count, 0);

    // Valid browser session cookies without ?token= succeed for both admin and member
    // across GitHub and GitLab.
    let gh_admin_resp = connect_redirect_with_config(
        state.clone(),
        jar_with_session("sess-cfg-admin"),
        "github".to_string(),
        ConnectQuery {
            token: None,
            install: false,
        },
        &config,
    )
    .await
    .expect("admin session cookie must succeed for GitHub connect");
    assert_eq!(gh_admin_resp.status(), StatusCode::TEMPORARY_REDIRECT);
    let gh_loc = gh_admin_resp
        .headers()
        .get(LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(gh_loc.starts_with("https://github.com/login/oauth/authorize?"));
    assert!(gh_admin_resp.headers().get(SET_COOKIE).is_some());

    let gl_member_resp = connect_redirect_with_config(
        state,
        jar_with_session("sess-cfg-member"),
        "gitlab".to_string(),
        ConnectQuery {
            token: None,
            install: false,
        },
        &config,
    )
    .await
    .expect("member session cookie must succeed for GitLab connect");
    assert_eq!(gl_member_resp.status(), StatusCode::TEMPORARY_REDIRECT);
    let gl_loc = gl_member_resp
        .headers()
        .get(LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(gl_loc.starts_with("https://gitlab.com/oauth/authorize?"));
    assert!(gl_member_resp.headers().get(SET_COOKIE).is_some());

    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT provider, connect_user_id FROM oauth_states ORDER BY provider")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        vec![
            ("github".to_string(), Some("u-cfg-admin".to_string())),
            ("gitlab".to_string(), Some("u-cfg-member".to_string())),
        ]
    );
}

#[tokio::test]
async fn mcp_connect_account_not_listed_and_refused() {
    let (server, pool) = common::build_test_app().await;
    let project_id = common::create_test_project(&pool, "mcp-conn-proj", "MCP Conn Project").await;

    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES ('u-mcp-member', 'local', 'u-mcp-member', 'mcpmember@example.com', 'MCP Member', 'member', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    let admin_token = common::create_test_token(&pool, "test-user", None).await;
    let member_token = common::create_test_token(&pool, "u-mcp-member", None).await;
    let scoped_json = serde_json::to_string(&vec![project_id]).unwrap();
    let scoped_token = common::create_test_token(&pool, "test-user", Some(&scoped_json)).await;

    for (label, token, expect_list_connections) in [
        ("admin", admin_token.as_str(), true),
        ("member", member_token.as_str(), true),
        ("scoped", scoped_token.as_str(), false),
    ] {
        // tools/list must never advertise connect_account.
        let list_resp = server
            .post("/mcp")
            .add_header(AUTHORIZATION, common::bearer_auth(token))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list",
                "params": {}
            }))
            .await;
        assert_eq!(
            list_resp.status_code(),
            StatusCode::OK,
            "{label} tools/list"
        );
        let list_body: Value = list_resp.json();
        let tool_names: Vec<&str> = list_body["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(
            !tool_names.contains(&"connect_account"),
            "{label}: connect_account must not appear in tools/list"
        );
        assert_eq!(
            tool_names.contains(&"list_connections"),
            expect_list_connections,
            "{label}: list_connections visibility must stay intact"
        );

        // tools/call for connect_account must be refused with METHOD_NOT_FOUND (-32601)
        // and must never echo the raw token or a connect URL.
        for provider in ["github", "gitlab"] {
            let call_resp = server
                .post("/mcp")
                .add_header(AUTHORIZATION, common::bearer_auth(token))
                .json(&json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "connect_account",
                        "arguments": { "provider": provider }
                    }
                }))
                .await;
            assert_eq!(
                call_resp.status_code(),
                StatusCode::OK,
                "{label} {provider}"
            );
            let call_body: Value = call_resp.json();
            assert!(
                call_body["result"].is_null(),
                "{label} {provider}: connect_account must not return a result"
            );
            assert_eq!(
                call_body["error"]["code"], -32601,
                "{label} {provider}: expected METHOD_NOT_FOUND (-32601), got {call_body}"
            );
            let serialized = call_body.to_string();
            assert!(
                !serialized.contains(token),
                "{label} {provider}: response must never leak raw token"
            );
            assert!(
                !serialized.contains("/auth/connect/"),
                "{label} {provider}: response must not return a connect URL"
            );
        }
    }

    // Confirm list_connections still works for unscoped tokens.
    let list_conn_resp = server
        .post("/mcp")
        .add_header(AUTHORIZATION, common::bearer_auth(&admin_token))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "list_connections",
                "arguments": {}
            }
        }))
        .await;
    assert_eq!(list_conn_resp.status_code(), StatusCode::OK);
    let list_conn_body: Value = list_conn_resp.json();
    assert!(
        list_conn_body["error"].is_null(),
        "list_connections must remain functional: {list_conn_body}"
    );
}
