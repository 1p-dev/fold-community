//! Integration tests for browser-cookie-only sessions (no Bearer header):
//! - `require_auth` (`middleware/mod.rs` `validate_session_internal`) resolves `users.display_name`
//!   so cookie-only requests succeed on `/auth/me`, protected routes (`/status`), and admin routes
//!   (`/providers/llm`)
//! - `require_session` (`middleware/session_auth.rs` `validate_session`) resolves `users.display_name`
//!   so `POST /auth/logout` succeeds without a database error, deletes the session, and clears the cookie
//! - Expired, unknown, and logged-out sessions are refused with 401; non-admin sessions get 403 on admin routes

mod common;

use axum::http::header::{AUTHORIZATION, COOKIE, ORIGIN, REFERER, SET_COOKIE};
use axum::http::{HeaderValue, StatusCode};
use chrono::{Duration, Utc};
use serde_json::{json, Value};

fn expected_public_origin() -> String {
    url::Url::parse(&fold_core::config::config().server.public_url)
        .expect("valid PUBLIC_URL")
        .origin()
        .ascii_serialization()
}

async fn insert_session(pool: &fold_core::db::DbPool, session_id: &str, user_id: &str, expires_in: Duration) {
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
async fn cookie_only_session_passes_auth_me_protected_route_and_logout() {
    let (server, pool) = common::build_test_app().await;
    insert_session(&pool, "sess-cookie-admin", "test-user", Duration::days(1)).await;
    let cookie = HeaderValue::from_static("fold_session=sess-cookie-admin");

    // 1. /auth/me with cookie only (no Authorization header)
    let me_resp = server
        .get("/auth/me")
        .add_header(COOKIE, cookie.clone())
        .await;
    assert_eq!(me_resp.status_code(), StatusCode::OK);
    let me_body: Value = me_resp.json();
    assert_eq!(me_body["id"], "test-user");
    assert_eq!(me_body["name"], "Test User");
    assert_eq!(me_body["roles"][0], "admin");

    // 2. Protected route (/status) and admin route (/providers/llm) with cookie only
    let status_resp = server
        .get("/status")
        .add_header(COOKIE, cookie.clone())
        .await;
    assert_eq!(status_resp.status_code(), StatusCode::OK);

    let providers_resp = server
        .get("/providers/llm")
        .add_header(COOKIE, cookie.clone())
        .await;
    assert_eq!(providers_resp.status_code(), StatusCode::OK);

    // 3. POST /auth/logout with cookie only (exercises require_session / session_auth.rs)
    let logout_resp = server
        .post("/auth/logout")
        .add_header(COOKIE, cookie.clone())
        .await;
    assert_eq!(logout_resp.status_code(), StatusCode::OK);

    let clear_cookie = logout_resp
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|h| h.starts_with("fold_session=") && h.to_ascii_lowercase().contains("max-age=0"));
    assert!(clear_cookie, "logout must clear fold_session cookie");

    let (remaining,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM sessions WHERE id = 'sess-cookie-admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(remaining, 0, "logout must delete the session row");

    // 4. Same cookie must now be rejected on /auth/me
    let after_logout = server
        .get("/auth/me")
        .add_header(COOKIE, cookie)
        .await;
    assert_eq!(after_logout.status_code(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn cookie_only_non_admin_allowed_on_me_and_logout_refused_on_admin_route() {
    let (server, pool) = common::build_test_app().await;
    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES ('u-cookie-member', 'local', 'u-cookie-member', 'member@example.com', 'Member Name', 'member', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();
    insert_session(
        &pool,
        "sess-cookie-member",
        "u-cookie-member",
        Duration::days(1),
    )
    .await;
    let cookie = HeaderValue::from_static("fold_session=sess-cookie-member");

    let me_resp = server
        .get("/auth/me")
        .add_header(COOKIE, cookie.clone())
        .await;
    assert_eq!(me_resp.status_code(), StatusCode::OK);
    let me_body: Value = me_resp.json();
    assert_eq!(me_body["id"], "u-cookie-member");
    assert_eq!(me_body["name"], "Member Name");
    assert_eq!(me_body["roles"][0], "member");

    let admin_resp = server
        .get("/providers/llm")
        .add_header(COOKIE, cookie.clone())
        .await;
    assert_eq!(admin_resp.status_code(), StatusCode::FORBIDDEN);

    let logout_resp = server
        .post("/auth/logout")
        .add_header(COOKIE, cookie)
        .await;
    assert_eq!(logout_resp.status_code(), StatusCode::OK);
}

#[tokio::test]
async fn cookie_only_expired_and_unknown_sessions_refused() {
    let (server, pool) = common::build_test_app().await;
    insert_session(
        &pool,
        "sess-cookie-expired",
        "test-user",
        Duration::minutes(-5),
    )
    .await;

    let expired_cookie = HeaderValue::from_static("fold_session=sess-cookie-expired");
    assert_eq!(
        server
            .get("/auth/me")
            .add_header(COOKIE, expired_cookie.clone())
            .await
            .status_code(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        server
            .post("/auth/logout")
            .add_header(COOKIE, expired_cookie)
            .await
            .status_code(),
        StatusCode::UNAUTHORIZED
    );

    let unknown_cookie = HeaderValue::from_static("fold_session=sess-does-not-exist");
    assert_eq!(
        server
            .get("/auth/me")
            .add_header(COOKIE, unknown_cookie.clone())
            .await
            .status_code(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        server
            .post("/auth/logout")
            .add_header(COOKIE, unknown_cookie)
            .await
            .status_code(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn cross_origin_cookie_writes_refused() {
    let (server, pool) = common::build_test_app().await;
    insert_session(&pool, "sess-csrf-admin", "test-user", Duration::days(1)).await;
    let cookie = HeaderValue::from_static("fold_session=sess-csrf-admin");
    let matching_referer =
        HeaderValue::from_str(&format!("{}/settings/tokens", expected_public_origin())).unwrap();

    // Cross-origin Origin on POST
    let resp = server
        .post("/auth/tokens")
        .add_header(COOKIE, cookie.clone())
        .add_header(ORIGIN, HeaderValue::from_static("https://evil.example.com"))
        .json(&json!({ "name": "csrf-token" }))
        .await;
    assert_eq!(resp.status_code(), StatusCode::FORBIDDEN);

    // Different port on same host
    let resp = server
        .post("/auth/tokens")
        .add_header(COOKIE, cookie.clone())
        .add_header(ORIGIN, HeaderValue::from_static("http://localhost:9999"))
        .json(&json!({ "name": "csrf-port" }))
        .await;
    assert_eq!(resp.status_code(), StatusCode::FORBIDDEN);

    // Origin: null
    let resp = server
        .post("/auth/tokens")
        .add_header(COOKIE, cookie.clone())
        .add_header(ORIGIN, HeaderValue::from_static("null"))
        .json(&json!({ "name": "csrf-null" }))
        .await;
    assert_eq!(resp.status_code(), StatusCode::FORBIDDEN);

    // Cross-origin Origin must not fall back to a matching Referer
    let resp = server
        .post("/auth/tokens")
        .add_header(COOKIE, cookie.clone())
        .add_header(ORIGIN, HeaderValue::from_static("https://evil.example.com"))
        .add_header(REFERER, matching_referer)
        .json(&json!({ "name": "csrf-referer-fallback" }))
        .await;
    assert_eq!(resp.status_code(), StatusCode::FORBIDDEN);

    // Missing both Origin and Referer
    let resp = server
        .post("/auth/tokens")
        .add_header(COOKIE, cookie.clone())
        .json(&json!({ "name": "csrf-no-headers" }))
        .await;
    assert_eq!(resp.status_code(), StatusCode::FORBIDDEN);

    // Cross-origin Referer with no Origin
    let resp = server
        .post("/auth/tokens")
        .add_header(COOKIE, cookie.clone())
        .add_header(
            REFERER,
            HeaderValue::from_static("https://evil.example.com/attack"),
        )
        .json(&json!({ "name": "csrf-bad-referer" }))
        .await;
    assert_eq!(resp.status_code(), StatusCode::FORBIDDEN);

    // Confirm none of the rejected POSTs created a token
    let (token_count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM api_tokens WHERE user_id = 'test-user'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(token_count, 0);

    // PUT, PATCH, and DELETE are also refused by require_auth (403 before handler's 404)
    let put_resp = server
        .put("/providers/llm/nonexistent")
        .add_header(COOKIE, cookie.clone())
        .add_header(ORIGIN, HeaderValue::from_static("https://evil.example.com"))
        .json(&json!({}))
        .await;
    assert_eq!(put_resp.status_code(), StatusCode::FORBIDDEN);

    let patch_resp = server
        .patch("/users/nonexistent")
        .add_header(COOKIE, cookie.clone())
        .add_header(ORIGIN, HeaderValue::from_static("https://evil.example.com"))
        .json(&json!({}))
        .await;
    assert_eq!(patch_resp.status_code(), StatusCode::FORBIDDEN);

    let delete_resp = server
        .delete("/auth/tokens/nonexistent")
        .add_header(COOKIE, cookie.clone())
        .add_header(ORIGIN, HeaderValue::from_static("https://evil.example.com"))
        .await;
    assert_eq!(delete_resp.status_code(), StatusCode::FORBIDDEN);

    // Safe GET with a cross-origin Origin header remains allowed
    let get_resp = server
        .get("/auth/me")
        .add_header(COOKIE, cookie)
        .add_header(ORIGIN, HeaderValue::from_static("https://evil.example.com"))
        .await;
    assert_eq!(get_resp.status_code(), StatusCode::OK);
}

#[tokio::test]
async fn same_origin_cookie_writes_allowed() {
    let (server, pool) = common::build_test_app().await;
    insert_session(&pool, "sess-csrf-ok", "test-user", Duration::days(1)).await;
    let cookie = HeaderValue::from_static("fold_session=sess-csrf-ok");
    let same_origin = expected_public_origin();

    // POST with matching Origin succeeds
    let create_resp = server
        .post("/auth/tokens")
        .add_header(COOKIE, cookie.clone())
        .add_header(ORIGIN, HeaderValue::from_str(&same_origin).unwrap())
        .json(&json!({ "name": "same-origin-token" }))
        .await;
    assert_eq!(create_resp.status_code(), StatusCode::OK);
    let created: Value = create_resp.json();
    let token_id = created["id"].as_str().expect("created token id");

    // DELETE with no Origin and matching Referer succeeds
    let referer = HeaderValue::from_str(&format!("{same_origin}/settings/tokens")).unwrap();
    let delete_resp = server
        .delete(&format!("/auth/tokens/{token_id}"))
        .add_header(COOKIE, cookie)
        .add_header(REFERER, referer)
        .await;
    assert_eq!(delete_resp.status_code(), StatusCode::OK);
}

#[tokio::test]
async fn bearer_writes_allowed_from_any_origin() {
    let (server, pool) = common::build_test_app().await;
    let token = common::create_test_token(&pool, "test-user", None).await;
    let auth = common::bearer_auth(&token);

    // Bearer POST from an arbitrary cross-origin Origin is allowed
    let resp = server
        .post("/auth/tokens")
        .add_header(AUTHORIZATION, auth.clone())
        .add_header(ORIGIN, HeaderValue::from_static("https://evil.example.com"))
        .json(&json!({ "name": "bearer-cross-origin" }))
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);

    // Bearer POST with no Origin or Referer is allowed
    let resp = server
        .post("/auth/tokens")
        .add_header(AUTHORIZATION, auth.clone())
        .json(&json!({ "name": "bearer-no-origin" }))
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);

    // Bearer POST with a session cookie also present still follows the Bearer path
    insert_session(&pool, "sess-csrf-bearer", "test-user", Duration::days(1)).await;
    let resp = server
        .post("/auth/tokens")
        .add_header(AUTHORIZATION, auth)
        .add_header(COOKIE, HeaderValue::from_static("fold_session=sess-csrf-bearer"))
        .add_header(ORIGIN, HeaderValue::from_static("https://evil.example.com"))
        .json(&json!({ "name": "bearer-plus-cookie" }))
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);
}

#[tokio::test]
async fn non_admin_viewer_token_cannot_create_api_tokens() {
    let (server, pool) = common::build_test_app().await;
    let project_id =
        common::create_test_project(&pool, "viewer-mint-proj", "Viewer Mint Project").await;

    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES ('u-viewer-token', 'local', 'u-viewer-token', 'viewer@example.com', 'Viewer User', 'member', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();
    fold_core::db::add_project_member(&pool, &project_id, "u-viewer-token", "viewer", None)
        .await
        .unwrap();

    let viewer_token = common::create_test_token(&pool, "u-viewer-token", None).await;
    let viewer_auth = common::bearer_auth(&viewer_token);

    // Confirm the viewer token is live, can read its assigned project, and can
    // still list its own tokens after splitting GET/POST /auth/tokens.
    let read_resp = server
        .get(&format!("/projects/{project_id}"))
        .add_header(AUTHORIZATION, viewer_auth.clone())
        .await;
    assert_eq!(read_resp.status_code(), StatusCode::OK);

    let list_resp = server
        .get("/auth/tokens")
        .add_header(AUTHORIZATION, viewer_auth.clone())
        .await;
    assert_eq!(list_resp.status_code(), StatusCode::OK);

    // Query-parameter token is not accepted on POST /auth/tokens.
    let query_mint_resp = server
        .post(&format!("/auth/tokens?token={viewer_token}"))
        .json(&json!({ "name": "viewer-query-minted" }))
        .await;
    assert_eq!(query_mint_resp.status_code(), StatusCode::UNAUTHORIZED);

    // Presenting an unscoped non-admin API token must not mint another token.
    let mint_resp = server
        .post("/auth/tokens")
        .add_header(AUTHORIZATION, viewer_auth.clone())
        .json(&json!({ "name": "viewer-minted" }))
        .await;
    assert_eq!(mint_resp.status_code(), StatusCode::FORBIDDEN);

    // Disallowed token callers are rejected before JSON body extraction.
    let empty_body_resp = server
        .post("/auth/tokens")
        .add_header(AUTHORIZATION, viewer_auth.clone())
        .json(&json!({}))
        .await;
    assert_eq!(empty_body_resp.status_code(), StatusCode::FORBIDDEN);

    // Combining a non-admin Bearer token with a valid same-origin session cookie
    // still takes the authoritative Bearer path and is refused.
    insert_session(
        &pool,
        "sess-viewer-spliced",
        "u-viewer-token",
        Duration::days(1),
    )
    .await;
    let same_origin = HeaderValue::from_str(&expected_public_origin()).unwrap();
    let spliced_resp = server
        .post("/auth/tokens")
        .add_header(AUTHORIZATION, viewer_auth.clone())
        .add_header(
            COOKIE,
            HeaderValue::from_static("fold_session=sess-viewer-spliced"),
        )
        .add_header(ORIGIN, same_origin.clone())
        .json(&json!({ "name": "viewer-spliced" }))
        .await;
    assert_eq!(spliced_resp.status_code(), StatusCode::FORBIDDEN);

    // Combining a non-admin Bearer token with an admin browser session cookie
    // still follows the authoritative Bearer identity and is refused.
    insert_session(&pool, "sess-admin-spliced", "test-user", Duration::days(1)).await;
    let admin_cookie_spliced_resp = server
        .post("/auth/tokens")
        .add_header(AUTHORIZATION, viewer_auth)
        .add_header(
            COOKIE,
            HeaderValue::from_static("fold_session=sess-admin-spliced"),
        )
        .add_header(ORIGIN, same_origin)
        .json(&json!({ "name": "viewer-admin-cookie-spliced" }))
        .await;
    assert_eq!(
        admin_cookie_spliced_resp.status_code(),
        StatusCode::FORBIDDEN
    );

    // Project-scoped non-admin tokens also stay refused.
    let scoped_json = serde_json::to_string(&vec![project_id]).unwrap();
    let scoped_token = common::create_test_token(&pool, "u-viewer-token", Some(&scoped_json)).await;
    let scoped_resp = server
        .post("/auth/tokens")
        .add_header(AUTHORIZATION, common::bearer_auth(&scoped_token))
        .json(&json!({ "name": "viewer-scoped-mint" }))
        .await;
    assert_eq!(scoped_resp.status_code(), StatusCode::FORBIDDEN);

    // Only the two tokens inserted directly by the test exist; none were minted.
    let (token_count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM api_tokens WHERE user_id = 'u-viewer-token'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(token_count, 2);
}

#[tokio::test]
async fn non_admin_browser_session_can_create_own_api_token_only() {
    let (server, pool) = common::build_test_app().await;
    let project_id =
        common::create_test_project(&pool, "browser-viewer-proj", "Browser Viewer Project").await;

    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES
            ('u-browser-viewer', 'local', 'u-browser-viewer', 'bviewer@example.com', 'Browser Viewer', 'member', datetime('now')),
            ('u-browser-other', 'local', 'u-browser-other', 'other@example.com', 'Other User', 'member', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();
    fold_core::db::add_project_member(&pool, &project_id, "u-browser-viewer", "viewer", None)
        .await
        .unwrap();
    insert_session(
        &pool,
        "sess-browser-viewer",
        "u-browser-viewer",
        Duration::days(1),
    )
    .await;

    let cookie = HeaderValue::from_static("fold_session=sess-browser-viewer");
    let same_origin = HeaderValue::from_str(&expected_public_origin()).unwrap();

    // Same-origin signed-in browser session can mint a token for itself.
    let create_resp = server
        .post("/auth/tokens")
        .add_header(COOKIE, cookie.clone())
        .add_header(ORIGIN, same_origin.clone())
        .json(&json!({ "name": "browser-session-token" }))
        .await;
    assert_eq!(create_resp.status_code(), StatusCode::OK);
    let created: Value = create_resp.json();
    assert_eq!(created["name"], "browser-session-token");
    let minted_token = created["token"].as_str().expect("minted token string");
    assert!(minted_token.starts_with("fold_"));

    // The non-admin browser session can still list its own tokens.
    let list_resp = server
        .get("/auth/tokens")
        .add_header(COOKIE, cookie.clone())
        .await;
    assert_eq!(list_resp.status_code(), StatusCode::OK);
    let list_body: Value = list_resp.json();
    assert_eq!(list_body["tokens"].as_array().map(Vec::len), Some(1));

    // The newly minted token authenticates as the viewer user.
    let me_resp = server
        .get("/auth/me")
        .add_header(AUTHORIZATION, common::bearer_auth(minted_token))
        .await;
    assert_eq!(me_resp.status_code(), StatusCode::OK);
    let me_body: Value = me_resp.json();
    assert_eq!(me_body["id"], "u-browser-viewer");

    // Cross-origin cookie write stays refused.
    let csrf_resp = server
        .post("/auth/tokens")
        .add_header(COOKIE, cookie.clone())
        .add_header(ORIGIN, HeaderValue::from_static("https://evil.example.com"))
        .json(&json!({ "name": "csrf-viewer-token" }))
        .await;
    assert_eq!(csrf_resp.status_code(), StatusCode::FORBIDDEN);

    // Non-admin browser session still cannot mint tokens for another user.
    let other_resp = server
        .post("/auth/tokens")
        .add_header(COOKIE, cookie)
        .add_header(ORIGIN, same_origin)
        .json(&json!({ "name": "for-other", "user_id": "u-browser-other" }))
        .await;
    assert_eq!(other_resp.status_code(), StatusCode::FORBIDDEN);

    let (other_count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM api_tokens WHERE user_id = 'u-browser-other'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(other_count, 0);
}

#[tokio::test]
async fn admin_api_token_minting_unchanged_and_scoped_admin_token_refused() {
    let (server, pool) = common::build_test_app().await;
    let project_id =
        common::create_test_project(&pool, "admin-mint-proj", "Admin Mint Project").await;

    sqlx::query(
        r#"
        INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
        VALUES ('u-admin-target', 'local', 'u-admin-target', 'target@example.com', 'Target User', 'member', datetime('now'))
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    let admin_token = common::create_test_token(&pool, "test-user", None).await;
    let admin_auth = common::bearer_auth(&admin_token);

    // Unrestricted admin token can still mint a token for itself.
    let self_resp = server
        .post("/auth/tokens")
        .add_header(AUTHORIZATION, admin_auth.clone())
        .json(&json!({ "name": "admin-self-minted" }))
        .await;
    assert_eq!(self_resp.status_code(), StatusCode::OK);
    let self_body: Value = self_resp.json();
    assert!(self_body["token"]
        .as_str()
        .expect("admin self token")
        .starts_with("fold_"));

    // Unrestricted admin token can still mint a token for another user.
    let for_user_resp = server
        .post("/auth/tokens")
        .add_header(AUTHORIZATION, admin_auth)
        .json(&json!({ "name": "admin-for-target", "user_id": "u-admin-target" }))
        .await;
    assert_eq!(for_user_resp.status_code(), StatusCode::OK);
    let for_user_body: Value = for_user_resp.json();
    let target_token = for_user_body["token"].as_str().expect("target user token");
    assert!(target_token.starts_with("fold_"));

    let target_me = server
        .get("/auth/me")
        .add_header(AUTHORIZATION, common::bearer_auth(target_token))
        .await;
    assert_eq!(target_me.status_code(), StatusCode::OK);
    let target_me_body: Value = target_me.json();
    assert_eq!(target_me_body["id"], "u-admin-target");

    // Project-scoped admin tokens stay refused for both self and other users.
    let scoped_json = serde_json::to_string(&vec![project_id]).unwrap();
    let scoped_admin_token =
        common::create_test_token(&pool, "test-user", Some(&scoped_json)).await;
    let scoped_admin_auth = common::bearer_auth(&scoped_admin_token);

    let scoped_self_resp = server
        .post("/auth/tokens")
        .add_header(AUTHORIZATION, scoped_admin_auth.clone())
        .json(&json!({ "name": "scoped-admin-self" }))
        .await;
    assert_eq!(scoped_self_resp.status_code(), StatusCode::FORBIDDEN);

    let scoped_other_resp = server
        .post("/auth/tokens")
        .add_header(AUTHORIZATION, scoped_admin_auth)
        .json(&json!({ "name": "scoped-admin-other", "user_id": "u-admin-target" }))
        .await;
    assert_eq!(scoped_other_resp.status_code(), StatusCode::FORBIDDEN);

    let (target_count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM api_tokens WHERE user_id = 'u-admin-target'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(target_count, 1);
}
