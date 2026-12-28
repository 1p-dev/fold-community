//! Integration tests for GitHub OAuth sign-in and sign-up gating:
//! - GitHub OAuth sign-in refuses new users by default (`allow_new_users = false`)
//! - New GitHub users are allowed when `AUTH_PROVIDER_GITHUB_ALLOW_NEW_USERS=true`
//! - Existing users and users with a connected GitHub account keep signing in either way
//! - OAuth callback honours `AUTH_PROVIDER_GITHUB_ENABLED=false` (rejects in-flight state)
//! - GitHub token refresh does not depend on `enabled` or `allow_new_users`

mod common;

use axum::http::header::{COOKIE, LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{Duration, Utc};
use fold_core::api::auth::{
    connect_redirect_with_config, login_redirect_with_config, oauth_callback_with_config,
    oauth_state_cookie_name, oauth_state_cookie_value, ConnectQuery, OAuthCallbackQuery,
    OAuthEndpointOverrides,
};
use fold_core::config::{
    AuthConfig, Config, DatabaseConfig, EmbeddingConfig, IndexingConfig, JobHistoryConfig,
    LlmConfig, QdrantConfig, ServerConfig, SessionConfig, StorageConfig,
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

fn jar_from_pairs(pairs: &[(&str, &str)]) -> CookieJar {
    let mut headers = HeaderMap::new();
    if !pairs.is_empty() {
        let joined = pairs
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        headers.insert(COOKIE, HeaderValue::from_str(&joined).unwrap());
    }
    CookieJar::from_headers(&headers)
}

fn jar_for_state(state_token: &str) -> CookieJar {
    let name = oauth_state_cookie_name(state_token);
    let value = oauth_state_cookie_value(state_token);
    jar_from_pairs(&[(&name, &value)])
}

fn extract_state_from_location(response: &axum::response::Response) -> String {
    let loc = response
        .headers()
        .get(LOCATION)
        .expect("redirect response must include Location header")
        .to_str()
        .expect("Location header must be valid UTF-8");
    let parsed = url::Url::parse(loc).expect("Location header must be a valid URL");
    parsed
        .query_pairs()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned())
        .expect("Location URL must carry a state query parameter")
}

fn set_cookie_headers(response: &axum::response::Response) -> Vec<String> {
    response
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .map(|v| v.to_str().expect("Set-Cookie header UTF-8").to_string())
        .collect()
}

fn parse_cookie_pair(set_cookie: &str) -> (String, String) {
    let first = set_cookie
        .split(';')
        .next()
        .expect("Set-Cookie must have name=value");
    let (name, value) = first
        .split_once('=')
        .expect("Set-Cookie must contain '='");
    (name.trim().to_string(), value.trim().to_string())
}

fn assert_state_cookie_attributes(set_cookie: &str, expect_secure: bool, expect_max_age: &str) {
    let lower = set_cookie.to_ascii_lowercase();
    assert!(
        lower.contains("httponly"),
        "expected HttpOnly in Set-Cookie: {set_cookie}"
    );
    assert!(
        lower.contains("samesite=lax"),
        "expected SameSite=Lax in Set-Cookie: {set_cookie}"
    );
    assert!(
        lower.contains("path=/auth/callback"),
        "expected Path=/auth/callback in Set-Cookie: {set_cookie}"
    );
    assert!(
        lower.contains(&format!("max-age={expect_max_age}")),
        "expected Max-Age={expect_max_age} in Set-Cookie: {set_cookie}"
    );
    let has_secure = lower
        .split(';')
        .skip(1)
        .any(|part| part.trim() == "secure");
    assert_eq!(
        has_secure, expect_secure,
        "unexpected Secure attribute in Set-Cookie: {set_cookie}"
    );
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
        jar_for_state("state-new-default"),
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
        jar_for_state("state-new-allowed"),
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
        jar_for_state("state-existing-gh"),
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
        jar_for_state("state-connected-admin"),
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
        jar_for_state("state-ambiguous"),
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
        jar_for_state("state-connect-flow"),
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
        jar_for_state("state-in-flight"),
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
        jar_for_state("state-gitlab-default"),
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

// ============================================================================
// OAuth state browser cookie binding (login & connect flows)
// ============================================================================

#[tokio::test]
async fn login_with_matching_cookie_from_redirect_succeeds() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99101, "bound-login", "bound-login@example.com").await;
    let mut config = test_config_with_github(Some("true"), Some("true"));
    config.server.public_url = "https://fold.example.com".to_string();
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    let redirect_resp = login_redirect_with_config(
        state.clone(),
        CookieJar::new(),
        "github".to_string(),
        &config,
    )
    .await
    .expect("login redirect should succeed");

    assert_eq!(redirect_resp.status(), StatusCode::TEMPORARY_REDIRECT);
    let oauth_state = extract_state_from_location(&redirect_resp);
    let cookies = set_cookie_headers(&redirect_resp);
    assert_eq!(cookies.len(), 1, "login redirect must set one state cookie");
    assert_state_cookie_attributes(&cookies[0], true, "600");

    let (cookie_name, cookie_val) = parse_cookie_pair(&cookies[0]);
    assert_eq!(cookie_name, oauth_state_cookie_name(&oauth_state));
    assert_eq!(cookie_val, oauth_state_cookie_value(&oauth_state));

    let callback_jar = jar_from_pairs(&[(&cookie_name, &cookie_val)]);
    let cb_resp = oauth_callback_with_config(
        state,
        callback_jar,
        "github".to_string(),
        callback_query(&oauth_state),
        &config,
        Some(&endpoints),
    )
    .await
    .expect("login callback with matching browser cookie must succeed");

    assert_eq!(cb_resp.status(), StatusCode::TEMPORARY_REDIRECT);
    let cb_cookies = set_cookie_headers(&cb_resp);
    let clear_header = cb_cookies
        .iter()
        .find(|h| h.starts_with(&format!("{cookie_name}=")))
        .expect("login callback must clear the OAuth state cookie");
    assert_state_cookie_attributes(clear_header, true, "0");

    let (session_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(session_count, 1);
}

#[tokio::test]
async fn login_with_no_cookie_refused() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99102, "login-nocookie", "login-nocookie@example.com").await;
    let config = test_config_with_github(Some("true"), Some("true"));
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    insert_oauth_state(&pool, "state-login-nocookie", None).await;

    let err = oauth_callback_with_config(
        state,
        CookieJar::new(),
        "github".to_string(),
        callback_query("state-login-nocookie"),
        &config,
        Some(&endpoints),
    )
    .await
    .expect_err("login callback without browser state cookie must be refused");

    assert_eq!(err.status_code(), StatusCode::FORBIDDEN);
    assert_eq!(
        mock.token_hits.load(Ordering::SeqCst),
        0,
        "token endpoint must not be hit when state cookie is missing"
    );

    let (remaining_states,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM oauth_states WHERE state = 'state-login-nocookie'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let (user_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (session_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(remaining_states, 0, "state row must be deleted on refusal");
    assert_eq!(user_count, 0);
    assert_eq!(session_count, 0);
}

#[tokio::test]
async fn login_with_other_state_hash_cookie_refused() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99103, "login-wronghash", "login-wronghash@example.com").await;
    let config = test_config_with_github(Some("true"), Some("true"));
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    // Case A: jar carries a cookie from another flow (different name & hash)
    insert_oauth_state(&pool, "state-login-target-a", None).await;
    let err_a = oauth_callback_with_config(
        state.clone(),
        jar_for_state("state-some-other-flow"),
        "github".to_string(),
        callback_query("state-login-target-a"),
        &config,
        Some(&endpoints),
    )
    .await
    .expect_err("login callback with another flow's cookie must be refused");
    assert_eq!(err_a.status_code(), StatusCode::FORBIDDEN);

    // Case B: jar carries the expected cookie name, but holding another state's hash
    insert_oauth_state(&pool, "state-login-target-b", None).await;
    let forged_name = oauth_state_cookie_name("state-login-target-b");
    let forged_val = oauth_state_cookie_value("state-some-other-flow");
    let forged_jar = jar_from_pairs(&[(&forged_name, &forged_val)]);
    let err_b = oauth_callback_with_config(
        state,
        forged_jar,
        "github".to_string(),
        callback_query("state-login-target-b"),
        &config,
        Some(&endpoints),
    )
    .await
    .expect_err("login callback with mismatched hash under expected cookie name must be refused");
    assert_eq!(err_b.status_code(), StatusCode::FORBIDDEN);

    assert_eq!(mock.token_hits.load(Ordering::SeqCst), 0);
    let (remaining_states,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM oauth_states")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (session_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(remaining_states, 0);
    assert_eq!(session_count, 0);
}

#[tokio::test]
async fn login_with_raw_unhashed_state_cookie_refused() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99104, "login-rawhash", "login-rawhash@example.com").await;
    let config = test_config_with_github(Some("true"), Some("true"));
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    insert_oauth_state(&pool, "state-login-raw", None).await;
    let raw_name = oauth_state_cookie_name("state-login-raw");
    let raw_jar = jar_from_pairs(&[(&raw_name, "state-login-raw")]);
    let err = oauth_callback_with_config(
        state,
        raw_jar,
        "github".to_string(),
        callback_query("state-login-raw"),
        &config,
        Some(&endpoints),
    )
    .await
    .expect_err("login callback with raw unhashed state in cookie must be refused");

    assert_eq!(err.status_code(), StatusCode::FORBIDDEN);
    assert_eq!(mock.token_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn connect_with_matching_cookie_from_redirect_succeeds() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99105, "bound-connect", "bound-connect@example.com").await;
    let config = test_config_with_github(Some("true"), None);
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES ('u-bound-connect', 'local', 'u-bound-connect', 'u@example.com', 'User', 'admin', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        r#"
        INSERT INTO sessions (id, user_id, expires_at)
        VALUES ('sess-bound-connect', 'u-bound-connect', datetime('now', '+1 day'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    let auth_jar = jar_from_pairs(&[("fold_session", "sess-bound-connect")]);
    let redirect_resp = connect_redirect_with_config(
        state.clone(),
        auth_jar,
        "github".to_string(),
        ConnectQuery {
            token: None,
            install: false,
        },
        &config,
    )
    .await
    .expect("connect redirect should succeed");

    assert_eq!(redirect_resp.status(), StatusCode::TEMPORARY_REDIRECT);
    let oauth_state = extract_state_from_location(&redirect_resp);
    let cookies = set_cookie_headers(&redirect_resp);
    assert_eq!(cookies.len(), 1, "connect redirect must set one state cookie");
    // http://localhost:8765 -> Secure must be omitted
    assert_state_cookie_attributes(&cookies[0], false, "600");

    let (cookie_name, cookie_val) = parse_cookie_pair(&cookies[0]);
    assert_eq!(cookie_name, oauth_state_cookie_name(&oauth_state));
    assert_eq!(cookie_val, oauth_state_cookie_value(&oauth_state));

    let callback_jar = jar_from_pairs(&[(&cookie_name, &cookie_val)]);
    let cb_resp = oauth_callback_with_config(
        state,
        callback_jar,
        "github".to_string(),
        callback_query(&oauth_state),
        &config,
        Some(&endpoints),
    )
    .await
    .expect("connect callback with matching browser cookie must succeed");

    assert_eq!(cb_resp.status(), StatusCode::OK);
    let cb_cookies = set_cookie_headers(&cb_resp);
    let clear_header = cb_cookies
        .iter()
        .find(|h| h.starts_with(&format!("{cookie_name}=")))
        .expect("connect callback must clear the OAuth state cookie");
    assert_state_cookie_attributes(clear_header, false, "0");

    let accounts = db::list_user_connected_accounts(&pool, "u-bound-connect")
        .await
        .unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].provider_user_id, "99105");
}

#[tokio::test]
async fn connect_with_no_cookie_refused() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99106, "victim-gh", "victim@example.com").await;
    let config = test_config_with_github(Some("true"), None);
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES ('u-attacker', 'local', 'u-attacker', 'attacker@example.com', 'Attacker', 'member', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    // Attacker started connect flow in their own browser; victim visits authorize URL without cookie
    insert_oauth_state(&pool, "state-connect-nocookie", Some("u-attacker")).await;

    let err = oauth_callback_with_config(
        state,
        CookieJar::new(),
        "github".to_string(),
        callback_query("state-connect-nocookie"),
        &config,
        Some(&endpoints),
    )
    .await
    .expect_err("cross-browser connect callback without cookie must be refused");

    assert_eq!(err.status_code(), StatusCode::FORBIDDEN);
    assert_eq!(
        mock.token_hits.load(Ordering::SeqCst),
        0,
        "token endpoint must not be hit on connect refusal"
    );

    let accounts = db::list_user_connected_accounts(&pool, "u-attacker")
        .await
        .unwrap();
    assert!(
        accounts.is_empty(),
        "no connected_accounts row may be created on cross-browser connect refusal"
    );
    let (remaining_states,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM oauth_states WHERE state = 'state-connect-nocookie'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(remaining_states, 0, "state row must be deleted on refusal");
}

#[tokio::test]
async fn connect_with_other_state_hash_cookie_refused() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99107, "victim-gh-2", "victim2@example.com").await;
    let config = test_config_with_github(Some("true"), None);
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES ('u-attacker-2', 'local', 'u-attacker-2', 'attacker2@example.com', 'Attacker', 'member', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    // Case A: victim's browser holds a cookie for another OAuth state
    insert_oauth_state(&pool, "state-connect-target-a", Some("u-attacker-2")).await;
    let err_a = oauth_callback_with_config(
        state.clone(),
        jar_for_state("state-victim-own-flow"),
        "github".to_string(),
        callback_query("state-connect-target-a"),
        &config,
        Some(&endpoints),
    )
    .await
    .expect_err("connect callback carrying another flow's cookie must be refused");
    assert_eq!(err_a.status_code(), StatusCode::FORBIDDEN);

    // Case B: expected cookie name carrying another state's hash
    insert_oauth_state(&pool, "state-connect-target-b", Some("u-attacker-2")).await;
    let forged_name = oauth_state_cookie_name("state-connect-target-b");
    let forged_val = oauth_state_cookie_value("state-victim-own-flow");
    let forged_jar = jar_from_pairs(&[(&forged_name, &forged_val)]);
    let err_b = oauth_callback_with_config(
        state,
        forged_jar,
        "github".to_string(),
        callback_query("state-connect-target-b"),
        &config,
        Some(&endpoints),
    )
    .await
    .expect_err("connect callback carrying another state's hash must be refused");
    assert_eq!(err_b.status_code(), StatusCode::FORBIDDEN);

    assert_eq!(mock.token_hits.load(Ordering::SeqCst), 0);
    let accounts = db::list_user_connected_accounts(&pool, "u-attacker-2")
        .await
        .unwrap();
    assert!(accounts.is_empty());
    let (remaining_states,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM oauth_states")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(remaining_states, 0);
}

#[tokio::test]
async fn concurrent_login_and_connect_flows_do_not_overwrite_cookies() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99108, "concurrent-user", "concurrent@example.com").await;
    let config = test_config_with_github(Some("true"), Some("true"));
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES ('u-concurrent', 'local', 'u-concurrent', 'u@example.com', 'User', 'admin', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        r#"
        INSERT INTO sessions (id, user_id, expires_at)
        VALUES ('sess-concurrent', 'u-concurrent', datetime('now', '+1 day'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    // Start login in tab 1 and connect in tab 2 of the same browser
    let login_resp = login_redirect_with_config(
        state.clone(),
        CookieJar::new(),
        "github".to_string(),
        &config,
    )
    .await
    .unwrap();
    let login_state = extract_state_from_location(&login_resp);
    let (login_cname, login_cval) = parse_cookie_pair(&set_cookie_headers(&login_resp)[0]);

    let connect_resp = connect_redirect_with_config(
        state.clone(),
        jar_from_pairs(&[("fold_session", "sess-concurrent")]),
        "github".to_string(),
        ConnectQuery {
            token: None,
            install: false,
        },
        &config,
    )
    .await
    .unwrap();
    let connect_state = extract_state_from_location(&connect_resp);
    let (connect_cname, connect_cval) = parse_cookie_pair(&set_cookie_headers(&connect_resp)[0]);

    assert_ne!(
        login_cname, connect_cname,
        "concurrent login and connect flows must use distinct per-state cookie names"
    );

    // Browser jar holds both cookies simultaneously
    let shared_jar_a = jar_from_pairs(&[
        (&login_cname, &login_cval),
        (&connect_cname, &connect_cval),
    ]);
    let shared_jar_b = jar_from_pairs(&[
        (&login_cname, &login_cval),
        (&connect_cname, &connect_cval),
    ]);

    let connect_cb = oauth_callback_with_config(
        state.clone(),
        shared_jar_a,
        "github".to_string(),
        callback_query(&connect_state),
        &config,
        Some(&endpoints),
    )
    .await
    .expect("connect callback must succeed while login cookie is also present");
    assert_eq!(connect_cb.status(), StatusCode::OK);

    let login_cb = oauth_callback_with_config(
        state,
        shared_jar_b,
        "github".to_string(),
        callback_query(&login_state),
        &config,
        Some(&endpoints),
    )
    .await
    .expect("login callback must still succeed after connect callback");
    assert_eq!(login_cb.status(), StatusCode::TEMPORARY_REDIRECT);
}

// ============================================================================
// GitHub App login redirect (first-time install vs returning user sign-in)
// ============================================================================

fn test_config_with_github_app(app_slug: &str, allow_new_users: Option<&str>) -> Config {
    let mut vars = vec![
        (
            "AUTH_PROVIDER_GITHUB_TYPE".to_string(),
            "github".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITHUB_CLIENT_ID".to_string(),
            "test-client-id".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITHUB_CLIENT_SECRET".to_string(),
            "test-client-secret".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITHUB_APP_SLUG".to_string(),
            app_slug.to_string(),
        ),
        (
            "AUTH_PROVIDER_GITHUB_ENABLED".to_string(),
            "true".to_string(),
        ),
    ];
    if let Some(v) = allow_new_users {
        vars.push((
            "AUTH_PROVIDER_GITHUB_ALLOW_NEW_USERS".to_string(),
            v.to_string(),
        ));
    }

    test_config_with_vars(vars)
}

fn location_url(response: &axum::response::Response) -> url::Url {
    let loc = response
        .headers()
        .get(LOCATION)
        .expect("redirect response must include Location header")
        .to_str()
        .expect("Location header must be valid UTF-8");
    url::Url::parse(loc).expect("Location header must be a valid URL")
}

#[tokio::test]
async fn github_app_login_redirect_uses_install_url_until_installed_then_oauth_authorize() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99201, "app-owner", "app-owner@example.com").await;
    let first_config = test_config_with_github_app("my-fold-app", Some("true"));
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    // 1. Fresh instance (no recorded installation): redirect to combined install + authorise URL.
    let first_redirect = login_redirect_with_config(
        state.clone(),
        CookieJar::new(),
        "github".to_string(),
        &first_config,
    )
    .await
    .expect("first-time GitHub App login redirect should succeed");
    assert_eq!(first_redirect.status(), StatusCode::TEMPORARY_REDIRECT);

    let first_url = location_url(&first_redirect);
    assert_eq!(first_url.scheme(), "https");
    assert_eq!(first_url.host_str(), Some("github.com"));
    assert_eq!(first_url.path(), "/apps/my-fold-app/installations/new");
    let first_state = extract_state_from_location(&first_redirect);
    let (first_cname, first_cval) = parse_cookie_pair(&set_cookie_headers(&first_redirect)[0]);

    // 2. Complete first-time install callback carrying installation_id.
    let first_cb = oauth_callback_with_config(
        state.clone(),
        jar_from_pairs(&[(&first_cname, &first_cval)]),
        "github".to_string(),
        OAuthCallbackQuery {
            code: Some("test-install-code".to_string()),
            state: Some(first_state),
            error: None,
            error_description: None,
            installation_id: Some(777001),
            setup_action: Some("install".to_string()),
        },
        &first_config,
        Some(&endpoints),
    )
    .await
    .expect("first-time GitHub App callback should succeed");
    assert_eq!(first_cb.status(), StatusCode::TEMPORARY_REDIRECT);

    let (user_id,): (String,) =
        sqlx::query_as("SELECT id FROM users WHERE provider = 'github' AND subject = '99201'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let accounts_after_install = db::list_user_connected_accounts(&pool, &user_id)
        .await
        .unwrap();
    assert_eq!(accounts_after_install.len(), 1);
    assert_eq!(accounts_after_install[0].installation_id, Some(777001));

    // 3. Returning sign-in (allow_new_users=false, logged-out browser):
    // must redirect to standard OAuth authorise URL (no /installations/new, no scope param).
    let returning_config = test_config_with_github_app("my-fold-app", Some("false"));
    let second_redirect = login_redirect_with_config(
        state.clone(),
        CookieJar::new(),
        "github".to_string(),
        &returning_config,
    )
    .await
    .expect("returning GitHub App login redirect should succeed");
    assert_eq!(second_redirect.status(), StatusCode::TEMPORARY_REDIRECT);

    let second_url = location_url(&second_redirect);
    assert_eq!(second_url.scheme(), "https");
    assert_eq!(second_url.host_str(), Some("github.com"));
    assert_eq!(second_url.path(), "/login/oauth/authorize");
    let query_map: std::collections::HashMap<String, String> =
        second_url.query_pairs().into_owned().collect();
    assert_eq!(
        query_map.get("client_id").map(String::as_str),
        Some("test-client-id")
    );
    assert_eq!(
        query_map.get("redirect_uri").map(String::as_str),
        Some("http://localhost:8765/auth/callback/github")
    );
    assert!(
        !query_map.contains_key("scope"),
        "GitHub App authorise URL must not send OAuth scope param: {second_url}"
    );

    // 4. Returning callback (no installation_id in query) signs in and keeps installation_id.
    let second_state = extract_state_from_location(&second_redirect);
    let (second_cname, second_cval) = parse_cookie_pair(&set_cookie_headers(&second_redirect)[0]);
    let second_cb = oauth_callback_with_config(
        state,
        jar_from_pairs(&[(&second_cname, &second_cval)]),
        "github".to_string(),
        callback_query(&second_state),
        &returning_config,
        Some(&endpoints),
    )
    .await
    .expect("returning GitHub App callback should sign the existing user in");
    assert_eq!(second_cb.status(), StatusCode::TEMPORARY_REDIRECT);

    let (session_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(session_count, 2);

    let accounts_after_return = db::list_user_connected_accounts(&pool, &user_id)
        .await
        .unwrap();
    assert_eq!(accounts_after_return.len(), 1);
    assert_eq!(
        accounts_after_return[0].installation_id,
        Some(777001),
        "returning OAuth sign-in must preserve the recorded installation_id"
    );
}

#[tokio::test]
async fn github_app_login_redirect_keeps_install_url_for_null_or_other_provider_installations() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let config = test_config_with_github_app("my-fold-app", None);

    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES ('u-legacy-gh', 'github', '99210', 'legacy@example.com', 'Legacy', 'member', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    // Legacy github connection with NULL installation_id + unrelated provider with an installation_id.
    db::create_or_update_connected_account(
        &pool,
        CreateConnectedAccount {
            id: "conn-legacy-null".to_string(),
            user_id: "u-legacy-gh".to_string(),
            provider: "github".to_string(),
            provider_user_id: "99210".to_string(),
            provider_username: "legacy".to_string(),
            access_token: "gho_legacy".to_string(),
            refresh_token: None,
            token_expires_at: None,
            refresh_token_expires_at: None,
            installation_id: None,
            scopes: Some("read:user".to_string()),
        },
    )
    .await
    .unwrap();
    db::create_or_update_connected_account(
        &pool,
        CreateConnectedAccount {
            id: "conn-other-provider".to_string(),
            user_id: "u-legacy-gh".to_string(),
            provider: "work_github".to_string(),
            provider_user_id: "99210".to_string(),
            provider_username: "legacy".to_string(),
            access_token: "ghu_other".to_string(),
            refresh_token: None,
            token_expires_at: None,
            refresh_token_expires_at: None,
            installation_id: Some(555001),
            scopes: None,
        },
    )
    .await
    .unwrap();

    let redirect_resp =
        login_redirect_with_config(state, CookieJar::new(), "github".to_string(), &config)
            .await
            .expect("login redirect should succeed");
    assert_eq!(redirect_resp.status(), StatusCode::TEMPORARY_REDIRECT);

    let url = location_url(&redirect_resp);
    assert_eq!(
        url.path(),
        "/apps/my-fold-app/installations/new",
        "without a recorded installation_id for this provider, login must still use /installations/new"
    );
}

#[tokio::test]
async fn github_app_returning_redirect_still_refuses_disallowed_user() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock = start_mock_github(99202, "stranger-app", "stranger-app@example.com").await;
    let config = test_config_with_github_app("my-fold-app", None);
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    // Existing allowed user has already installed the GitHub App.
    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES ('u-app-owner', 'github', '99201', 'owner@example.com', 'Owner', 'admin', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();
    db::create_or_update_connected_account(
        &pool,
        CreateConnectedAccount {
            id: "conn-app-owner".to_string(),
            user_id: "u-app-owner".to_string(),
            provider: "github".to_string(),
            provider_user_id: "99201".to_string(),
            provider_username: "owner".to_string(),
            access_token: "ghu_owner".to_string(),
            refresh_token: Some("ghr_owner".to_string()),
            token_expires_at: None,
            refresh_token_expires_at: None,
            installation_id: Some(888001),
            scopes: None,
        },
    )
    .await
    .unwrap();

    let redirect_resp = login_redirect_with_config(
        state.clone(),
        CookieJar::new(),
        "github".to_string(),
        &config,
    )
    .await
    .expect("login redirect should succeed");
    assert_eq!(
        location_url(&redirect_resp).path(),
        "/login/oauth/authorize"
    );

    let oauth_state = extract_state_from_location(&redirect_resp);
    let (cname, cval) = parse_cookie_pair(&set_cookie_headers(&redirect_resp)[0]);

    let err = oauth_callback_with_config(
        state,
        jar_from_pairs(&[(&cname, &cval)]),
        "github".to_string(),
        callback_query(&oauth_state),
        &config,
        Some(&endpoints),
    )
    .await
    .expect_err("disallowed GitHub user must still be refused on returning redirect path");
    assert_eq!(err.status_code(), StatusCode::FORBIDDEN);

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
    assert_eq!(user_count, 1, "no new user row may be created on refusal");
    assert_eq!(session_count, 0, "no session row may be created on refusal");
    assert_eq!(
        conn_count, 1,
        "no new connected_accounts row may be created on refusal"
    );
}

#[tokio::test]
async fn legacy_github_oauth_app_without_app_slug_keeps_scope_param() {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let config = test_config_with_github(Some("true"), None);

    let redirect_resp =
        login_redirect_with_config(state, CookieJar::new(), "github".to_string(), &config)
            .await
            .expect("legacy OAuth App login redirect should succeed");
    assert_eq!(redirect_resp.status(), StatusCode::TEMPORARY_REDIRECT);

    let url = location_url(&redirect_resp);
    assert_eq!(url.host_str(), Some("github.com"));
    assert_eq!(url.path(), "/login/oauth/authorize");
    assert!(
        url.query_pairs().any(|(k, _)| k == "scope"),
        "legacy OAuth App without app_slug must retain scope query param: {url}"
    );
}

struct MockGitHubInstallServer {
    base_url: String,
    token_url: String,
    userinfo_url: String,
    installations: Arc<std::sync::RwLock<std::collections::HashMap<i64, Vec<serde_json::Value>>>>,
    redirect_uris: Arc<std::sync::RwLock<Vec<String>>>,
    _handle: tokio::task::JoinHandle<()>,
}

fn mock_repo_json(id: i64, owner: &str, name: &str) -> serde_json::Value {
    let full_name = format!("{owner}/{name}");
    json!({
        "id": id,
        "name": name,
        "full_name": full_name,
        "description": "Mock test repo",
        "default_branch": "main",
        "private": true,
        "html_url": format!("https://github.com/{full_name}"),
        "clone_url": format!("https://github.com/{full_name}.git"),
    })
}

async fn start_mock_github_with_installations(
    github_user_id: i64,
    login: &'static str,
    email: &'static str,
    initial_installations: Vec<(i64, Vec<serde_json::Value>)>,
) -> MockGitHubInstallServer {
    use axum::response::IntoResponse;

    let installations = Arc::new(std::sync::RwLock::new(
        initial_installations
            .into_iter()
            .collect::<std::collections::HashMap<_, _>>(),
    ));
    let redirect_uris = Arc::new(std::sync::RwLock::new(Vec::<String>::new()));

    let inst_for_route = installations.clone();
    let uris_for_route = redirect_uris.clone();
    let gl_uris_for_route = redirect_uris.clone();

    let app = Router::new()
        .route(
            "/login/oauth/access_token",
            post(move |body: String| {
                let uris = uris_for_route.clone();
                async move {
                    if let Ok(parsed) = url::Url::parse(&format!("http://dummy/?{body}")) {
                        if let Some((_, uri)) =
                            parsed.query_pairs().find(|(k, _)| k == "redirect_uri")
                        {
                            uris.write().unwrap().push(uri.into_owned());
                        }
                    }
                    Json(json!({
                        "access_token": format!("ghu_mock_{github_user_id}"),
                        "refresh_token": format!("ghr_mock_{github_user_id}"),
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
                    "name": login,
                    "avatar_url": "https://avatars.example.com/u/1"
                }))
            }),
        )
        .route(
            "/oauth/token",
            post(move |body: String| {
                let uris = gl_uris_for_route.clone();
                async move {
                    if let Ok(parsed) = url::Url::parse(&format!("http://dummy/?{body}")) {
                        if let Some((_, uri)) =
                            parsed.query_pairs().find(|(k, _)| k == "redirect_uri")
                        {
                            uris.write().unwrap().push(uri.into_owned());
                        }
                    }
                    Json(json!({
                        "access_token": format!("gl_mock_{github_user_id}"),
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
                    "name": login,
                    "avatar_url": "https://avatars.example.com/u/1"
                }))
            }),
        )
        .route(
            "/user/installations/:installation_id/repositories",
            get(
                move |axum::extract::Path(installation_id): axum::extract::Path<i64>| {
                    let store = inst_for_route.clone();
                    async move {
                        let guard = store.read().unwrap();
                        match guard.get(&installation_id) {
                            Some(repos) => (StatusCode::OK, Json(json!({ "repositories": repos })))
                                .into_response(),
                            None => (
                                StatusCode::NOT_FOUND,
                                Json(json!({ "message": "Not Found" })),
                            )
                                .into_response(),
                        }
                    }
                },
            ),
        );

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock GitHub install listener");
    let addr = listener.local_addr().expect("mock listener local_addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let base_url = format!("http://{addr}");
    MockGitHubInstallServer {
        token_url: format!("{base_url}/login/oauth/access_token"),
        userinfo_url: format!("{base_url}/user"),
        base_url,
        installations,
        redirect_uris,
        _handle: handle,
    }
}

fn extract_session_cookie(response: &axum::response::Response) -> String {
    set_cookie_headers(response)
        .into_iter()
        .map(|h| parse_cookie_pair(&h))
        .find(|(k, _)| k == "fold_session")
        .map(|(_, v)| v)
        .expect("login callback must set fold_session cookie")
}

#[tokio::test]
async fn github_app_uninstall_and_reinstall_via_manage_button_replaces_stale_installation_id() {
    let pool = common::setup_test_db().await;
    let mock = start_mock_github_with_installations(
        99301,
        "owner-reinstall",
        "owner-reinstall@example.com",
        vec![(
            777100,
            vec![mock_repo_json(101, "owner-reinstall", "repo-v1")],
        )],
    )
    .await;

    let mut state = common::build_test_state(pool.clone()).await;
    state.github = Arc::new(fold_core::services::GitHubService::with_api_url(
        mock.base_url.clone(),
    ));
    let app = Router::new()
        .merge(fold_core::api::routes(state.clone()))
        .with_state(state.clone());
    let server = axum_test::TestServer::new(app).expect("build test server");

    let config = test_config_with_github_app("my-fold-app", Some("true"));
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    // 1. First-time login installs the app with installation_id = 777100.
    let first_redirect = login_redirect_with_config(
        state.clone(),
        CookieJar::new(),
        "github".to_string(),
        &config,
    )
    .await
    .unwrap();
    assert_eq!(
        location_url(&first_redirect).path(),
        "/apps/my-fold-app/installations/new"
    );
    let first_state = extract_state_from_location(&first_redirect);
    let (first_cname, first_cval) = parse_cookie_pair(&set_cookie_headers(&first_redirect)[0]);

    let first_cb = oauth_callback_with_config(
        state.clone(),
        jar_from_pairs(&[(&first_cname, &first_cval)]),
        "github".to_string(),
        OAuthCallbackQuery {
            code: Some("install-code-1".to_string()),
            state: Some(first_state),
            error: None,
            error_description: None,
            installation_id: Some(777100),
            setup_action: Some("install".to_string()),
        },
        &config,
        Some(&endpoints),
    )
    .await
    .unwrap();
    let session_id = extract_session_cookie(&first_cb);
    let session_header = HeaderValue::from_str(&format!("fold_session={session_id}")).unwrap();

    let (user_id,): (String,) =
        sqlx::query_as("SELECT id FROM users WHERE provider = 'github' AND subject = '99301'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let conn = db::list_user_connected_accounts(&pool, &user_id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(conn.installation_id, Some(777100));

    // Repo listing works with the active installation.
    let repos_before = server
        .get(&format!("/auth/connections/{}/repos", conn.id))
        .add_header(COOKIE, session_header.clone())
        .await;
    assert_eq!(repos_before.status_code(), StatusCode::OK);
    let repos_before_json: serde_json::Value = repos_before.json();
    assert_eq!(
        repos_before_json["repos"][0]["full_name"],
        "owner-reinstall/repo-v1"
    );

    // 2. Uninstall on GitHub: old installation 777100 now returns 404 -> Fold returns 502.
    mock.installations.write().unwrap().remove(&777100);
    let repos_uninstalled = server
        .get(&format!("/auth/connections/{}/repos", conn.id))
        .add_header(COOKIE, session_header.clone())
        .await;
    assert_eq!(repos_uninstalled.status_code(), StatusCode::BAD_GATEWAY);

    // 3. Direct callback without state (unstateful /installations/new visit) is refused.
    let no_state_err = oauth_callback_with_config(
        state.clone(),
        CookieJar::new(),
        "github".to_string(),
        OAuthCallbackQuery {
            code: Some("no-state-code".to_string()),
            state: None,
            error: None,
            error_description: None,
            installation_id: Some(777200),
            setup_action: Some("install".to_string()),
        },
        &config,
        Some(&endpoints),
    )
    .await
    .expect_err("callback without state must be refused");
    assert_eq!(no_state_err.status_code(), StatusCode::BAD_REQUEST);

    // 4. Manage repository access (?install=true) refuses unauthenticated and token callers.
    let anon_err = connect_redirect_with_config(
        state.clone(),
        CookieJar::new(),
        "github".to_string(),
        ConnectQuery {
            token: None,
            install: true,
        },
        &config,
    )
    .await
    .expect_err("unauthenticated install=true must be refused");
    assert_eq!(anon_err.status_code(), StatusCode::UNAUTHORIZED);

    let api_token = common::create_test_token(&pool, &user_id, None).await;
    let tok_err = connect_redirect_with_config(
        state.clone(),
        jar_from_pairs(&[("fold_session", &session_id)]),
        "github".to_string(),
        ConnectQuery {
            token: Some(api_token),
            install: true,
        },
        &config,
    )
    .await
    .expect_err("API token on install=true must be refused even with session cookie");
    assert_eq!(tok_err.status_code(), StatusCode::FORBIDDEN);

    // 5. Cross-browser hijack on a valid install=true state is refused and leaves DB intact.
    let hijack_redirect = connect_redirect_with_config(
        state.clone(),
        jar_from_pairs(&[("fold_session", &session_id)]),
        "github".to_string(),
        ConnectQuery {
            token: None,
            install: true,
        },
        &config,
    )
    .await
    .unwrap();
    let hijack_state = extract_state_from_location(&hijack_redirect);
    let hijack_err = oauth_callback_with_config(
        state.clone(),
        CookieJar::new(),
        "github".to_string(),
        OAuthCallbackQuery {
            code: Some("hijack-code".to_string()),
            state: Some(hijack_state),
            error: None,
            error_description: None,
            installation_id: Some(999999),
            setup_action: Some("install".to_string()),
        },
        &config,
        Some(&endpoints),
    )
    .await
    .expect_err("install callback without initiating browser cookie must be refused");
    assert_eq!(hijack_err.status_code(), StatusCode::FORBIDDEN);
    assert_eq!(
        db::list_user_connected_accounts(&pool, &user_id)
            .await
            .unwrap()[0]
            .installation_id,
        Some(777100),
        "refused install callback must not change stored installation_id"
    );

    // 6. Signed-in user clicks Manage repository access (?install=true) and reinstalls as 777200.
    let manage_redirect = connect_redirect_with_config(
        state.clone(),
        jar_from_pairs(&[("fold_session", &session_id)]),
        "github".to_string(),
        ConnectQuery {
            token: None,
            install: true,
        },
        &config,
    )
    .await
    .expect("signed-in Manage repository access redirect should succeed");
    assert_eq!(manage_redirect.status(), StatusCode::TEMPORARY_REDIRECT);
    let manage_url = location_url(&manage_redirect);
    assert_eq!(manage_url.host_str(), Some("github.com"));
    assert_eq!(manage_url.path(), "/apps/my-fold-app/installations/new");

    let manage_state = extract_state_from_location(&manage_redirect);
    let (manage_cname, manage_cval) = parse_cookie_pair(&set_cookie_headers(&manage_redirect)[0]);

    mock.installations.write().unwrap().insert(
        777200,
        vec![mock_repo_json(202, "owner-reinstall", "repo-v2")],
    );

    let manage_cb = oauth_callback_with_config(
        state,
        jar_from_pairs(&[(&manage_cname, &manage_cval)]),
        "github".to_string(),
        OAuthCallbackQuery {
            code: Some("reinstall-code-2".to_string()),
            state: Some(manage_state),
            error: None,
            error_description: None,
            installation_id: Some(777200),
            setup_action: Some("install".to_string()),
        },
        &config,
        Some(&endpoints),
    )
    .await
    .expect("reinstall callback with state and browser cookie must succeed");
    assert_eq!(manage_cb.status(), StatusCode::OK);

    let updated_accounts = db::list_user_connected_accounts(&pool, &user_id)
        .await
        .unwrap();
    assert_eq!(updated_accounts.len(), 1);
    assert_eq!(
        updated_accounts[0].installation_id,
        Some(777200),
        "reinstalling through Manage repository access must replace the stale installation_id"
    );

    // 7. Repo listing immediately uses the new installation_id (777200) and succeeds.
    let repos_after = server
        .get(&format!("/auth/connections/{}/repos", conn.id))
        .add_header(COOKIE, session_header)
        .await;
    assert_eq!(repos_after.status_code(), StatusCode::OK);
    let repos_after_json: serde_json::Value = repos_after.json();
    assert_eq!(
        repos_after_json["repos"][0]["full_name"],
        "owner-reinstall/repo-v2"
    );
}

#[tokio::test]
async fn github_app_second_user_installs_via_manage_button_and_trims_public_url_slash() {
    let pool = common::setup_test_db().await;
    let mock_b = start_mock_github_with_installations(
        99402,
        "second-user",
        "second-user@example.com",
        vec![
            (888100, vec![mock_repo_json(301, "first-user", "repo-a")]),
            (888200, vec![mock_repo_json(302, "second-user", "repo-b")]),
        ],
    )
    .await;

    let mut state = common::build_test_state(pool.clone()).await;
    state.github = Arc::new(fold_core::services::GitHubService::with_api_url(
        mock_b.base_url.clone(),
    ));
    let app = Router::new()
        .merge(fold_core::api::routes(state.clone()))
        .with_state(state.clone());
    let server = axum_test::TestServer::new(app).expect("build test server");

    // Trailing slash on PUBLIC_URL verifies slash trimming across redirects and token exchange.
    let mut config = test_config_with_github_app("my-fold-app", Some("true"));
    config.server.public_url = "http://localhost:8765/".to_string();
    let endpoints_b = OAuthEndpointOverrides {
        github_token_url: Some(mock_b.token_url.clone()),
        github_userinfo_url: Some(mock_b.userinfo_url.clone()),
    };

    // Seed User A who already installed the GitHub App (installation_id = 888100).
    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES ('u-first-user', 'github', '99401', 'first@example.com', 'First User', 'admin', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();
    db::create_or_update_connected_account(
        &pool,
        CreateConnectedAccount {
            id: "conn-first-user".to_string(),
            user_id: "u-first-user".to_string(),
            provider: "github".to_string(),
            provider_user_id: "99401".to_string(),
            provider_username: "first-user".to_string(),
            access_token: "ghu_first".to_string(),
            refresh_token: Some("ghr_first".to_string()),
            token_expires_at: None,
            refresh_token_expires_at: None,
            installation_id: Some(888100),
            scopes: None,
        },
    )
    .await
    .unwrap();

    // 1. Second person (User B) signs in: redirected to OAuth authorise (no install page, no //).
    let login_b_redirect = login_redirect_with_config(
        state.clone(),
        CookieJar::new(),
        "github".to_string(),
        &config,
    )
    .await
    .unwrap();
    let login_b_url = location_url(&login_b_redirect);
    assert_eq!(login_b_url.path(), "/login/oauth/authorize");
    let login_b_query: std::collections::HashMap<String, String> =
        login_b_url.query_pairs().into_owned().collect();
    assert_eq!(
        login_b_query.get("redirect_uri").map(String::as_str),
        Some("http://localhost:8765/auth/callback/github")
    );

    let login_b_state = extract_state_from_location(&login_b_redirect);
    let (login_b_cname, login_b_cval) =
        parse_cookie_pair(&set_cookie_headers(&login_b_redirect)[0]);
    let login_b_cb = oauth_callback_with_config(
        state.clone(),
        jar_from_pairs(&[(&login_b_cname, &login_b_cval)]),
        "github".to_string(),
        callback_query(&login_b_state),
        &config,
        Some(&endpoints_b),
    )
    .await
    .unwrap();
    let session_b = extract_session_cookie(&login_b_cb);
    assert_eq!(
        *mock_b.redirect_uris.read().unwrap(),
        vec!["http://localhost:8765/auth/callback/github".to_string()],
        "token exchange must also trim trailing slash from PUBLIC_URL"
    );

    let (user_b_id,): (String,) =
        sqlx::query_as("SELECT id FROM users WHERE provider = 'github' AND subject = '99402'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let conn_b = db::list_user_connected_accounts(&pool, &user_b_id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(conn_b.installation_id, None);

    // Normal reconnect (install=false) keeps OAuth authorise and trims PUBLIC_URL trailing slash.
    let reconnect_b = connect_redirect_with_config(
        state.clone(),
        jar_from_pairs(&[("fold_session", &session_b)]),
        "github".to_string(),
        ConnectQuery {
            token: None,
            install: false,
        },
        &config,
    )
    .await
    .unwrap();
    let reconnect_url = location_url(&reconnect_b);
    assert_eq!(reconnect_url.path(), "/login/oauth/authorize");
    let reconnect_query: std::collections::HashMap<String, String> =
        reconnect_url.query_pairs().into_owned().collect();
    assert_eq!(
        reconnect_query.get("redirect_uri").map(String::as_str),
        Some("http://localhost:8765/auth/callback/github")
    );

    // 2. User B starts Manage repository access (?install=true) to install on their own account.
    let manage_b_redirect = connect_redirect_with_config(
        state.clone(),
        jar_from_pairs(&[("fold_session", &session_b)]),
        "github".to_string(),
        ConnectQuery {
            token: None,
            install: true,
        },
        &config,
    )
    .await
    .unwrap();
    assert_eq!(
        location_url(&manage_b_redirect).path(),
        "/apps/my-fold-app/installations/new"
    );
    let manage_b_state = extract_state_from_location(&manage_b_redirect);
    let (manage_b_cname, manage_b_cval) =
        parse_cookie_pair(&set_cookie_headers(&manage_b_redirect)[0]);
    assert_eq!(manage_b_cname, oauth_state_cookie_name(&manage_b_state));
    assert_eq!(manage_b_cval, oauth_state_cookie_value(&manage_b_state));

    // Cross-user attempt: another browser with a different state cookie cannot hijack User B's state.
    let wrong_browser_err = oauth_callback_with_config(
        state.clone(),
        jar_for_state("state-belonging-to-user-a"),
        "github".to_string(),
        OAuthCallbackQuery {
            code: Some("stolen-code".to_string()),
            state: Some(manage_b_state),
            error: None,
            error_description: None,
            installation_id: Some(888999),
            setup_action: Some("install".to_string()),
        },
        &config,
        Some(&endpoints_b),
    )
    .await
    .expect_err("callback with another user's cookie must be refused");
    assert_eq!(wrong_browser_err.status_code(), StatusCode::FORBIDDEN);

    // 3. User B completes Manage repository access in their own browser with installation_id = 888200.
    let manage_b_redirect_2 = connect_redirect_with_config(
        state.clone(),
        jar_from_pairs(&[("fold_session", &session_b)]),
        "github".to_string(),
        ConnectQuery {
            token: None,
            install: true,
        },
        &config,
    )
    .await
    .unwrap();
    let manage_b_state_2 = extract_state_from_location(&manage_b_redirect_2);
    let (manage_b_cname_2, manage_b_cval_2) =
        parse_cookie_pair(&set_cookie_headers(&manage_b_redirect_2)[0]);

    let manage_b_cb = oauth_callback_with_config(
        state,
        jar_from_pairs(&[(&manage_b_cname_2, &manage_b_cval_2)]),
        "github".to_string(),
        OAuthCallbackQuery {
            code: Some("user-b-install-code".to_string()),
            state: Some(manage_b_state_2),
            error: None,
            error_description: None,
            installation_id: Some(888200),
            setup_action: Some("install".to_string()),
        },
        &config,
        Some(&endpoints_b),
    )
    .await
    .expect("User B install callback with matching browser cookie must succeed");
    assert_eq!(manage_b_cb.status(), StatusCode::OK);

    // User B gets 888200 and lists User B's repos; User A remains untouched at 888100.
    let user_b_accounts = db::list_user_connected_accounts(&pool, &user_b_id)
        .await
        .unwrap();
    assert_eq!(user_b_accounts.len(), 1);
    assert_eq!(user_b_accounts[0].installation_id, Some(888200));

    let user_a_accounts = db::list_user_connected_accounts(&pool, "u-first-user")
        .await
        .unwrap();
    assert_eq!(user_a_accounts.len(), 1);
    assert_eq!(user_a_accounts[0].installation_id, Some(888100));

    let repos_b = server
        .get(&format!("/auth/connections/{}/repos", conn_b.id))
        .add_header(
            COOKIE,
            HeaderValue::from_str(&format!("fold_session={session_b}")).unwrap(),
        )
        .await;
    assert_eq!(repos_b.status_code(), StatusCode::OK);
    let repos_b_json: serde_json::Value = repos_b.json();
    assert_eq!(repos_b_json["repos"][0]["full_name"], "second-user/repo-b");
}

#[tokio::test]
async fn trailing_slash_public_url_matches_between_authorize_and_exchange_for_app_and_non_app_providers(
) {
    let pool = common::setup_test_db().await;
    let state = common::build_test_state(pool.clone()).await;
    let mock =
        start_mock_github_with_installations(99501, "slash-user", "slash@example.com", vec![])
            .await;
    let endpoints = OAuthEndpointOverrides {
        github_token_url: Some(mock.token_url.clone()),
        github_userinfo_url: Some(mock.userinfo_url.clone()),
    };

    // 1. Non-App providers (legacy GitHub OAuth App without app_slug, plus GitLab)
    // must keep 0.6.4 untrimmed PUBLIC_URL so authorize and token-exchange redirect_uri match.
    let mut non_app_config = test_config_with_vars(vec![
        (
            "AUTH_PROVIDER_GITHUB_TYPE".to_string(),
            "github".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITHUB_CLIENT_ID".to_string(),
            "legacy-gh-id".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITHUB_CLIENT_SECRET".to_string(),
            "legacy-gh-secret".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITHUB_ENABLED".to_string(),
            "true".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITHUB_ALLOW_NEW_USERS".to_string(),
            "true".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITLAB_TYPE".to_string(),
            "gitlab".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITLAB_ISSUER".to_string(),
            mock.base_url.clone(),
        ),
        (
            "AUTH_PROVIDER_GITLAB_CLIENT_ID".to_string(),
            "gitlab-id".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITLAB_CLIENT_SECRET".to_string(),
            "gitlab-secret".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITLAB_ENABLED".to_string(),
            "true".to_string(),
        ),
        (
            "AUTH_PROVIDER_GITLAB_ALLOW_NEW_USERS".to_string(),
            "true".to_string(),
        ),
    ]);
    non_app_config.server.public_url = "https://fold.example.com/".to_string();

    // Legacy GitHub OAuth App: login authorize, token exchange, and connect authorize all match.
    let gh_login = login_redirect_with_config(
        state.clone(),
        CookieJar::new(),
        "github".to_string(),
        &non_app_config,
    )
    .await
    .unwrap();
    let gh_login_uri = location_url(&gh_login)
        .query_pairs()
        .find(|(k, _)| k == "redirect_uri")
        .map(|(_, v)| v.into_owned())
        .unwrap();
    assert_eq!(
        gh_login_uri,
        "https://fold.example.com//auth/callback/github"
    );

    let gh_state = extract_state_from_location(&gh_login);
    let (gh_cname, gh_cval) = parse_cookie_pair(&set_cookie_headers(&gh_login)[0]);
    let gh_cb = oauth_callback_with_config(
        state.clone(),
        jar_from_pairs(&[(&gh_cname, &gh_cval)]),
        "github".to_string(),
        callback_query(&gh_state),
        &non_app_config,
        Some(&endpoints),
    )
    .await
    .unwrap();
    let session_id = extract_session_cookie(&gh_cb);
    assert_eq!(
        mock.redirect_uris
            .read()
            .unwrap()
            .last()
            .map(String::as_str),
        Some(gh_login_uri.as_str()),
        "legacy GitHub OAuth App token exchange redirect_uri must match authorize URL"
    );

    let gh_connect = connect_redirect_with_config(
        state.clone(),
        jar_from_pairs(&[("fold_session", &session_id)]),
        "github".to_string(),
        ConnectQuery {
            token: None,
            install: false,
        },
        &non_app_config,
    )
    .await
    .unwrap();
    let gh_connect_uri = location_url(&gh_connect)
        .query_pairs()
        .find(|(k, _)| k == "redirect_uri")
        .map(|(_, v)| v.into_owned())
        .unwrap();
    assert_eq!(gh_connect_uri, gh_login_uri);

    // GitLab: login authorize, token exchange, and connect authorize all match untrimmed.
    let gl_login = login_redirect_with_config(
        state.clone(),
        CookieJar::new(),
        "gitlab".to_string(),
        &non_app_config,
    )
    .await
    .unwrap();
    let gl_login_uri = location_url(&gl_login)
        .query_pairs()
        .find(|(k, _)| k == "redirect_uri")
        .map(|(_, v)| v.into_owned())
        .unwrap();
    assert_eq!(
        gl_login_uri,
        "https://fold.example.com//auth/callback/gitlab"
    );

    let gl_state = extract_state_from_location(&gl_login);
    let (gl_cname, gl_cval) = parse_cookie_pair(&set_cookie_headers(&gl_login)[0]);
    let gl_cb = oauth_callback_with_config(
        state.clone(),
        jar_from_pairs(&[(&gl_cname, &gl_cval)]),
        "gitlab".to_string(),
        callback_query(&gl_state),
        &non_app_config,
        None,
    )
    .await
    .unwrap();
    assert_eq!(gl_cb.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        mock.redirect_uris
            .read()
            .unwrap()
            .last()
            .map(String::as_str),
        Some(gl_login_uri.as_str()),
        "GitLab token exchange redirect_uri must match authorize URL"
    );

    let gl_connect = connect_redirect_with_config(
        state.clone(),
        jar_from_pairs(&[("fold_session", &session_id)]),
        "gitlab".to_string(),
        ConnectQuery {
            token: None,
            install: false,
        },
        &non_app_config,
    )
    .await
    .unwrap();
    let gl_connect_uri = location_url(&gl_connect)
        .query_pairs()
        .find(|(k, _)| k == "redirect_uri")
        .map(|(_, v)| v.into_owned())
        .unwrap();
    assert_eq!(gl_connect_uri, gl_login_uri);

    // 2. GitHub App (app_slug set): authorize, connect, and token exchange all trim the slash and match.
    let mut app_config = test_config_with_github_app("my-fold-app", Some("true"));
    app_config.server.public_url = "https://fold.example.com/".to_string();
    sqlx::query("UPDATE connected_accounts SET installation_id = 995001 WHERE provider = 'github'")
        .execute(&pool)
        .await
        .unwrap();

    let app_login = login_redirect_with_config(
        state.clone(),
        CookieJar::new(),
        "github".to_string(),
        &app_config,
    )
    .await
    .unwrap();
    let app_login_uri = location_url(&app_login)
        .query_pairs()
        .find(|(k, _)| k == "redirect_uri")
        .map(|(_, v)| v.into_owned())
        .unwrap();
    assert_eq!(
        app_login_uri,
        "https://fold.example.com/auth/callback/github"
    );

    let app_state = extract_state_from_location(&app_login);
    let (app_cname, app_cval) = parse_cookie_pair(&set_cookie_headers(&app_login)[0]);
    let app_cb = oauth_callback_with_config(
        state.clone(),
        jar_from_pairs(&[(&app_cname, &app_cval)]),
        "github".to_string(),
        callback_query(&app_state),
        &app_config,
        Some(&endpoints),
    )
    .await
    .unwrap();
    assert_eq!(app_cb.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        mock.redirect_uris
            .read()
            .unwrap()
            .last()
            .map(String::as_str),
        Some(app_login_uri.as_str()),
        "GitHub App token exchange redirect_uri must match trimmed authorize URL"
    );

    let app_connect = connect_redirect_with_config(
        state,
        jar_from_pairs(&[("fold_session", &session_id)]),
        "github".to_string(),
        ConnectQuery {
            token: None,
            install: false,
        },
        &app_config,
    )
    .await
    .unwrap();
    let app_connect_uri = location_url(&app_connect)
        .query_pairs()
        .find(|(k, _)| k == "redirect_uri")
        .map(|(_, v)| v.into_owned())
        .unwrap();
    assert_eq!(app_connect_uri, app_login_uri);
}
