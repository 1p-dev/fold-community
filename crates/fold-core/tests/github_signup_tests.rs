//! Integration tests for T-b82d753e0357:
//! - GitHub OAuth sign-in refuses new users by default (`allow_new_users = false`)
//! - New GitHub users are allowed when `AUTH_PROVIDER_GITHUB_ALLOW_NEW_USERS=true`
//! - Existing users and users with a connected GitHub account keep signing in either way
//! - OAuth callback honours `AUTH_PROVIDER_GITHUB_ENABLED=false` (rejects in-flight state)
//! - GitHub token refresh does not depend on `enabled` or `allow_new_users`

mod common;

use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{Duration, Utc};
use fold_core::api::auth::{
    oauth_callback_with_config, OAuthCallbackQuery, OAuthEndpointOverrides,
};
use fold_core::config::{
    AuthConfig, Config, DatabaseConfig, EmbeddingConfig, IndexingConfig, LlmConfig, QdrantConfig,
    ServerConfig, SessionConfig, StorageConfig,
};
use fold_core::db::{self, CreateConnectedAccount};
use fold_core::services::get_valid_token_with_config;
use fold_core::Error;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::net::TcpListener;

struct MockGitHubServer {
    base_url: String,
    token_url: String,
    userinfo_url: String,
    token_hits: Arc<AtomicUsize>,
    _handle: tokio::task::JoinHandle<()>,
}

async fn start_mock_github(
    github_user_id: i64,
    login: &'static str,
    email: &'static str,
) -> MockGitHubServer {
    let token_hits = Arc::new(AtomicUsize::new(0));
    let gh_hits = token_hits.clone();
    let gl_hits = token_hits.clone();

    let app = Router::new()
        .route(
            "/login/oauth/access_token",
            post(move || {
                let hits = gh_hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "access_token": "test-refreshed-access-token",
                        "refresh_token": "test-refreshed-refresh-token",
                        "expires_in": 28800,
                        "refresh_token_expires_in": 15811200,
                        "token_type": "bearer"
                    }))
                }
            }),
        )
        .route(
            "/user",
            get(move || async move {
                Json(json!({
                    "id": github_user_id,
                    "login": login,
                    "email": email,
                    "name": "Test GitHub User",
                    "avatar_url": "https://avatars.example.com/u/1"
                }))
            }),
        )
        .route(
            "/oauth/token",
            post(move || {
                let hits = gl_hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "access_token": "test-gitlab-access-token",
                        "token_type": "bearer",
                        "expires_in": 7200
                    }))
                }
            }),
        )
        .route(
            "/api/v4/user",
            get(move || async move {
                Json(json!({
                    "id": github_user_id,
                    "username": login,
                    "email": email,
                    "name": "Test GitLab User",
                    "avatar_url": "https://avatars.example.com/u/1"
                }))
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock GitHub listener");
    let addr = listener.local_addr().expect("mock listener local_addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let base_url = format!("http://{}", addr);
    MockGitHubServer {
        token_url: format!("{}/login/oauth/access_token", base_url),
        userinfo_url: format!("{}/user", base_url),
        base_url,
        token_hits,
        _handle: handle,
    }
}

fn test_config_with_vars(vars: Vec<(String, String)>) -> Config {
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
            chunk_summary_batch: 7,
            min_file_chars: 20,
            max_file_bytes: 25 * 1024 * 1024,
            max_chunk_bytes: 16_000,
        },
    }
}

fn test_config_with_github(enabled: Option<&str>, allow_new_users: Option<&str>) -> Config {
    let mut vars = vec![
        ("AUTH_PROVIDER_GITHUB_TYPE".to_string(), "github".to_string()),
        (
            "AUTH_PROVIDER_GITHUB_CLIENT_ID".to_string(),
            "test-client-id".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITHUB_CLIENT_SECRET".to_string(),
            "test-client-secret".to_string(),
        ),
    ];
    if let Some(v) = enabled {
        vars.push(("AUTH_PROVIDER_GITHUB_ENABLED".to_string(), v.to_string()));
    }
    if let Some(v) = allow_new_users {
        vars.push((
            "AUTH_PROVIDER_GITHUB_ALLOW_NEW_USERS".to_string(),
            v.to_string(),
        ));
    }

    test_config_with_vars(vars)
}

async fn insert_oauth_state_for_provider(
    pool: &db::DbPool,
    provider: &str,
    state_token: &str,
    connect_user_id: Option<&str>,
) {
    let now = Utc::now();
    let expires = now + Duration::minutes(10);
    sqlx::query(
        r#"
        INSERT INTO oauth_states (id, state, provider, connect_user_id, created_at, expires_at)
        VALUES (?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(state_token)
    .bind(provider)
    .bind(connect_user_id)
    .bind(now.to_rfc3339())
    .bind(expires.to_rfc3339())
    .execute(pool)
    .await
    .expect("insert oauth_state");
}

async fn insert_oauth_state(pool: &db::DbPool, state_token: &str, connect_user_id: Option<&str>) {
    insert_oauth_state_for_provider(pool, "github", state_token, connect_user_id).await;
}

fn callback_query(state_token: &str) -> OAuthCallbackQuery {
    OAuthCallbackQuery {
        code: Some("test-oauth-code".to_string()),
        state: Some(state_token.to_string()),
        error: None,
        error_description: None,
        installation_id: None,
        setup_action: None,
    }
}

#[tokio::test]
async fn new_github_user_refused_by_default() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99001, "stranger", "stranger@example.com").await;
    let config = test_config_with_github(Some("true"), None);
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    insert_oauth_state(&pool, "state-new-default", None).await;

    let result = oauth_callback_with_config(
        state,
        CookieJar::new(),
        "github".to_string(),
        callback_query("state-new-default"),
        &config,
        Some(&endpoints),
    )
    .await;

    let err = result.expect_err("new GitHub user must be refused by default");
    assert_eq!(err.status_code(), StatusCode::FORBIDDEN);
    match err {
        Error::PermissionDenied(msg) => {
            assert!(
                msg.contains("AUTH_PROVIDER_GITHUB_ALLOW_NEW_USERS=true"),
                "expected clear operator hint in message, got: {msg}"
            );
        }
        other => panic!("expected Error::PermissionDenied, got {other:?}"),
    }

    let (user_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (session_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (conn_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM connected_accounts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(user_count, 0, "no user row may be created on refusal");
    assert_eq!(session_count, 0, "no session row may be created on refusal");
    assert_eq!(
        conn_count, 0,
        "no connected_accounts row may be created on refusal"
    );
}

#[tokio::test]
async fn new_github_user_allowed_when_setting_enabled() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99002, "newcomer", "newcomer@example.com").await;
    let config = test_config_with_github(Some("true"), Some("true"));
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    insert_oauth_state(&pool, "state-new-allowed", None).await;

    let response = oauth_callback_with_config(
        state,
        CookieJar::new(),
        "github".to_string(),
        callback_query("state-new-allowed"),
        &config,
        Some(&endpoints),
    )
    .await
    .expect("new GitHub user should be allowed when allow_new_users=true");

    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);

    let (user_count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM users WHERE provider = 'github' AND subject = '99002'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let (session_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(user_count, 1);
    assert_eq!(session_count, 1);
}

#[tokio::test]
async fn existing_github_user_allowed_when_allow_new_users_disabled() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99003, "existing-gh", "existing-gh@example.com").await;
    let config = test_config_with_github(Some("true"), None);
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES ('u-existing-gh', 'github', '99003', 'old@example.com', 'Old Name', 'member', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    insert_oauth_state(&pool, "state-existing-gh", None).await;

    let response = oauth_callback_with_config(
        state,
        CookieJar::new(),
        "github".to_string(),
        callback_query("state-existing-gh"),
        &config,
        Some(&endpoints),
    )
    .await
    .expect("existing GitHub user must still be allowed to sign in");

    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);

    let (session_user_id,): (String,) = sqlx::query_as("SELECT user_id FROM sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(session_user_id, "u-existing-gh");
}

#[tokio::test]
async fn existing_user_with_connected_github_account_allowed_when_allow_new_users_disabled() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99004, "linked-admin", "linked-admin@example.com").await;
    let config = test_config_with_github(Some("true"), None);
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    // Existing admin created via bootstrap/local provider, not GitHub
    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES ('u-local-admin', 'local', 'bootstrap-admin', 'admin@example.com', 'Admin', 'admin', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    db::create_or_update_connected_account(
        &pool,
        CreateConnectedAccount {
            id: "conn-1".to_string(),
            user_id: "u-local-admin".to_string(),
            provider: "github".to_string(),
            provider_user_id: "99004".to_string(),
            provider_username: "linked-admin".to_string(),
            access_token: "test-old-access-token".to_string(),
            refresh_token: None,
            token_expires_at: None,
            refresh_token_expires_at: None,
            installation_id: None,
            scopes: None,
        },
    )
    .await
    .unwrap();

    insert_oauth_state(&pool, "state-connected-admin", None).await;

    let response = oauth_callback_with_config(
        state,
        CookieJar::new(),
        "github".to_string(),
        callback_query("state-connected-admin"),
        &config,
        Some(&endpoints),
    )
    .await
    .expect("existing user with connected GitHub account must keep signing in");

    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);

    let (user_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (session_user_id,): (String,) = sqlx::query_as("SELECT user_id FROM sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(user_count, 1, "must not create a duplicate user row");
    assert_eq!(session_user_id, "u-local-admin");
}

#[tokio::test]
async fn ambiguous_connected_github_account_fails_closed() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99005, "shared-gh", "shared-gh@example.com").await;
    let config = test_config_with_github(Some("true"), None);
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    for uid in ["u-one", "u-two"] {
        sqlx::query(
            r#"
            INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
            VALUES (?, 'local', ?, 'u@example.com', 'User', 'member', datetime('now'))
            "#,
        )
        .bind(uid)
        .bind(uid)
        .execute(&pool)
        .await
        .unwrap();

        db::create_or_update_connected_account(
            &pool,
            CreateConnectedAccount {
                id: format!("conn-{}", uid),
                user_id: uid.to_string(),
                provider: "github".to_string(),
                provider_user_id: "99005".to_string(),
                provider_username: "shared-gh".to_string(),
                access_token: "test-old-access-token".to_string(),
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

    insert_oauth_state(&pool, "state-ambiguous", None).await;

    let err = oauth_callback_with_config(
        state,
        CookieJar::new(),
        "github".to_string(),
        callback_query("state-ambiguous"),
        &config,
        Some(&endpoints),
    )
    .await
    .expect_err("ambiguous connected accounts must fail closed");

    assert_eq!(err.status_code(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn connect_flow_for_existing_logged_in_user_allowed_when_allow_new_users_disabled() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99006, "connect-me", "connect-me@example.com").await;
    let config = test_config_with_github(Some("true"), None);
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES ('u-connect', 'local', 'u-connect', 'u@example.com', 'User', 'admin', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    insert_oauth_state(&pool, "state-connect-flow", Some("u-connect")).await;

    let response = oauth_callback_with_config(
        state,
        CookieJar::new(),
        "github".to_string(),
        callback_query("state-connect-flow"),
        &config,
        Some(&endpoints),
    )
    .await
    .expect("connect account flow for logged-in user must stay allowed");

    assert_eq!(response.status(), StatusCode::OK);
    let accounts = db::list_user_connected_accounts(&pool, "u-connect")
        .await
        .unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].provider_user_id, "99006");
}

#[tokio::test]
async fn oauth_callback_rejects_in_flight_signin_when_provider_disabled() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99007, "in-flight", "in-flight@example.com").await;
    // Provider disabled, even if allow_new_users=true
    let config = test_config_with_github(Some("false"), Some("true"));
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    // Simulate an in-flight OAuth state created before the provider was turned off
    insert_oauth_state(&pool, "state-in-flight", None).await;

    let err = oauth_callback_with_config(
        state,
        CookieJar::new(),
        "github".to_string(),
        callback_query("state-in-flight"),
        &config,
        Some(&endpoints),
    )
    .await
    .expect_err("callback must reject in-flight OAuth state when provider is disabled");

    assert_eq!(err.status_code(), StatusCode::FORBIDDEN);
    assert_eq!(
        mock.token_hits.load(Ordering::SeqCst),
        0,
        "callback must reject disabled provider before exchanging code with GitHub"
    );

    let (remaining_states,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM oauth_states WHERE state = 'state-in-flight'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        remaining_states, 0,
        "in-flight OAuth state must be cleaned up on disabled-provider rejection"
    );
}

#[tokio::test]
async fn github_token_refresh_unaffected_when_provider_disabled_and_signup_closed() {
    let pool = common::setup_test_db().await;
    let mock = start_mock_github(99008, "sync-user", "sync-user@example.com").await;
    // Both enabled=false AND allow_new_users=false
    let config = test_config_with_github(Some("false"), Some("false"));

    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES ('u-sync', 'local', 'u-sync', 'sync@example.com', 'Sync', 'member', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    let expired_at = (Utc::now() - Duration::hours(1)).to_rfc3339();
    let refresh_expires_at = (Utc::now() + Duration::days(30)).to_rfc3339();

    let account = db::create_or_update_connected_account(
        &pool,
        CreateConnectedAccount {
            id: "conn-sync".to_string(),
            user_id: "u-sync".to_string(),
            provider: "github".to_string(),
            provider_user_id: "99008".to_string(),
            provider_username: "sync-user".to_string(),
            access_token: "test-expired-access-token".to_string(),
            refresh_token: Some("test-initial-refresh-token".to_string()),
            token_expires_at: Some(expired_at),
            refresh_token_expires_at: Some(refresh_expires_at),
            installation_id: Some(42),
            scopes: Some("repo".to_string()),
        },
    )
    .await
    .unwrap();

    let token = get_valid_token_with_config(&pool, &account, &config, &mock.token_url)
        .await
        .expect("GitHub token refresh must remain unaffected by enabled=false and allow_new_users=false");

    assert_eq!(token, "test-refreshed-access-token");
    assert_eq!(mock.token_hits.load(Ordering::SeqCst), 1);

    let updated = db::get_connected_account(&pool, "conn-sync")
        .await
        .unwrap()
        .expect("connected account still exists");
    assert_eq!(updated.access_token, "test-refreshed-access-token");
    assert_eq!(
        updated.refresh_token.as_deref(),
        Some("test-refreshed-refresh-token")
    );
}

#[tokio::test]
async fn new_gitlab_user_refused_by_default() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99009, "gl-stranger", "gl-stranger@example.com").await;
    let config = test_config_with_vars(vec![
        ("AUTH_PROVIDER_GITLAB_TYPE".to_string(), "gitlab".to_string()),
        (
            "AUTH_PROVIDER_GITLAB_ISSUER".to_string(),
            mock.base_url.clone(),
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
    ]);

    insert_oauth_state_for_provider(&pool, "gitlab", "state-gitlab-default", None).await;

    let err = oauth_callback_with_config(
        state,
        CookieJar::new(),
        "gitlab".to_string(),
        callback_query("state-gitlab-default"),
        &config,
        None,
    )
    .await
    .expect_err("new GitLab user must be refused by default");

    assert_eq!(err.status_code(), StatusCode::FORBIDDEN);
    match err {
        Error::PermissionDenied(msg) => {
            assert!(
                msg.contains("AUTH_PROVIDER_GITLAB_ALLOW_NEW_USERS=true"),
                "expected clear operator hint in message, got: {msg}"
            );
        }
        other => panic!("expected Error::PermissionDenied, got {other:?}"),
    }

    let (user_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (session_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (conn_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM connected_accounts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(user_count, 0, "no user row may be created on refusal");
    assert_eq!(session_count, 0, "no session row may be created on refusal");
    assert_eq!(
        conn_count, 0,
        "no connected_accounts row may be created on refusal"
    );
}
