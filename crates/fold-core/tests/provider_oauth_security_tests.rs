//! Integration tests for T-a3948ac0333c:
//! - Public `/providers/oauth/callback` route is removed (unauthenticated gets 401,
//!   authenticated admin gets 404, provider credentials cannot be mutated)
//! - `/providers/:type/:name/oauth/authorize` refuses unauthenticated callers (401),
//!   non-admin members (403), and project-scoped admin tokens (403)
//! - Global admins can start the authorize flow via session cookie, query API key, or
//!   Bearer header, and `provider_oauth_states.user_id` records the initiating admin
//! - Arbitrary `redirect_uri` values are rejected (400)
//! - Admin-only Claude Code import route remains admin-gated (401/403/200)
//! - Existing databases without `provider_oauth_states.user_id` migrate cleanly on startup

mod common;

use axum::http::header::{AUTHORIZATION, COOKIE, LOCATION};
use axum::http::{HeaderValue, StatusCode};
use chrono::{Duration, Utc};
use fold_core::db::{self, CreateProviderOAuthState};
use serde_json::json;

async fn insert_user(pool: &db::DbPool, id: &str, role: &str) {
    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES (?, 'local', ?, ?, ?, ?, datetime('now'))
        "#,
    )
    .bind(id)
    .bind(id)
    .bind(format!("{id}@example.com"))
    .bind(id)
    .bind(role)
    .execute(pool)
    .await
    .expect("insert user");
}

async fn insert_session(pool: &db::DbPool, session_id: &str, user_id: &str) {
    let expires = (Utc::now() + Duration::days(1)).to_rfc3339();
    sqlx::query("INSERT INTO sessions (id, user_id, expires_at) VALUES (?, ?, ?)")
        .bind(session_id)
        .bind(user_id)
        .bind(expires)
        .execute(pool)
        .await
        .expect("insert session");
}

#[tokio::test]
async fn unauthenticated_caller_refused_at_provider_oauth_authorize() {
    let (server, pool) = common::build_test_app().await;

    let resp = server
        .get("/providers/llm/anthropic/oauth/authorize")
        .add_query_param("mode", "console")
        .await;

    assert_eq!(resp.status_code(), StatusCode::UNAUTHORIZED);

    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM provider_oauth_states")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        count, 0,
        "unauthenticated caller must not create provider_oauth_states rows"
    );
}

#[tokio::test]
async fn unauthenticated_caller_refused_at_removed_provider_oauth_callback() {
    let (server, pool) = common::build_test_app().await;
    let admin_key = common::create_test_token(&pool, "test-user", None).await;

    // Seed an existing anthropic provider and a pending OAuth state row
    sqlx::query(
        r#"
        INSERT INTO llm_providers (id, name, enabled, priority, auth_type, config, created_at, updated_at)
        VALUES ('prov-anth', 'anthropic', 1, 1, 'oauth', '{}', datetime('now'), datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    db::create_provider_oauth_state(
        &pool,
        CreateProviderOAuthState {
            id: "state-id-1".to_string(),
            state: "existing-state".to_string(),
            provider_type: "llm".to_string(),
            provider_name: "anthropic".to_string(),
            pkce_verifier: Some("verifier".to_string()),
            redirect_uri: Some("https://console.anthropic.com/oauth/code/callback".to_string()),
            user_id: Some("test-user".to_string()),
            expires_at: Utc::now() + Duration::minutes(10),
        },
    )
    .await
    .unwrap();

    // Unauthenticated outsider is rejected (unmatched route hits auth-guarded fallback -> 401)
    let resp_unauth = server
        .get("/providers/oauth/callback")
        .add_query_params(&[("code", "attacker-code"), ("state", "existing-state")])
        .await;
    assert_eq!(
        resp_unauth.status_code(),
        StatusCode::UNAUTHORIZED,
        "unauthenticated caller must be refused at removed /providers/oauth/callback"
    );

    // Even an authenticated admin gets 404 because the callback route is removed
    let resp_admin = server
        .get("/providers/oauth/callback")
        .add_query_params(&[("code", "attacker-code"), ("state", "existing-state")])
        .add_header(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {admin_key}")).unwrap(),
        )
        .await;
    assert_eq!(
        resp_admin.status_code(),
        StatusCode::NOT_FOUND,
        "public /providers/oauth/callback route must be completely removed"
    );

    let (oauth_token,): (Option<String>,) =
        sqlx::query_as("SELECT oauth_access_token FROM llm_providers WHERE id = 'prov-anth'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        oauth_token.is_none(),
        "provider credentials must remain untouched"
    );
}

#[tokio::test]
async fn non_admin_member_refused_at_provider_oauth_authorize() {
    let (server, pool) = common::build_test_app().await;
    insert_user(&pool, "u-member", "member").await;
    insert_session(&pool, "sess-member", "u-member").await;
    let member_key = common::create_test_token(&pool, "u-member", None).await;

    // 1. Bearer header
    let r1 = server
        .get("/providers/llm/anthropic/oauth/authorize")
        .add_query_param("mode", "console")
        .add_header(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {member_key}")).unwrap(),
        )
        .await;
    assert_eq!(r1.status_code(), StatusCode::FORBIDDEN);

    // 2. Query parameter
    let r2 = server
        .get("/providers/llm/anthropic/oauth/authorize")
        .add_query_params(&[("mode", "console"), ("token", member_key.as_str())])
        .await;
    assert_eq!(r2.status_code(), StatusCode::FORBIDDEN);

    // 3. Session cookie
    let r3 = server
        .get("/providers/llm/anthropic/oauth/authorize")
        .add_query_param("mode", "console")
        .add_header(COOKIE, HeaderValue::from_static("fold_session=sess-member"))
        .await;
    assert_eq!(r3.status_code(), StatusCode::FORBIDDEN);

    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM provider_oauth_states")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn project_scoped_admin_token_refused_at_provider_oauth_authorize() {
    let (server, pool) = common::build_test_app().await;
    // test-user is global admin; issue a project-scoped API key for it
    let scoped_key = common::create_test_token(&pool, "test-user", Some(r#"["proj-1"]"#)).await;

    let r1 = server
        .get("/providers/llm/anthropic/oauth/authorize")
        .add_query_param("mode", "console")
        .add_header(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {scoped_key}")).unwrap(),
        )
        .await;
    assert_eq!(r1.status_code(), StatusCode::FORBIDDEN);

    let r2 = server
        .get("/providers/llm/anthropic/oauth/authorize")
        .add_query_params(&[("mode", "console"), ("token", scoped_key.as_str())])
        .await;
    assert_eq!(r2.status_code(), StatusCode::FORBIDDEN);

    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM provider_oauth_states")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn invalid_explicit_credentials_do_not_fall_back_to_admin_session() {
    let (server, pool) = common::build_test_app().await;
    insert_session(&pool, "sess-admin", "test-user").await;

    let r1 = server
        .get("/providers/llm/anthropic/oauth/authorize")
        .add_query_param("mode", "console")
        .add_header(AUTHORIZATION, HeaderValue::from_static("Bearer fold_invalid"))
        .add_header(COOKIE, HeaderValue::from_static("fold_session=sess-admin"))
        .await;
    assert_eq!(r1.status_code(), StatusCode::UNAUTHORIZED);

    let r2 = server
        .get("/providers/llm/anthropic/oauth/authorize")
        .add_query_params(&[("mode", "console"), ("token", "fold_invalid")])
        .add_header(COOKIE, HeaderValue::from_static("fold_session=sess-admin"))
        .await;
    assert_eq!(r2.status_code(), StatusCode::UNAUTHORIZED);

    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM provider_oauth_states")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn admin_authorizes_via_session_query_key_and_bearer_and_records_user_id() {
    let (server, pool) = common::build_test_app().await;
    insert_session(&pool, "sess-admin-ok", "test-user").await;
    let admin_key = common::create_test_token(&pool, "test-user", None).await;

    // 1. Session cookie (how fold-ui opens the URL when signed in via OAuth session)
    let r1 = server
        .get("/providers/llm/anthropic/oauth/authorize")
        .add_query_param("mode", "console")
        .add_header(
            COOKIE,
            HeaderValue::from_static("fold_session=sess-admin-ok"),
        )
        .await;
    assert_eq!(r1.status_code(), StatusCode::SEE_OTHER);
    let loc1 = r1.headers().get(LOCATION).unwrap().to_str().unwrap();
    assert!(loc1.starts_with("https://console.anthropic.com/oauth/authorize?"));
    assert!(loc1.contains("redirect_uri=https%3A%2F%2Fconsole.anthropic.com%2Foauth%2Fcode%2Fcallback"));

    // 2. Query parameter (browser navigation with API key)
    let r2 = server
        .get("/providers/llm/anthropic/oauth/authorize")
        .add_query_params(&[("mode", "max"), ("token", admin_key.as_str())])
        .await;
    assert_eq!(r2.status_code(), StatusCode::SEE_OTHER);
    let loc2 = r2.headers().get(LOCATION).unwrap().to_str().unwrap();
    assert!(loc2.starts_with("https://claude.ai/oauth/authorize?"));

    // 3. Authorization Bearer header
    let r3 = server
        .get("/providers/llm/anthropic/oauth/authorize")
        .add_query_param("mode", "console")
        .add_header(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {admin_key}")).unwrap(),
        )
        .await;
    assert_eq!(r3.status_code(), StatusCode::SEE_OTHER);

    let rows: Vec<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT user_id, redirect_uri FROM provider_oauth_states")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(rows.len(), 3);
    for (uid, redirect_uri) in rows {
        assert_eq!(
            uid.as_deref(),
            Some("test-user"),
            "provider_oauth_states must record the initiating admin user_id"
        );
        assert_eq!(
            redirect_uri.as_deref(),
            Some("https://console.anthropic.com/oauth/code/callback")
        );
    }
}

#[tokio::test]
async fn admin_arbitrary_redirect_uri_refused() {
    let (server, pool) = common::build_test_app().await;
    let admin_key = common::create_test_token(&pool, "test-user", None).await;

    let resp = server
        .get("/providers/llm/anthropic/oauth/authorize")
        .add_query_params(&[
            ("mode", "console"),
            ("redirect_uri", "https://evil.example/cb"),
            ("token", admin_key.as_str()),
        ])
        .await;
    assert_eq!(resp.status_code(), StatusCode::BAD_REQUEST);

    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM provider_oauth_states")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn claudecode_import_remains_admin_only() {
    let (server, pool) = common::build_test_app().await;
    insert_user(&pool, "u-member-cc", "member").await;
    let member_key = common::create_test_token(&pool, "u-member-cc", None).await;
    let admin_key = common::create_test_token(&pool, "test-user", None).await;

    let payload = json!({
        "access_token": "test-claudecode-access-token",
        "subscription_type": "max"
    });

    // Unauthenticated -> 401
    let r_unauth = server
        .post("/providers/llm/claudecode/import")
        .json(&payload)
        .await;
    assert_eq!(r_unauth.status_code(), StatusCode::UNAUTHORIZED);

    // Non-admin member -> 403
    let r_member = server
        .post("/providers/llm/claudecode/import")
        .add_header(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {member_key}")).unwrap(),
        )
        .json(&payload)
        .await;
    assert_eq!(r_member.status_code(), StatusCode::FORBIDDEN);

    // Admin -> 200
    let r_admin = server
        .post("/providers/llm/claudecode/import")
        .add_header(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {admin_key}")).unwrap(),
        )
        .json(&payload)
        .await;
    assert_eq!(r_admin.status_code(), StatusCode::OK);
}

#[tokio::test]
async fn legacy_database_without_user_id_column_migrates_cleanly() {
    let pool = db::init_pool(":memory:").await.unwrap();

    // Create legacy provider_oauth_states table without user_id column (pre-T-a3948ac0333c)
    sqlx::query(
        r#"
        CREATE TABLE provider_oauth_states (
            id TEXT PRIMARY KEY,
            state TEXT UNIQUE NOT NULL,
            provider_type TEXT NOT NULL,
            provider_name TEXT NOT NULL,
            pkce_verifier TEXT,
            redirect_uri TEXT,
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            expires_at TEXT NOT NULL
        )
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    // Running startup schema + additive migrations must add user_id cleanly
    db::migrate(&pool).await.unwrap();

    let row = db::create_provider_oauth_state(
        &pool,
        CreateProviderOAuthState {
            id: "mig-1".to_string(),
            state: "mig-state".to_string(),
            provider_type: "llm".to_string(),
            provider_name: "anthropic".to_string(),
            pkce_verifier: Some("pkce".to_string()),
            redirect_uri: Some("https://console.anthropic.com/oauth/code/callback".to_string()),
            user_id: Some("admin-1".to_string()),
            expires_at: Utc::now() + Duration::minutes(10),
        },
    )
    .await
    .expect("inserting state with user_id after migration must succeed");

    assert_eq!(row.user_id.as_deref(), Some("admin-1"));
}
