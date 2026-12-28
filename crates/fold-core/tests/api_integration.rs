//! API Integration Tests for Fold Server
//!
//! Tests the REST API endpoints using axum-test.
//! Uses in-memory SQLite and mock services where needed.

mod common;

use axum::http::{header::AUTHORIZATION, HeaderValue, StatusCode};
use common::{bearer_auth, build_test_app, create_test_project, create_test_token};
use fold_core::db::{self, DbPool};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

// ============================================================================
// Test Setup Helpers
//
// The app builder and its friends live in tests/common/mod.rs (issue #46):
// they are shared with the provider-gated endpoint tests in
// provider_integration.rs.
// ============================================================================

/// Create a test user and return the user ID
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
    // The test user is a member, and members may create local projects
    // only under a folder listed in FOLD_LOCAL_ROOTS. No test here needs
    // it unset, so setting it only widens what they may do.
    std::env::set_var("FOLD_LOCAL_ROOTS", "/tmp");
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
async fn test_create_project_requires_admin_while_viewer_keeps_reads() {
    let (server, pool) = build_test_app().await;

    // Seed an existing project and grant a non-admin user viewer access on it.
    let existing_id = create_test_project(&pool, "existing-read-proj", "Existing Project").await;
    let viewer_user_id = create_test_user(&pool).await;
    db::add_project_member(&pool, &existing_id, &viewer_user_id, "viewer", None)
        .await
        .expect("Failed to add viewer membership");
    let viewer_token = create_test_token(&pool, &viewer_user_id, None).await;

    // Viewer user cannot create a local or github project, and fails before JSON validation.
    for payload in [
        json!({
            "slug": "viewer-local",
            "name": "Viewer Local",
            "provider": "local",
            "root_path": "/tmp/viewer-local"
        }),
        json!({
            "slug": "viewer-github",
            "name": "Viewer GitHub",
            "provider": "github",
            "remote_owner": "org",
            "remote_repo": "repo",
            "access_token": "test-pat-value"
        }),
        json!({ "name": "Missing Required Fields" }),
    ] {
        let resp = server
            .post("/projects")
            .add_header(AUTHORIZATION, bearer_auth(&viewer_token))
            .json(&payload)
            .await;
        resp.assert_status_forbidden();
    }

    // Viewer user keeps its read endpoints.
    let list_resp = server
        .get("/projects")
        .add_header(AUTHORIZATION, bearer_auth(&viewer_token))
        .await;
    list_resp.assert_status_ok();
    let list_body: Value = list_resp.json();
    assert_eq!(list_body["total"], 1);
    assert_eq!(list_body["projects"][0]["slug"], "existing-read-proj");

    let get_resp = server
        .get(&format!("/projects/{existing_id}"))
        .add_header(AUTHORIZATION, bearer_auth(&viewer_token))
        .await;
    get_resp.assert_status_ok();

    // Project-scoped admin token is also refused (403) on POST /projects.
    let scoped_scope = format!(r#"["{existing_id}"]"#);
    let scoped_admin_token = create_test_token(&pool, "test-user", Some(&scoped_scope)).await;
    let scoped_resp = server
        .post("/projects")
        .add_header(AUTHORIZATION, bearer_auth(&scoped_admin_token))
        .json(&json!({
            "slug": "scoped-admin-local",
            "name": "Scoped Admin",
            "provider": "local",
            "root_path": "/tmp/scoped-admin-local"
        }))
        .await;
    scoped_resp.assert_status_forbidden();

    // Unscoped admin token succeeds with 200 OK.
    let admin_token = create_test_token(&pool, "test-user", None).await;
    let admin_resp = server
        .post("/projects")
        .add_header(AUTHORIZATION, bearer_auth(&admin_token))
        .json(&json!({
            "slug": "admin-created-proj",
            "name": "Admin Created",
            "provider": "local",
            "root_path": "/tmp/admin-created-proj"
        }))
        .await;
    admin_resp.assert_status_ok();
    let created: Value = admin_resp.json();
    assert_eq!(created["slug"], "admin-created-proj");

    // Only the pre-existing project and the admin-created project exist.
    let all_projects = db::list_projects(&pool).await.unwrap();
    assert_eq!(all_projects.len(), 2);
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

// test_create_memory_success, test_search_memories_with_query,
// test_unified_search_success and test_context_endpoint_success live in
// provider_integration.rs (issue #46): they need a reachable Qdrant, which
// bare CI does not have.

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
            llm_provider_id: None,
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
            llm_provider_id: None,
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
            llm_provider_id: None,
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
    let admin_token = create_test_token(&pool, "test-user", None).await;
    let member_id = create_test_user(&pool).await;
    db::add_project_member(&pool, &project_id, &member_id, "member", None)
        .await
        .unwrap();
    let member_token = create_test_token(&pool, &member_id, None).await;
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

    // Plant legacy unsanitised index_failed markers with provider names,
    // credentials in query strings / Bearer tokens, and absolute host paths
    // to verify unindexed_files[].error never leaks them on /health.
    for (id, file_path, metadata) in [
        (
            "marker-llm-leak",
            "docs/llm-fail.md",
            r#"{"index_failed":true,"failure_stage":"summary","error":"LLM error: Provider returned 429 Too Many Requests: Gemini credential abc-secret failed at https://generativelanguage.googleapis.com/v1beta/models/gemini?key=abc-secret"}"#,
        ),
        (
            "marker-other-leak",
            "docs/other-fail.md",
            r#"{"index_failed":true,"failure_stage":"other","error":"Upstream failed: Bearer sensitive-detail key=abc-secret on /host/secret/path/other-fail.md"}"#,
        ),
    ] {
        sqlx::query(
            "INSERT INTO memories (id, project_id, type, source, content, file_path, metadata) \
             VALUES (?, ?, 'codebase', 'file', ?, ?, ?)",
        )
        .bind(id)
        .bind(&project_id)
        .bind(fold_core::models::SKIP_MARKER_CONTENT)
        .bind(file_path)
        .bind(metadata)
        .execute(&pool)
        .await
        .unwrap();
    }

    for (role, token) in [("admin", &admin_token), ("member", &member_token)] {
        let response = server
            .get(&format!("/projects/{project_id}/health"))
            .add_header(AUTHORIZATION, bearer_auth(token))
            .await;
        response.assert_status_ok();
        let body: Value = response.json();
        assert_eq!(body["errors"]["count_last_24_hours"], 1, "{role}");
        assert!(
            body["errors"]["issues"]
                .as_array()
                .unwrap()
                .iter()
                .any(|issue| issue["status"] == "indexing_error"),
            "{role}"
        );
        let unindexed = body["index"]["unindexed_files"]["files"]
            .as_array()
            .unwrap();
        assert_eq!(unindexed.len(), 2, "{role}");
        assert_eq!(unindexed[0]["error"], "LLM provider returned 429", "{role}");
        assert!(unindexed[1]["error"].as_str().is_some(), "{role}");
        let serialised = serde_json::to_string(&body).unwrap().to_ascii_lowercase();
        for secret_or_provider in [
            "gemini",
            "openai",
            "abc-secret",
            "sensitive-detail",
            "key=",
            "bearer ",
            "/host/secret",
        ] {
            assert!(
                !serialised.contains(secret_or_provider),
                "health response for {role} leaked {secret_or_provider}: {serialised}"
            );
        }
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
    let admin_token = create_test_token(&pool, "test-user", None).await;
    let member_id = create_test_user(&pool).await;
    db::add_project_member(&pool, &project_id, &member_id, "member", None)
        .await
        .unwrap();
    let member_token = create_test_token(&pool, &member_id, None).await;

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

    for (role, token) in [("admin", &admin_token), ("member", &member_token)] {
        let response = server
            .get(&format!("/projects/{project_id}/status"))
            .add_header(AUTHORIZATION, bearer_auth(token))
            .await;
        response.assert_status_ok();
        let body: Value = response.json();
        // Failure still signalled by status strings and counts.
        assert!(
            body["recent_jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|job| job["status"] == "failed"),
            "{role}"
        );
        assert_eq!(body["heal"]["status"], "failed", "{role}");
        let serialised = serde_json::to_string(&body).unwrap().to_ascii_lowercase();
        for secret_or_provider in ["gemini", "openai", "abc-secret", "sensitive-detail"] {
            assert!(
                !serialised.contains(secret_or_provider),
                "status response for {role} leaked {secret_or_provider}"
            );
        }

        let response = server
            .get(&format!("/projects/{project_id}"))
            .add_header(AUTHORIZATION, bearer_auth(token))
            .await;
        response.assert_status_ok();
        let body: Value = response.json();
        let serialised = serde_json::to_string(&body).unwrap().to_ascii_lowercase();
        for secret_or_provider in ["gemini", "openai", "abc-secret", "sensitive-detail"] {
            assert!(
                !serialised.contains(secret_or_provider),
                "project detail response for {role} leaked {secret_or_provider}"
            );
        }
    }
}

#[tokio::test]
async fn job_endpoints_sanitise_provider_errors_for_members_and_keep_full_text_for_admins() {
    let (server, pool) = build_test_app().await;
    let project_id = create_test_project(&pool, "member-job-errors", "Member Job Errors").await;
    let admin_token = create_test_token(&pool, "test-user", None).await;
    let scope = serde_json::to_string(&vec![project_id.clone()]).unwrap();
    let scoped_admin_token = create_test_token(&pool, "test-user", Some(&scope)).await;
    let member_id = create_test_user(&pool).await;
    db::add_project_member(&pool, &project_id, &member_id, "member", None)
        .await
        .unwrap();
    let member_token = create_test_token(&pool, &member_id, None).await;

    let raw_provider_error = "LLM error: Provider returned 429 Too Many Requests: Gemini dunning decision is deny for projects/12345 (key=abc-secret)";
    let raw_all_failed_error = "All 2 files that needed indexing failed; first error: docs/guide.md: LLM error: Provider returned 401 Unauthorized: OpenAI invalid key for account acme-org";
    let raw_cancel_error = "Provider team-billing deferred by upstream Retry-After for 600s more";

    let job_provider = uuid::Uuid::new_v4().to_string();
    let job_all_failed = uuid::Uuid::new_v4().to_string();
    let job_cancel = uuid::Uuid::new_v4().to_string();

    for (job_id, status, err) in [
        (&job_provider, "failed", raw_provider_error),
        (&job_all_failed, "failed", raw_all_failed_error),
        (&job_cancel, "retry", raw_cancel_error),
    ] {
        db::create_job(
            &pool,
            db::CreateJob::new(job_id.clone(), db::JobType::IndexRepo).with_project(&project_id),
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE jobs SET status = ?, completed_at = datetime('now'), error = ?, last_error = ? WHERE id = ?",
        )
        .bind(status)
        .bind(err)
        .bind(err)
        .bind(job_id)
        .execute(&pool)
        .await
        .unwrap();
    }

    let raw_file_log = "Failed to index docs/guide.md: LLM error: Provider returned 429 Too Many Requests: Gemini dunning decision is deny for projects/12345 (key=abc-secret)";
    let raw_paused_log = "Paused: LLM provider unavailable: Provider team-billing deferred by upstream Retry-After for 600s more. The job resumes automatically when the provider recovers.";
    let raw_emb_log =
        "Embedding error: Gemini error (503): service overloaded with Bearer sensitive-tok";

    for (level, msg, metadata) in [
        (
            db::LogLevel::Info,
            "Scanning files and generating embeddings...",
            None,
        ),
        (
            db::LogLevel::Error,
            raw_file_log,
            Some(json!({
                "provider": "gemini",
                "upstream_body": "secret-billing-body"
            })),
        ),
        (db::LogLevel::Warn, raw_paused_log, None),
        (db::LogLevel::Error, raw_emb_log, None),
    ] {
        db::create_job_log(
            &pool,
            db::CreateJobLog {
                job_id: job_provider.clone(),
                level,
                message: msg.to_string(),
                metadata,
            },
        )
        .await
        .unwrap();
    }

    let forbidden = [
        "gemini",
        "openai",
        "team-billing",
        "dunning",
        "projects/12345",
        "abc-secret",
        "sensitive-tok",
        "secret-billing-body",
        "key=",
        "bearer ",
        "acme-org",
    ];

    // Both a project member and a project-scoped admin token receive only
    // status codes and general reasons across list, project-list, detail, and logs.
    for (who, token) in [
        ("member", &member_token),
        ("scoped-admin", &scoped_admin_token),
    ] {
        for list_path in [
            "/status/jobs".to_string(),
            format!("/projects/{project_id}/jobs"),
        ] {
            let resp = server
                .get(&list_path)
                .add_header(AUTHORIZATION, bearer_auth(token))
                .await;
            resp.assert_status_ok();
            let body: Value = resp.json();
            let jobs = body["jobs"].as_array().unwrap();
            let find_err = |id: &str| {
                jobs.iter()
                    .find(|j| j["id"] == id)
                    .and_then(|j| j["error"].as_str())
                    .expect("job error present")
            };
            assert_eq!(
                find_err(&job_provider),
                "LLM provider returned 429 (rate limited)",
                "{who} {list_path}"
            );
            assert_eq!(
                find_err(&job_all_failed),
                "All 2 files that needed indexing failed; first error: docs/guide.md: LLM provider returned 401 (authentication failed)",
                "{who} {list_path}"
            );
            assert_eq!(
                find_err(&job_cancel),
                "Provider returned 429 (rate limited)",
                "{who} {list_path}"
            );

            let serialised = serde_json::to_string(&body).unwrap().to_ascii_lowercase();
            for needle in forbidden {
                assert!(
                    !serialised.contains(needle),
                    "{who} {list_path} leaked {needle}: {serialised}"
                );
            }
        }

        let detail_resp = server
            .get(&format!("/status/jobs/{job_provider}"))
            .add_header(AUTHORIZATION, bearer_auth(token))
            .await;
        detail_resp.assert_status_ok();
        let detail: Value = detail_resp.json();
        assert_eq!(
            detail["error"], "LLM provider returned 429 (rate limited)",
            "{who} detail"
        );
        let detail_text = serde_json::to_string(&detail).unwrap().to_ascii_lowercase();
        for needle in forbidden {
            assert!(
                !detail_text.contains(needle),
                "{who} detail leaked {needle}: {detail_text}"
            );
        }

        let logs_resp = server
            .get(&format!("/status/jobs/{job_provider}/logs"))
            .add_header(AUTHORIZATION, bearer_auth(token))
            .await;
        logs_resp.assert_status_ok();
        let logs_body: Value = logs_resp.json();
        let logs = logs_body["logs"].as_array().unwrap();
        assert_eq!(logs.len(), 4, "{who} logs");
        for entry in logs {
            assert!(
                entry["metadata"].is_null(),
                "{who} log metadata must be hidden"
            );
        }
        let messages: Vec<&str> = logs
            .iter()
            .filter_map(|entry| entry["message"].as_str())
            .collect();
        for expected in [
            "Scanning files and generating embeddings...",
            "Failed to index docs/guide.md: LLM provider returned 429 (rate limited)",
            "Paused: LLM provider returned 429 (rate limited). The job resumes automatically when the provider recovers.",
            "Embedding provider returned 503 (server error)",
        ] {
            assert!(
                messages.contains(&expected),
                "{who} missing expected log message {expected:?} in {messages:?}"
            );
        }
        let logs_text = serde_json::to_string(&logs_body)
            .unwrap()
            .to_ascii_lowercase();
        for needle in forbidden {
            assert!(
                !logs_text.contains(needle),
                "{who} logs leaked {needle}: {logs_text}"
            );
        }
    }

    // Cancel as member also returns a sanitised JobInfo error.
    let cancel_resp = server
        .post(&format!("/status/jobs/{job_cancel}/cancel"))
        .add_header(AUTHORIZATION, bearer_auth(&member_token))
        .await;
    cancel_resp.assert_status_ok();
    let cancelled: Value = cancel_resp.json();
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["error"], "Provider returned 429 (rate limited)");
    let cancel_text = serde_json::to_string(&cancelled)
        .unwrap()
        .to_ascii_lowercase();
    for needle in forbidden {
        assert!(
            !cancel_text.contains(needle),
            "member cancel leaked {needle}: {cancel_text}"
        );
    }

    // Unrestricted admin keeps the full raw error text, log messages, and log metadata.
    for list_path in [
        "/status/jobs".to_string(),
        format!("/projects/{project_id}/jobs"),
    ] {
        let resp = server
            .get(&list_path)
            .add_header(AUTHORIZATION, bearer_auth(&admin_token))
            .await;
        resp.assert_status_ok();
        let body: Value = resp.json();
        let jobs = body["jobs"].as_array().unwrap();
        let provider_job = jobs.iter().find(|j| j["id"] == job_provider).unwrap();
        assert_eq!(provider_job["error"], raw_provider_error);
    }

    let admin_detail: Value = server
        .get(&format!("/status/jobs/{job_provider}"))
        .add_header(AUTHORIZATION, bearer_auth(&admin_token))
        .await
        .json();
    assert_eq!(admin_detail["error"], raw_provider_error);

    let admin_logs: Value = server
        .get(&format!("/status/jobs/{job_provider}/logs"))
        .add_header(AUTHORIZATION, bearer_auth(&admin_token))
        .await
        .json();
    let admin_entries = admin_logs["logs"].as_array().unwrap();
    let raw_entry = admin_entries
        .iter()
        .find(|entry| entry["message"] == raw_file_log)
        .expect("admin sees full raw log message");
    assert_eq!(
        raw_entry["metadata"]["upstream_body"],
        "secret-billing-body"
    );
}

#[tokio::test]
async fn project_health_rate_limit_hides_default_provider_from_members() {
    use axum::{routing::post, Router};
    use axum_test::TestServer;
    use std::sync::Arc;

    let llm_app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                StatusCode::TOO_MANY_REQUESTS,
                [("retry-after", "600")],
                "rate limited",
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, llm_app).await.unwrap();
    });

    let pool = common::setup_test_db().await;
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at) \
         VALUES ('test-user', 'github', 'test-subject', 'test@test.com', 'Test User', 'admin', datetime('now'))",
    )
    .execute(&pool)
    .await
    .unwrap();

    let mut state = common::build_test_state(pool.clone()).await;
    let llm_config = fold_core::config::LlmConfig {
        providers: vec![fold_core::config::LlmProvider {
            name: "acme-default-llm".to_string(),
            provider_type: Some("openai_compat".to_string()),
            base_url: format!("http://{addr}/v1"),
            model: "test-model".to_string(),
            api_key: "test-provider-key".to_string(),
            priority: 1,
            extra_headers: None,
        }],
    };
    state.llm = Arc::new(fold_core::services::LlmService::from_config(&llm_config));
    state.index_guard =
        fold_core::services::IndexGuard::new(state.llm.clone(), state.embeddings.clone());

    // Trigger a live 429 Retry-After deferral on the server default provider.
    let _ = state.llm.complete("ping", 8).await;

    let project_id = create_test_project(&pool, "health-rate-limit", "Health Rate Limit").await;
    let admin_token = create_test_token(&pool, "test-user", None).await;
    let scope = serde_json::to_string(&vec![project_id.clone()]).unwrap();
    let scoped_admin_token = create_test_token(&pool, "test-user", Some(&scope)).await;
    let member_id = create_test_user(&pool).await;
    db::add_project_member(&pool, &project_id, &member_id, "member", None)
        .await
        .unwrap();
    let member_token = create_test_token(&pool, &member_id, None).await;

    let app = Router::new()
        .merge(fold_core::api::routes(state.clone()))
        .with_state(state);
    let server = TestServer::new(app).unwrap();

    for (who, token) in [
        ("member", &member_token),
        ("scoped-admin", &scoped_admin_token),
    ] {
        let resp = server
            .get(&format!("/projects/{project_id}/health"))
            .add_header(AUTHORIZATION, bearer_auth(token))
            .await;
        resp.assert_status_ok();
        let body: Value = resp.json();
        assert_eq!(body["status"], "llm_not_available", "{who}");
        let desc = body["description"].as_str().unwrap();
        assert!(
            desc.starts_with("deferred until ") && desc.ends_with(", reason 429 (rate limited)"),
            "{who} unexpected health description: {desc}"
        );
        let serialised = serde_json::to_string(&body).unwrap().to_ascii_lowercase();
        assert!(
            !serialised.contains("acme-default-llm"),
            "{who} health response leaked server default provider name: {serialised}"
        );
    }

    let admin_resp = server
        .get(&format!("/projects/{project_id}/health"))
        .add_header(AUTHORIZATION, bearer_auth(&admin_token))
        .await;
    admin_resp.assert_status_ok();
    let admin_body: Value = admin_resp.json();
    let admin_desc = admin_body["description"].as_str().unwrap();
    assert!(
        admin_desc.starts_with("deferred until ")
            && admin_desc.ends_with(", reason 429 from acme-default-llm"),
        "admin expected full deferral description, got: {admin_desc}"
    );

    handle.abort();
}

#[tokio::test]
async fn system_status_hides_provider_identity_and_sanitises_errors_for_members() {
    use axum::{routing::post, Json, Router};
    use axum_test::TestServer;
    use std::sync::Arc;

    let mock_app = Router::new()
        .route(
            "/v1/chat/completions",
            post(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    r#"{"error":"Gemini key abc-secret revoked for billing account acme-org"}"#,
                )
            }),
        )
        .route(
            "/v1beta/models/*rest",
            post(|| async {
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": {
                            "code": 403,
                            "message": "Gemini embedding key abc-secret denied for billing account acme-org"
                        }
                    })),
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, mock_app).await.unwrap();
    });

    let pool = common::setup_test_db().await;
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at) \
         VALUES ('test-user', 'github', 'test-subject', 'test@test.com', 'Test User', 'admin', datetime('now'))",
    )
    .execute(&pool)
    .await
    .unwrap();

    let mut state = common::build_test_state(pool.clone()).await;
    let llm_config = fold_core::config::LlmConfig {
        providers: vec![fold_core::config::LlmProvider {
            name: "acme-default-llm".to_string(),
            provider_type: Some("openai_compat".to_string()),
            base_url: format!("http://{addr}/v1"),
            model: "test-llm-model".to_string(),
            api_key: "test-provider-key".to_string(),
            priority: 1,
            extra_headers: None,
        }],
    };
    let embedding_config = fold_core::config::EmbeddingConfig {
        providers: vec![fold_core::config::EmbeddingProvider {
            name: "gemini".to_string(),
            base_url: format!("http://{addr}/v1beta"),
            model: "text-embedding-004".to_string(),
            api_key: "test-provider-key".to_string(),
            priority: 1,
            search_priority: None,
        }],
        dimension: 768,
    };
    state.llm = Arc::new(fold_core::services::LlmService::from_config(&llm_config));
    state.embeddings =
        Arc::new(fold_core::services::EmbeddingService::from_config(&embedding_config).unwrap());
    state.index_guard =
        fold_core::services::IndexGuard::new(state.llm.clone(), state.embeddings.clone());

    // Record real LLM and embedding provider failures containing raw upstream detail.
    let _ = state.llm.complete("ping", 8).await;
    let _ = state.embeddings.embed_single("ping").await;

    let admin_token = create_test_token(&pool, "test-user", None).await;
    let member_id = create_test_user(&pool).await;
    let member_token = create_test_token(&pool, &member_id, None).await;

    let app = Router::new()
        .merge(fold_core::api::routes(state.clone()))
        .with_state(state);
    let server = TestServer::new(app).unwrap();

    // Non-admin member: no provider/model identity, only status code + general reason.
    let member_resp = server
        .get("/status")
        .add_header(AUTHORIZATION, bearer_auth(&member_token))
        .await;
    member_resp.assert_status_ok();
    let member_body: Value = member_resp.json();
    assert!(member_body["llm"]["provider"].is_null());
    assert!(member_body["llm"]["model"].is_null());
    assert_eq!(
        member_body["llm"]["error"],
        "LLM provider returned 401 (authentication failed)"
    );
    assert_eq!(member_body["embeddings"]["model"], "");
    assert_eq!(
        member_body["embeddings"]["error"],
        "Embedding provider returned 403 (authentication failed)"
    );
    let serialised = serde_json::to_string(&member_body)
        .unwrap()
        .to_ascii_lowercase();
    for needle in [
        "gemini",
        "acme-default-llm",
        "test-llm-model",
        "text-embedding-004",
        "abc-secret",
        "acme-org",
        "billing",
    ] {
        assert!(
            !serialised.contains(needle),
            "member /status leaked {needle}: {serialised}"
        );
    }

    // Unrestricted admin keeps the full upstream error text.
    let admin_resp = server
        .get("/status")
        .add_header(AUTHORIZATION, bearer_auth(&admin_token))
        .await;
    admin_resp.assert_status_ok();
    let admin_body: Value = admin_resp.json();
    let admin_llm_err = admin_body["llm"]["error"].as_str().unwrap();
    assert!(
        admin_llm_err.contains("Gemini key abc-secret revoked for billing account acme-org"),
        "admin llm.error should keep raw text: {admin_llm_err}"
    );
    let admin_emb_err = admin_body["embeddings"]["error"].as_str().unwrap();
    assert!(
        admin_emb_err
            .contains("Gemini embedding key abc-secret denied for billing account acme-org"),
        "admin embeddings.error should keep raw text: {admin_emb_err}"
    );

    handle.abort();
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

#[tokio::test]
async fn admin_embedding_provider_validates_gemini_endpoint() {
    let (server, pool) = build_test_app().await;
    let admin_token = create_test_token(&pool, "test-user", None).await;

    // POST /providers/embedding rejects non-https remote endpoint and credentials in URL.
    let with_userinfo = format!("https://{}:{}@proxy.example.com/v1beta", "user", "pass");
    for bad_endpoint in [
        "http://proxy.example.com/gemini/v1beta",
        "https://proxy.example.com/gemini/v1beta?extra=1",
        "https://proxy.example.com/gemini/v1beta#frag",
        with_userinfo.as_str(),
    ] {
        let resp = server
            .post("/providers/embedding")
            .add_header(AUTHORIZATION, bearer_auth(&admin_token))
            .json(&json!({
                "name": "gemini",
                "api_key": "test-gemini-key",
                "config": { "endpoint": bad_endpoint }
            }))
            .await;
        resp.assert_status_bad_request();
    }

    // Valid https endpoint is accepted and normalised.
    let create_resp = server
        .post("/providers/embedding")
        .add_header(AUTHORIZATION, bearer_auth(&admin_token))
        .json(&json!({
            "name": "gemini",
            "api_key": "test-gemini-key",
            "config": { "endpoint": "https://proxy.example.com/gemini/v1beta///" }
        }))
        .await;
    create_resp.assert_status_ok();
    let created: Value = create_resp.json();
    let provider_id = created["id"].as_str().unwrap().to_string();
    assert_eq!(
        created["config"]["endpoint"],
        "https://proxy.example.com/gemini/v1beta"
    );

    // PUT /providers/embedding/:id enforces the same rules.
    let bad_put = server
        .put(&format!("/providers/embedding/{provider_id}"))
        .add_header(AUTHORIZATION, bearer_auth(&admin_token))
        .json(&json!({
            "config": { "endpoint": "http://10.0.0.5:8080/gemini/v1beta" }
        }))
        .await;
    bad_put.assert_status_bad_request();

    let good_put = server
        .put(&format!("/providers/embedding/{provider_id}"))
        .add_header(AUTHORIZATION, bearer_auth(&admin_token))
        .json(&json!({
            "config": { "endpoint": "http://127.0.0.1:8080/gemini/v1beta/" }
        }))
        .await;
    good_put.assert_status_ok();
    let updated: Value = good_put.json();
    assert_eq!(
        updated["config"]["endpoint"],
        "http://127.0.0.1:8080/gemini/v1beta"
    );
}

#[tokio::test]
async fn create_github_project_paused_and_without_webhook() {
    use axum::{routing::post, Json, Router};
    use axum_test::TestServer;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let hook_calls = Arc::new(AtomicUsize::new(0));
    let gh_app = Router::new().route(
        "/repos/:owner/:repo/hooks",
        post({
            let hook_calls = hook_calls.clone();
            move || {
                let hook_calls = hook_calls.clone();
                async move {
                    hook_calls.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "id": 4242,
                        "name": "web",
                        "active": true,
                        "events": ["push", "pull_request"],
                        "config": {
                            "url": "https://fold.example.com/webhooks/github/test",
                            "content_type": "json",
                            "insecure_ssl": "0"
                        }
                    }))
                }
            }
        }),
    );

    let gh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gh_addr = gh_listener.local_addr().unwrap();
    let gh_handle = tokio::spawn(async move {
        axum::serve(gh_listener, gh_app).await.unwrap();
    });

    let pool = common::setup_test_db().await;
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at) \
         VALUES ('test-user', 'github', 'test-subject', 'test@test.com', 'Test User', 'admin', datetime('now'))",
    )
    .execute(&pool)
    .await
    .unwrap();

    let mut state = common::build_test_state(pool.clone()).await;
    state.github = Arc::new(fold_core::services::GitHubService::with_api_url(format!(
        "http://{gh_addr}"
    )));
    let app = Router::new()
        .merge(fold_core::api::routes(state.clone()))
        .with_state(state);
    let server = TestServer::new(app).unwrap();
    let admin_token = create_test_token(&pool, "test-user", None).await;

    // 1. Create paused and without webhook: 0 jobs queued, 0 webhook calls.
    let paused_resp = server
        .post("/projects")
        .add_header(AUTHORIZATION, bearer_auth(&admin_token))
        .json(&json!({
            "slug": "gh-paused-no-hook",
            "name": "GitHub Paused No Hook",
            "provider": "github",
            "remote_owner": "org",
            "remote_repo": "repo-a",
            "access_token": "test-pat-value",
            "paused": true,
            "webhook": false
        }))
        .await;
    paused_resp.assert_status_ok();
    let paused_body: Value = paused_resp.json();
    let paused_id = paused_body["id"].as_str().unwrap().to_string();
    assert_eq!(paused_body["webhook_registered"], false);
    assert_eq!(hook_calls.load(Ordering::SeqCst), 0);

    let (job_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE project_id = ?")
        .bind(&paused_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(job_count, 0, "paused creation must queue zero jobs");

    let health_resp = server
        .get(&format!("/projects/{paused_id}/health"))
        .add_header(AUTHORIZATION, bearer_auth(&admin_token))
        .await;
    health_resp.assert_status_ok();
    let health: Value = health_resp.json();
    assert_eq!(health["pause"]["paused"], true);
    assert_eq!(health["pause"]["phase"], "paused");
    assert_eq!(health["queue"]["pending"], 0);

    // Resuming queues the deferred initial reindex and commit-sync jobs.
    let resume_resp = server
        .delete(&format!("/projects/{paused_id}/pause"))
        .add_header(AUTHORIZATION, bearer_auth(&admin_token))
        .await;
    resume_resp.assert_status_ok();
    let resume_body: Value = resume_resp.json();
    assert_eq!(resume_body["queued_jobs"], 2);

    let (job_count_after_resume,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE project_id = ? AND status = 'pending'")
            .bind(&paused_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(job_count_after_resume, 2);

    // 2. Omitting paused and webhook preserves existing default behaviour.
    let default_resp = server
        .post("/projects")
        .add_header(AUTHORIZATION, bearer_auth(&admin_token))
        .json(&json!({
            "slug": "gh-default-behavior",
            "name": "GitHub Default",
            "provider": "github",
            "remote_owner": "org",
            "remote_repo": "repo-b",
            "access_token": "test-pat-value"
        }))
        .await;
    default_resp.assert_status_ok();
    let default_body: Value = default_resp.json();
    let default_id = default_body["id"].as_str().unwrap().to_string();
    assert_eq!(default_body["webhook_registered"], true);
    assert_eq!(hook_calls.load(Ordering::SeqCst), 1);

    let (default_jobs,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE project_id = ? AND status = 'pending'")
            .bind(&default_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(default_jobs, 2);

    gh_handle.abort();
}

#[tokio::test]
async fn sse_events_sanitise_job_errors_and_hide_provider_names_for_non_admins() {
    use axum::Router;
    use futures::StreamExt;
    use std::time::Duration;
    use tower::ServiceExt;

    let pool = common::setup_test_db().await;
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at) \
         VALUES ('test-user', 'github', 'test-subject', 'test@test.com', 'Test User', 'admin', datetime('now'))",
    )
    .execute(&pool)
    .await
    .unwrap();

    let member_id = create_test_user(&pool).await;
    let project_id = create_test_project(&pool, "sse-sanitise-proj", "SSE Sanitise Project").await;
    db::add_project_member(&pool, &project_id, &member_id, "member", None)
        .await
        .unwrap();

    let admin_token = create_test_token(&pool, "test-user", None).await;
    let member_token = create_test_token(&pool, &member_id, None).await;
    let scoped_scope = serde_json::to_string(&vec![project_id.clone()]).unwrap();
    let scoped_admin_token = create_test_token(&pool, "test-user", Some(&scoped_scope)).await;
    let ro_admin_token = create_test_token(&pool, "test-user", None).await;
    let ro_hash = hex::encode(Sha256::digest(ro_admin_token.as_bytes()));
    sqlx::query("UPDATE api_tokens SET read_only = 1 WHERE token_hash = ?")
        .bind(&ro_hash)
        .execute(&pool)
        .await
        .unwrap();

    let state = common::build_test_state(pool.clone()).await;
    let app = Router::new()
        .merge(fold_core::api::routes(state.clone()))
        .with_state(state.clone());

    // Open one SSE stream per caller before broadcasting a batch of events
    // terminated by a heartbeat sentinel (delivered to every caller).
    let mut streams = Vec::new();
    for (label, token) in [
        ("member", member_token.as_str()),
        ("ro_admin", ro_admin_token.as_str()),
        ("scoped_admin", scoped_admin_token.as_str()),
        ("admin", admin_token.as_str()),
    ] {
        let resp = app
            .clone()
            .oneshot(common::get_request("/events", token))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "{label} should connect to GET /events"
        );
        streams.push((label, resp.into_body().into_data_stream()));
    }

    let raw_error = "LLM error: Provider returned 429 Too Many Requests: Gemini dunning decision is deny for billing account acme-org-99";
    state.events.job_log(
        "job-sse-1",
        "index_repo",
        Some(&project_id),
        Some("SSE Sanitise Project"),
        "error",
        raw_error,
        Some(json!({ "provider": "acme-default-llm" })),
    );
    state.events.job_failed(
        "job-sse-1",
        "index_repo",
        Some(&project_id),
        Some("SSE Sanitise Project"),
        raw_error,
    );
    state
        .events
        .provider_status_changed("llm", "acme-default-llm", false);
    let health_event = fold_core::services::events::FoldEvent::HealthStatusChanged(
        fold_core::services::events::HealthEvent {
            status: "degraded".to_string(),
            component: Some("embeddings".to_string()),
            message: Some(
                "Provider error: Gemini error (403): API key abc-secret revoked for acme-org-99"
                    .to_string(),
            ),
            timestamp: "2026-12-27T00:00:00Z".to_string(),
        },
    );
    let custom_llm_health = fold_core::services::events::FoldEvent::HealthStatusChanged(
        fold_core::services::events::HealthEvent {
            status: "degraded".to_string(),
            component: Some("llm".to_string()),
            message: Some(
                "Account acme-org-99 on team-proxy rejected credential".to_string(),
            ),
            timestamp: "2026-12-27T00:00:00Z".to_string(),
        },
    );
    state.events.emit(health_event);
    state.events.emit(custom_llm_health);
    state.events.heartbeat();

    let mut received: std::collections::HashMap<&str, Vec<(String, Value)>> =
        std::collections::HashMap::new();
    for (label, mut stream) in streams {
        let mut raw_buf = String::new();
        while !raw_buf.contains("event: heartbeat") {
            let chunk = tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .expect("timed out waiting for SSE chunk")
                .expect("SSE stream closed before heartbeat")
                .expect("SSE chunk read failed");
            raw_buf.push_str(std::str::from_utf8(&chunk).unwrap());
        }

        let mut parsed = Vec::new();
        for frame in raw_buf.split("\n\n") {
            let mut event_name = None;
            let mut data_line = None;
            for line in frame.lines() {
                if let Some(ev) = line.strip_prefix("event:") {
                    event_name = Some(ev.trim().to_string());
                } else if let Some(d) = line.strip_prefix("data:") {
                    data_line = Some(d.trim().to_string());
                }
            }
            if let (Some(ev), Some(d)) = (event_name, data_line) {
                if let Ok(val) = serde_json::from_str::<Value>(&d) {
                    parsed.push((ev, val));
                }
            }
        }
        received.insert(label, parsed);
    }

    // 1. Member and read-only admin: no job:log, sanitised job:failed and
    //    health:changed, and provider:unavailable with no provider_name key.
    for label in ["member", "ro_admin"] {
        let events = &received[label];
        assert!(
            !events.iter().any(|(ev, _)| ev == "job:log"),
            "{label} must not receive job:log"
        );

        let failed = events
            .iter()
            .find(|(ev, _)| ev == "job:failed")
            .map(|(_, v)| v)
            .expect("expected job:failed event");
        assert_eq!(
            failed["data"]["error"],
            "LLM provider returned 429 (rate limited)"
        );

        let provider = events
            .iter()
            .find(|(ev, _)| ev == "provider:unavailable")
            .map(|(_, v)| v)
            .expect("expected provider:unavailable event");
        assert_eq!(provider["data"]["provider_type"], "llm");
        assert!(
            provider["data"].get("provider_name").is_none(),
            "{label} must not see provider_name: {provider}"
        );

        let health_events: Vec<&Value> = events
            .iter()
            .filter(|(ev, _)| ev == "health:changed")
            .map(|(_, v)| v)
            .collect();
        assert_eq!(health_events.len(), 2, "{label} expected two health:changed events");
        let emb_health = health_events
            .iter()
            .find(|v| v["data"]["component"] == "embeddings")
            .expect("expected embeddings health:changed event");
        assert_eq!(
            emb_health["data"]["message"],
            "Embedding provider returned 403 (authentication failed)"
        );
        let llm_health = health_events
            .iter()
            .find(|v| v["data"]["component"] == "llm")
            .expect("expected llm health:changed event");
        assert_eq!(llm_health["data"]["message"], "LLM provider error");

        let serialised = serde_json::to_string(events).unwrap().to_ascii_lowercase();
        for needle in [
            "gemini",
            "acme-default-llm",
            "team-proxy",
            "acme-org-99",
            "abc-secret",
            "dunning",
        ] {
            assert!(
                !serialised.contains(needle),
                "{label} SSE stream leaked {needle}: {serialised}"
            );
        }
    }

    // 2. Project-scoped admin: no job:log, no global provider/health events,
    //    and sanitised job:failed for the allowed project.
    let scoped = &received["scoped_admin"];
    assert!(!scoped.iter().any(|(ev, _)| ev == "job:log"));
    assert!(!scoped.iter().any(|(ev, _)| ev == "provider:unavailable"));
    assert!(!scoped.iter().any(|(ev, _)| ev == "health:changed"));
    let scoped_failed = scoped
        .iter()
        .find(|(ev, _)| ev == "job:failed")
        .map(|(_, v)| v)
        .expect("scoped admin should still receive job:failed for its project");
    assert_eq!(
        scoped_failed["data"]["error"],
        "LLM provider returned 429 (rate limited)"
    );

    // 3. Unrestricted admin keeps raw job:log, raw job:failed, provider_name,
    //    and raw health:changed message unchanged.
    let admin = &received["admin"];
    let admin_log = admin
        .iter()
        .find(|(ev, _)| ev == "job:log")
        .map(|(_, v)| v)
        .expect("unrestricted admin should receive job:log");
    assert!(admin_log["data"]["message"]
        .as_str()
        .unwrap()
        .contains("Gemini dunning decision is deny"));

    let admin_failed = admin
        .iter()
        .find(|(ev, _)| ev == "job:failed")
        .map(|(_, v)| v)
        .expect("unrestricted admin should receive job:failed");
    assert!(admin_failed["data"]["error"]
        .as_str()
        .unwrap()
        .contains("Gemini dunning decision is deny"));

    let admin_provider = admin
        .iter()
        .find(|(ev, _)| ev == "provider:unavailable")
        .map(|(_, v)| v)
        .expect("unrestricted admin should receive provider:unavailable");
    assert_eq!(admin_provider["data"]["provider_name"], "acme-default-llm");

    let admin_health_events: Vec<&Value> = admin
        .iter()
        .filter(|(ev, _)| ev == "health:changed")
        .map(|(_, v)| v)
        .collect();
    assert_eq!(admin_health_events.len(), 2);
    let admin_emb_health = admin_health_events
        .iter()
        .find(|v| v["data"]["component"] == "embeddings")
        .expect("unrestricted admin should receive embeddings health:changed");
    assert!(admin_emb_health["data"]["message"]
        .as_str()
        .unwrap()
        .contains("abc-secret"));
    let admin_llm_health = admin_health_events
        .iter()
        .find(|v| v["data"]["component"] == "llm")
        .expect("unrestricted admin should receive llm health:changed");
    assert!(admin_llm_health["data"]["message"]
        .as_str()
        .unwrap()
        .contains("team-proxy"));
}

#[tokio::test]
async fn readiness_check_sanitises_probe_errors_and_keeps_states() {
    use axum::{routing::post, Json, Router};
    use axum_test::TestServer;
    use std::sync::Arc;
    use std::time::Duration;

    // Mock Gemini embedding endpoint that always returns 403 with sensitive
    // account/billing detail in the body.
    let emb_app = Router::new().route(
        "/v1beta/models/*rest",
        post(|| async {
            (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": {
                        "code": 403,
                        "message": "API key abc-secret revoked for billing account acme-org on text-embedding-004"
                    }
                })),
            )
        }),
    );
    let emb_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let emb_addr = emb_listener.local_addr().unwrap();
    let emb_handle = tokio::spawn(async move {
        axum::serve(emb_listener, emb_app).await.unwrap();
    });

    // Bind and drop a listener so Qdrant gets immediate connection-refused on loopback.
    let closed_qdrant_addr = {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap()
    };

    let pool = common::setup_test_db().await;
    let embedding_config = fold_core::config::EmbeddingConfig {
        providers: vec![fold_core::config::EmbeddingProvider {
            name: "gemini".to_string(),
            base_url: format!("http://{emb_addr}/v1beta"),
            model: "text-embedding-004".to_string(),
            api_key: "test-provider-key".to_string(),
            priority: 1,
            search_priority: None,
        }],
        dimension: 768,
    };
    let embeddings =
        Arc::new(fold_core::services::EmbeddingService::from_config(&embedding_config).unwrap());

    // Case A: Qdrant unreachable + embeddings degraded -> HTTP 503, ready=false,
    // both error messages sanitised.
    let mut unhealthy_state = common::build_test_state(pool.clone()).await;
    unhealthy_state.qdrant = Arc::new(
        fold_core::services::QdrantService::new_unchecked(&fold_qdrant::QdrantConfig {
            url: format!("http://{closed_qdrant_addr}"),
            collection_prefix: "test_".to_string(),
        })
        .unwrap(),
    );
    unhealthy_state.embeddings = embeddings.clone();
    unhealthy_state.index_guard =
        fold_core::services::IndexGuard::new(unhealthy_state.llm.clone(), embeddings.clone());

    let unhealthy_app = Router::new()
        .merge(fold_core::api::routes(unhealthy_state.clone()))
        .with_state(unhealthy_state);
    let unhealthy_server = TestServer::new(unhealthy_app).unwrap();

    // First call triggers the detached probe (`unknown`), then settles to `degraded`.
    let mut degraded_body = Value::Null;
    for _ in 0..80 {
        let resp = unhealthy_server.get("/health/ready").await;
        resp.assert_status(StatusCode::SERVICE_UNAVAILABLE);
        let body: Value = resp.json();
        assert_eq!(body["ready"], false);
        let emb_status = body["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "embeddings")
            .unwrap()["status"]
            .as_str()
            .unwrap();
        if emb_status == "degraded" {
            degraded_body = body;
            break;
        }
        assert_eq!(emb_status, "unknown");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        !degraded_body.is_null(),
        "embeddings readiness did not settle to degraded within timeout"
    );

    let checks = degraded_body["checks"].as_array().unwrap();
    let db_check = checks.iter().find(|c| c["name"] == "database").unwrap();
    assert_eq!(db_check["status"], "healthy");
    assert!(db_check["message"].is_null());

    let qdrant_check = checks.iter().find(|c| c["name"] == "qdrant").unwrap();
    assert_eq!(qdrant_check["status"], "unhealthy");
    assert_eq!(qdrant_check["message"], "Qdrant unavailable");

    let emb_check = checks.iter().find(|c| c["name"] == "embeddings").unwrap();
    assert_eq!(emb_check["status"], "degraded");
    assert_eq!(
        emb_check["message"],
        "Embedding provider returned 403 (authentication failed)"
    );
    assert!(emb_check["last_probe_at"].is_string());

    let serialised = serde_json::to_string(&degraded_body)
        .unwrap()
        .to_ascii_lowercase();
    for needle in [
        "gemini",
        "abc-secret",
        "acme-org",
        "billing",
        "text-embedding-004",
        "127.0.0.1",
        "connection refused",
    ] {
        assert!(
            !serialised.contains(needle),
            "unauthenticated /health/ready leaked {needle}: {serialised}"
        );
    }

    // Case B: Healthy Qdrant + degraded embeddings -> HTTP 200, ready=true
    // (probes depend on degraded embeddings never failing readiness), message
    // still sanitised.
    let mut ready_state = common::build_test_state(pool.clone()).await;
    ready_state.qdrant = Arc::new(
        fold_core::services::QdrantService::new_stub_store(&fold_qdrant::QdrantConfig {
            url: "http://127.0.0.1:1".to_string(),
            collection_prefix: "test_".to_string(),
        })
        .unwrap(),
    );
    ready_state.embeddings = embeddings.clone();
    ready_state.index_guard =
        fold_core::services::IndexGuard::new(ready_state.llm.clone(), embeddings);

    let ready_app = Router::new()
        .merge(fold_core::api::routes(ready_state.clone()))
        .with_state(ready_state);
    let ready_server = TestServer::new(ready_app).unwrap();

    let mut ready_degraded = Value::Null;
    for _ in 0..80 {
        let resp = ready_server.get("/health/ready").await;
        resp.assert_status_ok();
        let body: Value = resp.json();
        assert_eq!(body["ready"], true);
        let emb_status = body["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "embeddings")
            .unwrap()["status"]
            .as_str()
            .unwrap();
        if emb_status == "degraded" {
            ready_degraded = body;
            break;
        }
        assert_eq!(emb_status, "unknown");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        !ready_degraded.is_null(),
        "embeddings readiness did not settle to degraded within timeout"
    );
    let ready_emb = ready_degraded["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "embeddings")
        .unwrap();
    assert_eq!(ready_emb["status"], "degraded");
    assert_eq!(
        ready_emb["message"],
        "Embedding provider returned 403 (authentication failed)"
    );

    // Case C: Healthy Qdrant + unconfigured embeddings -> HTTP 200, ready=true,
    // embeddings status stays unhealthy with the static unconfigured message.
    let mut unconfigured_state = common::build_test_state(pool).await;
    unconfigured_state.qdrant = Arc::new(
        fold_core::services::QdrantService::new_stub_store(&fold_qdrant::QdrantConfig {
            url: "http://127.0.0.1:1".to_string(),
            collection_prefix: "test_".to_string(),
        })
        .unwrap(),
    );
    let unconfigured_app = Router::new()
        .merge(fold_core::api::routes(unconfigured_state.clone()))
        .with_state(unconfigured_state);
    let unconfigured_server = TestServer::new(unconfigured_app).unwrap();

    let resp = unconfigured_server.get("/health/ready").await;
    resp.assert_status_ok();
    let body: Value = resp.json();
    assert_eq!(body["ready"], true);
    let emb = body["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "embeddings")
        .unwrap();
    assert_eq!(emb["status"], "unhealthy");
    assert_eq!(emb["message"], "No embedding provider configured");

    emb_handle.abort();
}

#[tokio::test]
async fn http_and_mcp_routes_sanitise_provider_errors_for_members_and_keep_full_text_for_admins() {
    use axum::{
        http::header::COOKIE,
        routing::{get, post},
        Json, Router,
    };
    use axum_test::TestServer;
    use std::sync::Arc;

    async fn llm_error_probe() -> fold_core::Result<&'static str> {
        Err(fold_core::Error::Llm(
            "Provider team-billing returned 429 Too Many Requests: billing denied for acme-org"
                .to_string(),
        ))
    }

    let emb_app = Router::new().route(
        "/v1beta/models/*rest",
        post(|| async {
            (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": {
                        "code": 403,
                        "message": "Gemini embedding key abc-secret denied for billing account acme-org"
                    }
                })),
            )
        }),
    );
    let emb_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let emb_addr = emb_listener.local_addr().unwrap();
    let emb_handle = tokio::spawn(async move {
        axum::serve(emb_listener, emb_app).await.unwrap();
    });

    let pool = common::setup_test_db().await;
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at) \
         VALUES ('test-user', 'github', 'test-subject', 'test@test.com', 'Test User', 'admin', datetime('now'))",
    )
    .execute(&pool)
    .await
    .unwrap();

    let project_dir = tempfile::TempDir::new().unwrap();
    let project_id = create_test_project(&pool, "provider-err-routes", "Provider Error Routes").await;
    sqlx::query("UPDATE projects SET root_path = ? WHERE id = ?")
        .bind(project_dir.path().to_string_lossy().as_ref())
        .bind(&project_id)
        .execute(&pool)
        .await
        .unwrap();

    let agent_memory_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO memories (id, project_id, type, source, title, content, metadata) \
         VALUES (?, ?, 'general', 'agent', 'Initial Note', 'Initial content', '{}')",
    )
    .bind(&agent_memory_id)
    .bind(&project_id)
    .execute(&pool)
    .await
    .unwrap();

    let member_id = create_test_user(&pool).await;
    db::add_project_member(&pool, &project_id, &member_id, "member", None)
        .await
        .unwrap();

    let admin_token = create_test_token(&pool, "test-user", None).await;
    let member_token = create_test_token(&pool, &member_id, None).await;
    let scoped_scope = serde_json::to_string(&vec![project_id.clone()]).unwrap();
    let scoped_admin_token = create_test_token(&pool, "test-user", Some(&scoped_scope)).await;
    let ro_admin_token = create_test_token(&pool, "test-user", None).await;
    let ro_hash = hex::encode(Sha256::digest(ro_admin_token.as_bytes()));
    sqlx::query("UPDATE api_tokens SET read_only = 1 WHERE token_hash = ?")
        .bind(&ro_hash)
        .execute(&pool)
        .await
        .unwrap();

    let expires = (chrono::Utc::now() + chrono::Duration::days(1)).to_rfc3339();
    for (sid, uid) in [
        ("sess-provider-err-admin", "test-user"),
        ("sess-provider-err-member", member_id.as_str()),
    ] {
        sqlx::query("INSERT INTO sessions (id, user_id, expires_at) VALUES (?, ?, ?)")
            .bind(sid)
            .bind(uid)
            .bind(&expires)
            .execute(&pool)
            .await
            .unwrap();
    }

    let mut state = common::build_test_state(pool.clone()).await;
    let embedding_config = fold_core::config::EmbeddingConfig {
        providers: vec![fold_core::config::EmbeddingProvider {
            name: "gemini".to_string(),
            base_url: format!("http://{emb_addr}/v1beta"),
            model: "text-embedding-004".to_string(),
            api_key: "test-provider-key".to_string(),
            priority: 1,
            search_priority: None,
        }],
        dimension: 768,
    };
    state.embeddings =
        Arc::new(fold_core::services::EmbeddingService::from_config(&embedding_config).unwrap());
    state.memory = fold_core::services::MemoryService::new(
        pool.clone(),
        state.qdrant.clone(),
        state.embeddings.clone(),
        state.llm.clone(),
        state.fold_storage.clone(),
    );
    state.index_guard =
        fold_core::services::IndexGuard::new(state.llm.clone(), state.embeddings.clone());

    let probe_route = Router::new()
        .route("/test-llm-provider-error", get(llm_error_probe))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            fold_core::middleware::require_auth,
        ));
    let app = Router::new()
        .merge(fold_core::api::routes(state.clone()))
        .merge(probe_route)
        .with_state(state);
    let server = TestServer::new(app).unwrap();

    let forbidden = ["gemini", "abc-secret", "acme-org", "billing", "team-billing"];

    // 1. Read/search HTTP routes + MCP memory_search: member, read-only admin,
    //    and project-scoped admin receive sanitised errors; unrestricted admin
    //    keeps full upstream text.
    for (who, token, is_unrestricted_admin) in [
        ("member", member_token.as_str(), false),
        ("ro_admin", ro_admin_token.as_str(), false),
        ("scoped_admin", scoped_admin_token.as_str(), false),
        ("admin", admin_token.as_str(), true),
    ] {
        for (path, payload) in [
            (
                format!("/projects/{project_id}/search"),
                json!({ "query": "architecture" }),
            ),
            (
                format!("/projects/{project_id}/context"),
                json!({ "task": "review auth" }),
            ),
            (
                format!("/projects/{project_id}/memories/search"),
                json!({ "query": "architecture" }),
            ),
        ] {
            let resp = server
                .post(&path)
                .add_header(AUTHORIZATION, bearer_auth(token))
                .json(&payload)
                .await;
            resp.assert_status(StatusCode::SERVICE_UNAVAILABLE);
            let body: Value = resp.json();
            assert_eq!(body["error"]["code"], "EMBEDDING_UNAVAILABLE", "{who} {path}");
            let msg = body["error"]["message"].as_str().unwrap();
            if is_unrestricted_admin {
                assert!(
                    msg.contains("Gemini embedding key abc-secret denied for billing account acme-org"),
                    "{who} {path} admin expected raw error, got: {msg}"
                );
            } else {
                assert_eq!(
                    msg, "Embedding provider returned 403 (authentication failed)",
                    "{who} {path}"
                );
                let lower = serde_json::to_string(&body).unwrap().to_ascii_lowercase();
                for needle in forbidden {
                    assert!(!lower.contains(needle), "{who} {path} leaked {needle}: {lower}");
                }
            }
        }

        // MCP tools/call memory_search
        let mcp_resp = server
            .post("/mcp")
            .add_header(AUTHORIZATION, bearer_auth(token))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "memory_search",
                    "arguments": {
                        "project": project_id,
                        "query": "architecture"
                    }
                }
            }))
            .await;
        mcp_resp.assert_status_ok();
        let mcp_body: Value = mcp_resp.json();
        assert_eq!(mcp_body["result"]["is_error"], true, "{who} mcp search");
        let mcp_text = mcp_body["result"]["content"][0]["text"].as_str().unwrap();
        if is_unrestricted_admin {
            assert!(
                mcp_text.contains("Gemini embedding key abc-secret denied for billing account acme-org"),
                "{who} mcp search admin expected raw error, got: {mcp_text}"
            );
        } else {
            assert_eq!(
                mcp_text, "Error: Embedding provider returned 403 (authentication failed)",
                "{who} mcp search"
            );
            let lower = serde_json::to_string(&mcp_body)
                .unwrap()
                .to_ascii_lowercase();
            for needle in forbidden {
                assert!(
                    !lower.contains(needle),
                    "{who} mcp search leaked {needle}: {lower}"
                );
            }
        }
    }

    // 2. Write routes (POST/PUT memories + MCP memory_add): member and
    //    project-scoped admin receive sanitised errors; unrestricted admin
    //    keeps raw upstream text.
    for (who, token, is_unrestricted_admin) in [
        ("member", member_token.as_str(), false),
        ("scoped_admin", scoped_admin_token.as_str(), false),
        ("admin", admin_token.as_str(), true),
    ] {
        let create_resp = server
            .post(&format!("/projects/{project_id}/memories"))
            .add_header(AUTHORIZATION, bearer_auth(token))
            .json(&json!({ "title": "Decision", "content": "Decision body" }))
            .await;
        create_resp.assert_status(StatusCode::SERVICE_UNAVAILABLE);
        let create_body: Value = create_resp.json();
        let create_msg = create_body["error"]["message"].as_str().unwrap();

        let update_resp = server
            .put(&format!("/projects/{project_id}/memories/{agent_memory_id}"))
            .add_header(AUTHORIZATION, bearer_auth(token))
            .json(&json!({ "content": "Updated decision body" }))
            .await;
        update_resp.assert_status(StatusCode::SERVICE_UNAVAILABLE);
        let update_body: Value = update_resp.json();
        let update_msg = update_body["error"]["message"].as_str().unwrap();

        let mcp_add_resp = server
            .post("/mcp")
            .add_header(AUTHORIZATION, bearer_auth(token))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "memory_add",
                    "arguments": {
                        "project": project_id,
                        "title": "MCP Decision",
                        "content": "MCP decision body"
                    }
                }
            }))
            .await;
        mcp_add_resp.assert_status_ok();
        let mcp_add_body: Value = mcp_add_resp.json();
        assert_eq!(mcp_add_body["result"]["is_error"], true, "{who} mcp add");
        let mcp_add_text = mcp_add_body["result"]["content"][0]["text"]
            .as_str()
            .unwrap();

        if is_unrestricted_admin {
            for (label, text) in [
                ("create", create_msg),
                ("update", update_msg),
                ("mcp_add", mcp_add_text),
            ] {
                assert!(
                    text.contains("Gemini embedding key abc-secret denied for billing account acme-org"),
                    "{who} {label} admin expected raw error, got: {text}"
                );
            }
        } else {
            assert_eq!(
                create_msg,
                "Embedding provider returned 403 (authentication failed)",
                "{who} create"
            );
            assert_eq!(
                update_msg,
                "Embedding provider returned 403 (authentication failed)",
                "{who} update"
            );
            assert_eq!(
                mcp_add_text,
                "Error: Embedding provider returned 403 (authentication failed)",
                "{who} mcp_add"
            );
            for (label, val) in [
                ("create", &create_body),
                ("update", &update_body),
                ("mcp_add", &mcp_add_body),
            ] {
                let lower = serde_json::to_string(val).unwrap().to_ascii_lowercase();
                for needle in forbidden {
                    assert!(!lower.contains(needle), "{who} {label} leaked {needle}: {lower}");
                }
            }
        }
    }

    // 3. Any route behind `require_auth` returning `Error::Llm` obeys the same
    //    policy for both Bearer tokens and browser session cookies.
    for (who, header_name, header_val, is_unrestricted_admin) in [
        ("member_token", AUTHORIZATION, bearer_auth(&member_token), false),
        ("ro_admin_token", AUTHORIZATION, bearer_auth(&ro_admin_token), false),
        ("scoped_admin_token", AUTHORIZATION, bearer_auth(&scoped_admin_token), false),
        ("admin_token", AUTHORIZATION, bearer_auth(&admin_token), true),
        (
            "member_cookie",
            COOKIE,
            HeaderValue::from_static("fold_session=sess-provider-err-member"),
            false,
        ),
        (
            "admin_cookie",
            COOKIE,
            HeaderValue::from_static("fold_session=sess-provider-err-admin"),
            true,
        ),
    ] {
        let resp = server
            .get("/test-llm-provider-error")
            .add_header(header_name, header_val)
            .await;
        resp.assert_status(StatusCode::BAD_GATEWAY);
        let body: Value = resp.json();
        assert_eq!(body["error"]["code"], "LLM_ERROR", "{who}");
        let msg = body["error"]["message"].as_str().unwrap();
        if is_unrestricted_admin {
            assert!(
                msg.contains("Provider team-billing returned 429 Too Many Requests: billing denied for acme-org"),
                "{who} admin expected raw LLM error, got: {msg}"
            );
        } else {
            assert_eq!(msg, "LLM provider returned 429 (rate limited)", "{who}");
            let lower = serde_json::to_string(&body).unwrap().to_ascii_lowercase();
            for needle in forbidden {
                assert!(!lower.contains(needle), "{who} leaked {needle}: {lower}");
            }
        }
    }

    emb_handle.abort();
}

#[tokio::test]
async fn memory_endpoints_sanitise_legacy_marker_errors_for_members_and_keep_raw_for_admins() {
    let (server, pool) = build_test_app().await;
    let project_dir = tempfile::TempDir::new().unwrap();
    let root_str = project_dir.path().to_string_lossy().to_string();
    let project_id = create_test_project(&pool, "marker-mem-errors", "Marker Memory Errors").await;
    sqlx::query("UPDATE projects SET root_path = ? WHERE id = ?")
        .bind(&root_str)
        .bind(&project_id)
        .execute(&pool)
        .await
        .unwrap();

    let member_id = create_test_user(&pool).await;
    db::add_project_member(&pool, &project_id, &member_id, "member", None)
        .await
        .unwrap();

    let admin_token = create_test_token(&pool, "test-user", None).await;
    let member_token = create_test_token(&pool, &member_id, None).await;
    let scoped_scope = serde_json::to_string(&vec![project_id.clone()]).unwrap();
    let scoped_admin_token = create_test_token(&pool, "test-user", Some(&scoped_scope)).await;
    let ro_admin_token = create_test_token(&pool, "test-user", None).await;
    let ro_hash = hex::encode(Sha256::digest(ro_admin_token.as_bytes()));
    sqlx::query("UPDATE api_tokens SET read_only = 1 WHERE token_hash = ?")
        .bind(&ro_hash)
        .execute(&pool)
        .await
        .unwrap();

    let summary_marker_id = uuid::Uuid::new_v4().to_string();
    let custom_marker_id = uuid::Uuid::new_v4().to_string();
    let unreadable_marker_id = uuid::Uuid::new_v4().to_string();

    let summary_meta = r#"{"index_failed":true,"failure_stage":"summary","error":"LLM error: Provider returned 429 Too Many Requests: Gemini dunning decision is deny for billing account acme-org (key=abc-secret)"}"#;
    let custom_meta = r#"{"index_failed":true,"error":"Provider team-billing deferred by upstream Retry-After for 600s more"}"#;
    let unreadable_meta = json!({
        "unreadable": true,
        "error": format!("Failed to open {root_str}/docs/locked.md: Permission denied (os error 13)")
    })
    .to_string();

    for (id, file_path, metadata) in [
        (&summary_marker_id, "docs/llm-fail.md", summary_meta),
        (&custom_marker_id, "docs/custom-fail.md", custom_meta),
        (&unreadable_marker_id, "docs/locked.md", unreadable_meta.as_str()),
    ] {
        sqlx::query(
            "INSERT INTO memories (id, project_id, type, source, content, file_path, metadata) \
             VALUES (?, ?, 'codebase', 'file', ?, ?, ?)",
        )
        .bind(id)
        .bind(&project_id)
        .bind(fold_core::models::SKIP_MARKER_CONTENT)
        .bind(file_path)
        .bind(metadata)
        .execute(&pool)
        .await
        .unwrap();
    }

    let root_lower = root_str.to_ascii_lowercase();
    let forbidden = [
        "gemini",
        "team-billing",
        "acme-org",
        "abc-secret",
        "dunning",
        root_lower.as_str(),
    ];

    for (who, token) in [
        ("member", member_token.as_str()),
        ("ro_admin", ro_admin_token.as_str()),
        ("scoped_admin", scoped_admin_token.as_str()),
    ] {
        // Project memory list
        let list_resp = server
            .get(&format!("/projects/{project_id}/memories"))
            .add_header(AUTHORIZATION, bearer_auth(token))
            .await;
        list_resp.assert_status_ok();
        let list_body: Value = list_resp.json();
        let mems = list_body["memories"].as_array().unwrap();
        assert_eq!(mems.len(), 3, "{who} project memories");

        let find_err = |id: &str| {
            mems.iter()
                .find(|m| m["id"] == id)
                .and_then(|m| m["metadata"]["error"].as_str())
                .expect("marker error present")
        };
        assert_eq!(
            find_err(&summary_marker_id),
            "LLM provider returned 429 (rate limited)",
            "{who} list summary marker"
        );
        assert_eq!(
            find_err(&custom_marker_id),
            "Provider returned 429 (rate limited)",
            "{who} list custom marker"
        );
        assert_eq!(
            find_err(&unreadable_marker_id),
            "Failed to open docs/locked.md: Permission denied (os error 13)",
            "{who} list unreadable marker"
        );

        let list_lower = serde_json::to_string(&list_body)
            .unwrap()
            .to_ascii_lowercase();
        for needle in forbidden {
            assert!(
                !list_lower.contains(needle),
                "{who} /projects/:id/memories leaked {needle}: {list_lower}"
            );
        }

        // Single memory detail
        let get_summary_resp = server
            .get(&format!("/projects/{project_id}/memories/{summary_marker_id}"))
            .add_header(AUTHORIZATION, bearer_auth(token))
            .await;
        get_summary_resp.assert_status_ok();
        let get_summary: Value = get_summary_resp.json();
        assert_eq!(
            get_summary["metadata"]["error"],
            "LLM provider returned 429 (rate limited)",
            "{who} get summary marker"
        );

        let get_custom_resp = server
            .get(&format!("/projects/{project_id}/memories/{custom_marker_id}"))
            .add_header(AUTHORIZATION, bearer_auth(token))
            .await;
        get_custom_resp.assert_status_ok();
        let get_custom: Value = get_custom_resp.json();
        assert_eq!(
            get_custom["metadata"]["error"],
            "Provider returned 429 (rate limited)",
            "{who} get custom marker"
        );

        // Memory context endpoint
        let ctx_resp = server
            .get(&format!(
                "/projects/{project_id}/memories/context/{summary_marker_id}"
            ))
            .add_header(AUTHORIZATION, bearer_auth(token))
            .await;
        ctx_resp.assert_status_ok();
        let ctx_body: Value = ctx_resp.json();
        assert_eq!(
            ctx_body["memory"]["metadata"]["error"],
            "LLM provider returned 429 (rate limited)",
            "{who} memory context"
        );

        // Global /memories endpoint
        let global_resp = server
            .get("/memories")
            .add_header(AUTHORIZATION, bearer_auth(token))
            .await;
        global_resp.assert_status_ok();
        let global_body: Value = global_resp.json();
        let global_lower = serde_json::to_string(&global_body)
            .unwrap()
            .to_ascii_lowercase();
        for needle in forbidden {
            assert!(
                !global_lower.contains(needle),
                "{who} /memories leaked {needle}: {global_lower}"
            );
        }

        // Project health also hides custom provider label on stage-less marker.
        let health_resp = server
            .get(&format!("/projects/{project_id}/health"))
            .add_header(AUTHORIZATION, bearer_auth(token))
            .await;
        health_resp.assert_status_ok();
        let health_body: Value = health_resp.json();
        let unindexed = health_body["index"]["unindexed_files"]["files"]
            .as_array()
            .unwrap();
        let custom_row = unindexed
            .iter()
            .find(|r| r["path"] == "docs/custom-fail.md")
            .expect("custom-fail row present on /health");
        assert_eq!(custom_row["error"], "Provider returned 429", "{who} /health");
        let health_lower = serde_json::to_string(&health_body)
            .unwrap()
            .to_ascii_lowercase();
        for needle in forbidden {
            assert!(
                !health_lower.contains(needle),
                "{who} /health leaked {needle}: {health_lower}"
            );
        }
    }

    // Unrestricted admin keeps the raw stored metadata on memory endpoints.
    let admin_detail: Value = server
        .get(&format!("/projects/{project_id}/memories/{summary_marker_id}"))
        .add_header(AUTHORIZATION, bearer_auth(&admin_token))
        .await
        .json();
    assert!(admin_detail["metadata"]["error"]
        .as_str()
        .unwrap()
        .contains("Gemini dunning decision is deny"));

    let admin_global: Value = server
        .get("/memories")
        .add_header(AUTHORIZATION, bearer_auth(&admin_token))
        .await
        .json();
    let admin_custom = admin_global["memories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == custom_marker_id)
        .expect("admin sees custom marker on /memories");
    assert_eq!(
        admin_custom["metadata"]["error"],
        "Provider team-billing deferred by upstream Retry-After for 600s more"
    );
}
