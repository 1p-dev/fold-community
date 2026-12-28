//! Integration tests for API tokens that carry less than their user's access:
//! - `project_ids` on `POST /auth/tokens` limits a token to named projects
//! - `read_only` stops a token changing anything, over HTTP and MCP, whatever
//!   its user may do
//! - tokens made before either existed keep their access
//! - reading a project's memories needs read access, not write access

mod common;

use axum::http::header::AUTHORIZATION;
use axum::http::{Method, StatusCode};
use axum_test::TestServer;
use common::{bearer_auth, build_test_app, create_test_project, create_test_token};
use fold_core::db::{self, DbPool};
use serde_json::{json, Value};

const READ_ONLY_MESSAGE: &str = "This API token is read-only";

async fn create_user(pool: &DbPool, id: &str, role: &str) {
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at) \
         VALUES (?, 'local', ?, ?, ?, ?, datetime('now'))",
    )
    .bind(id)
    .bind(id)
    .bind(format!("{id}@test.invalid"))
    .bind(id)
    .bind(role)
    .execute(pool)
    .await
    .expect("create user");
}

async fn add_member(pool: &DbPool, project_id: &str, user_id: &str, role: &str) {
    db::add_project_member(pool, project_id, user_id, role, None)
        .await
        .expect("add project member");
}

/// Insert a token and mark it read-only.
async fn create_read_only_token(pool: &DbPool, user_id: &str, project_ids: Option<&str>) -> String {
    let token = create_test_token(pool, user_id, project_ids).await;
    sqlx::query("UPDATE api_tokens SET read_only = 1 WHERE token_prefix = ?")
        .bind(&token[5..13])
        .execute(pool)
        .await
        .expect("mark token read-only");
    token
}

async fn token_count(pool: &DbPool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM api_tokens")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Send a request and return its status and body text.
async fn send(
    server: &TestServer,
    method: Method,
    path: &str,
    token: &str,
) -> (StatusCode, String) {
    let response = server
        .method(method, path)
        .add_header(AUTHORIZATION, bearer_auth(token))
        .await;
    (response.status_code(), response.text())
}

async fn mcp(server: &TestServer, token: &str, method: &str, params: Value) -> Value {
    let response = server
        .post("/mcp")
        .add_header(AUTHORIZATION, bearer_auth(token))
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
        .await;
    assert_eq!(response.status_code(), StatusCode::OK, "MCP {method}");
    response.json()
}

async fn mcp_tool_names(server: &TestServer, token: &str) -> Vec<String> {
    let body = mcp(server, token, "tools/list", json!({})).await;
    let mut names: Vec<String> = body["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

// ============================================================================
// Creating tokens
// ============================================================================

#[tokio::test]
async fn created_token_stores_and_reports_its_limits() {
    let (server, pool) = build_test_app().await;
    let project_a = create_test_project(&pool, "limit-a", "Limit A").await;
    let project_b = create_test_project(&pool, "limit-b", "Limit B").await;
    create_user(&pool, "u-limited", "member").await;
    add_member(&pool, &project_a, "u-limited", "viewer").await;
    add_member(&pool, &project_b, "u-limited", "viewer").await;
    let admin = create_test_token(&pool, "test-user", None).await;

    // Slugs and IDs are both accepted; a project named twice is stored once.
    let response = server
        .post("/auth/tokens")
        .add_header(AUTHORIZATION, bearer_auth(&admin))
        .json(&json!({
            "name": "reader",
            "user_id": "u-limited",
            "project_ids": ["limit-a", project_a, project_b],
            "read_only": true
        }))
        .await;
    assert_eq!(response.status_code(), StatusCode::OK);
    let created: Value = response.json();
    assert_eq!(created["project_ids"], json!([project_a, project_b]));
    assert_eq!(created["read_only"], true);

    // A token asked for without limits has none, as before.
    let response = server
        .post("/auth/tokens")
        .add_header(AUTHORIZATION, bearer_auth(&admin))
        .json(&json!({ "name": "plain", "user_id": "u-limited", "scopes": ["read"] }))
        .await;
    assert_eq!(response.status_code(), StatusCode::OK);
    let plain: Value = response.json();
    assert_eq!(plain["project_ids"], Value::Null);
    assert_eq!(plain["read_only"], false);

    // Both listings report the limits.
    let user_token = plain["token"].as_str().unwrap();
    for (path, token) in [
        ("/auth/admin/users/u-limited/tokens", admin.as_str()),
        ("/auth/tokens", user_token),
    ] {
        let response = server
            .get(path)
            .add_header(AUTHORIZATION, bearer_auth(token))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK, "{path}");
        let body: Value = response.json();
        let tokens = body["tokens"].as_array().unwrap();
        let named = |name: &str| {
            tokens
                .iter()
                .find(|token| token["name"] == name)
                .unwrap_or_else(|| panic!("{path}: token {name} is listed"))
        };
        assert_eq!(
            named("reader")["project_ids"],
            json!([project_a, project_b])
        );
        assert_eq!(named("reader")["read_only"], true);
        assert_eq!(named("plain")["project_ids"], Value::Null);
        assert_eq!(named("plain")["read_only"], false);
    }
}

#[tokio::test]
async fn token_creation_refuses_projects_it_cannot_limit_to() {
    let (server, pool) = build_test_app().await;
    let readable = create_test_project(&pool, "readable", "Readable").await;
    let hidden = create_test_project(&pool, "hidden", "Hidden").await;
    create_user(&pool, "u-limited", "member").await;
    add_member(&pool, &readable, "u-limited", "viewer").await;
    let admin = create_test_token(&pool, "test-user", None).await;
    let before = token_count(&pool).await;

    let mut refusals = Vec::new();
    for (project_ids, expected) in [
        // An empty list must not turn into a token for every project.
        (json!([]), StatusCode::BAD_REQUEST),
        (json!(["no-such-project"]), StatusCode::NOT_FOUND),
        (json!([hidden]), StatusCode::NOT_FOUND),
        // One bad project refuses the whole token.
        (json!([readable, "hidden"]), StatusCode::NOT_FOUND),
        (json!([""]), StatusCode::NOT_FOUND),
    ] {
        let response = server
            .post("/auth/tokens")
            .add_header(AUTHORIZATION, bearer_auth(&admin))
            .json(&json!({
                "name": "refused",
                "user_id": "u-limited",
                "project_ids": project_ids
            }))
            .await;
        assert_eq!(response.status_code(), expected, "{project_ids}");
        refusals.push(response.text());
    }
    assert_eq!(token_count(&pool).await, before, "no token may be stored");

    // A hidden project reads exactly like one that does not exist.
    assert_eq!(
        refusals[1].replace("no-such-project", "X"),
        refusals[2].replace(&hidden, "X")
    );
}

// ============================================================================
// Project-limited tokens
// ============================================================================

#[tokio::test]
async fn project_limited_token_reaches_only_its_projects() {
    let (server, pool) = build_test_app().await;
    let inside = create_test_project(&pool, "inside", "Inside").await;
    let outside = create_test_project(&pool, "outside", "Outside").await;
    create_user(&pool, "u-member", "member").await;
    add_member(&pool, &inside, "u-member", "member").await;
    add_member(&pool, &outside, "u-member", "member").await;
    let admin = create_test_token(&pool, "test-user", None).await;

    for user_id in ["u-member", "test-user"] {
        let response = server
            .post("/auth/tokens")
            .add_header(AUTHORIZATION, bearer_auth(&admin))
            .json(&json!({ "name": "limited", "user_id": user_id, "project_ids": ["inside"] }))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        let created: Value = response.json();
        let token = created["token"].as_str().unwrap();

        let response = server
            .get("/projects")
            .add_header(AUTHORIZATION, bearer_auth(token))
            .await;
        let body: Value = response.json();
        assert_eq!(body["total"], 1, "{user_id}");
        assert_eq!(body["projects"][0]["slug"], "inside", "{user_id}");

        // It keeps the user's write access inside the limit.
        let (status, _) = send(
            &server,
            Method::PUT,
            &format!("/projects/{inside}/pause"),
            token,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{user_id}");

        for (method, path) in [
            (Method::GET, format!("/projects/{outside}")),
            (Method::GET, "/projects/outside/memories".to_string()),
            (Method::PUT, format!("/projects/{outside}/pause")),
        ] {
            let (status, _) = send(&server, method.clone(), &path, token).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{user_id} {method} {path}");
        }
        for path in [
            "/auth/tokens",
            "/auth/connections",
            "/users",
            "/groups",
            "/status",
            "/providers/llm",
        ] {
            let (status, _) = send(&server, Method::GET, path, token).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{user_id} GET {path}");
        }

        let list = mcp(
            &server,
            token,
            "tools/call",
            json!({ "name": "project_list", "arguments": {} }),
        )
        .await;
        let text = list["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("inside") && !text.contains("outside"));

        // Any tool outside the project-scoped allowlist is refused.
        let unknown = mcp(
            &server,
            token,
            "tools/call",
            json!({ "name": "no_such_tool", "arguments": {} }),
        )
        .await;
        assert_eq!(
            unknown["error"]["message"],
            "Permission denied: this operation requires an unrestricted credential",
            "{user_id}"
        );
    }
}

// ============================================================================
// Read-only tokens
// ============================================================================

#[tokio::test]
async fn read_only_token_cannot_change_anything_even_for_an_admin() {
    let (server, pool) = build_test_app().await;
    let project = create_test_project(&pool, "ro", "Read Only").await;
    create_user(&pool, "u-other", "member").await;
    let scope = serde_json::to_string(&vec![&project]).unwrap();
    let unlimited = create_read_only_token(&pool, "test-user", None).await;
    let limited = create_read_only_token(&pool, "test-user", Some(&scope)).await;
    let tokens_before = token_count(&pool).await;
    let id = "00000000-0000-4000-8000-000000000000";

    for token in [&unlimited, &limited] {
        for (method, path) in [
            (Method::POST, "/projects".to_string()),
            (Method::PUT, format!("/projects/{project}")),
            (Method::DELETE, format!("/projects/{project}")),
            (Method::PUT, format!("/projects/{project}/pause")),
            (Method::DELETE, format!("/projects/{project}/pause")),
            (Method::POST, format!("/projects/{project}/reindex")),
            (Method::POST, format!("/projects/{project}/heal")),
            (Method::POST, format!("/projects/{project}/sync")),
            (Method::POST, format!("/projects/{project}/sync-commits")),
            (
                Method::POST,
                format!("/projects/{project}/sync-pull-requests"),
            ),
            (Method::POST, format!("/projects/{project}/files/skipped")),
            (Method::POST, format!("/projects/{project}/notify-changes")),
            (Method::POST, format!("/projects/{project}/relocate")),
            (Method::POST, format!("/projects/{project}/webhook")),
            (Method::DELETE, format!("/projects/{project}/webhook")),
            (Method::POST, format!("/projects/{project}/members")),
            (Method::PUT, format!("/projects/{project}/members/u-other")),
            (
                Method::PATCH,
                format!("/projects/{project}/members/u-other"),
            ),
            (
                Method::DELETE,
                format!("/projects/{project}/members/u-other"),
            ),
            (Method::POST, format!("/projects/{project}/group-members")),
            (Method::PUT, format!("/projects/{project}/config/algorithm")),
            (Method::POST, format!("/projects/{project}/memories")),
            (Method::PUT, format!("/projects/{project}/memories/{id}")),
            (Method::DELETE, format!("/projects/{project}/memories/{id}")),
            (Method::POST, format!("/projects/{project}/memories/flush")),
            (Method::POST, format!("/status/jobs/{id}/cancel")),
            (Method::POST, "/auth/tokens".to_string()),
            (Method::DELETE, format!("/auth/tokens/{id}")),
            (
                Method::DELETE,
                format!("/auth/admin/users/u-other/tokens/{id}"),
            ),
            (Method::DELETE, format!("/auth/connections/{id}")),
            (Method::POST, "/users".to_string()),
            (Method::PATCH, "/users/test-user".to_string()),
            (Method::DELETE, "/users/u-other".to_string()),
            (Method::POST, "/groups".to_string()),
            (Method::POST, "/providers/llm".to_string()),
            (Method::POST, "/providers/embedding".to_string()),
        ] {
            let (status, body) = send(&server, method.clone(), &path, token).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
            assert!(body.contains(READ_ONLY_MESSAGE), "{method} {path}: {body}");
        }

        // The query form of the token is held to the same rule.
        let response = server
            .post(&format!("/projects/{project}/reindex"))
            .add_query_param("token", token)
            .await;
        assert_eq!(response.status_code(), StatusCode::FORBIDDEN);

        // Reads that belong to an account, or that start something, are closed.
        for path in [
            "/auth/tokens",
            "/auth/admin/users/u-other/tokens",
            "/auth/connections",
            "/users",
            "/groups",
            "/providers/llm",
            "/providers/llm/openai/oauth/authorize",
            &format!("/projects/{project}/webhook"),
        ] {
            let (status, _) = send(&server, Method::GET, path, token).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "GET {path}");
        }
        let response = server
            .get("/providers/llm/openai/oauth/authorize")
            .add_query_param("token", token)
            .await;
        assert_eq!(response.status_code(), StatusCode::FORBIDDEN);
    }

    assert_eq!(token_count(&pool).await, tokens_before);
    assert!(db::get_project(&pool, &project).await.is_ok());
    assert!(!db::get_project_pause(&pool, &project).await.unwrap().paused);
    assert!(db::get_user(&pool, "u-other").await.is_ok());
}

#[tokio::test]
async fn read_only_token_can_read_its_users_projects() {
    let (server, pool) = build_test_app().await;
    let project = create_test_project(&pool, "ro-read", "Read Only Read").await;
    let foreign = create_test_project(&pool, "ro-foreign", "Read Only Foreign").await;
    create_user(&pool, "u-viewer", "member").await;
    add_member(&pool, &project, "u-viewer", "viewer").await;
    let token = create_read_only_token(&pool, "u-viewer", None).await;

    for path in [
        "/auth/me".to_string(),
        "/projects".to_string(),
        "/projects/groups".to_string(),
        "/memories".to_string(),
        "/status".to_string(),
        "/status/jobs".to_string(),
        format!("/projects/{project}"),
        format!("/projects/{project}/health"),
        format!("/projects/{project}/jobs"),
        format!("/projects/{project}/members"),
        format!("/projects/{project}/config/algorithm"),
        format!("/projects/{project}/memories"),
        "/projects/ro-read/memories".to_string(),
    ] {
        let (status, body) = send(&server, Method::GET, &path, &token).await;
        assert_eq!(status, StatusCode::OK, "GET {path}: {body}");
    }

    // The searches carry a body in a POST but only read. Without Qdrant they
    // may fail later; what counts is that access lets them through.
    for path in ["search", "context", "memories/search"] {
        let response = server
            .post(&format!("/projects/{project}/{path}"))
            .add_header(AUTHORIZATION, bearer_auth(&token))
            .json(&json!({ "query": "anything" }))
            .await;
        assert!(
            ![
                StatusCode::UNAUTHORIZED,
                StatusCode::FORBIDDEN,
                StatusCode::NOT_FOUND
            ]
            .contains(&response.status_code()),
            "POST {path}: {}",
            response.status_code()
        );

        // Being read-only does not widen what the user can see.
        let response = server
            .post(&format!("/projects/{foreign}/{path}"))
            .add_header(AUTHORIZATION, bearer_auth(&token))
            .json(&json!({ "query": "anything" }))
            .await;
        assert_eq!(response.status_code(), StatusCode::NOT_FOUND, "{path}");
    }
    let (status, _) = send(
        &server,
        Method::GET,
        &format!("/projects/{foreign}/memories"),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn read_only_token_gets_only_the_reading_mcp_tools() {
    let (server, pool) = build_test_app().await;
    let project = create_test_project(&pool, "ro-mcp", "Read Only MCP").await;
    let token = create_read_only_token(&pool, "test-user", None).await;

    let reading = [
        "file_read",
        "memory_context",
        "memory_list",
        "memory_search",
        "project_list",
        "project_stats",
        "setup",
    ];
    assert_eq!(mcp_tool_names(&server, &token).await, reading);

    // Every tool an unrestricted admin token is offered beyond those is
    // refused by name, listed or not. A new tool lands here by itself.
    let admin = create_test_token(&pool, "test-user", None).await;
    let mut refused: Vec<String> = mcp_tool_names(&server, &admin)
        .await
        .into_iter()
        .filter(|name| !reading.contains(&name.as_str()))
        .collect();
    assert!(refused.contains(&"memory_add".to_string()));
    assert!(refused.contains(&"github_project_create".to_string()));
    refused.push("no_such_tool".to_string());
    for name in refused {
        let body = mcp(
            &server,
            &token,
            "tools/call",
            json!({ "name": name, "arguments": { "project": project, "content": "x" } }),
        )
        .await;
        assert_eq!(
            body["error"]["message"],
            format!("Permission denied: {READ_ONLY_MESSAGE}"),
            "{name}"
        );
        assert!(body.get("result").is_none(), "{name}");
    }

    let body = mcp(
        &server,
        &token,
        "tools/call",
        json!({ "name": "memory_list", "arguments": { "project": "ro-mcp" } }),
    )
    .await;
    assert!(body.get("error").is_none(), "{body}");
}

// ============================================================================
// What stays the same
// ============================================================================

#[tokio::test]
async fn tokens_from_before_the_upgrade_keep_their_access() {
    let (server, pool) = build_test_app().await;
    let project = create_test_project(&pool, "before", "Before").await;

    // Put the table back to its earlier shape, with a token in it.
    sqlx::query("ALTER TABLE api_tokens DROP COLUMN read_only")
        .execute(&pool)
        .await
        .unwrap();
    let token = create_test_token(&pool, "test-user", None).await;
    db::migrate(&pool).await.expect("upgrade the database");

    let (status, _) = send(
        &server,
        Method::PUT,
        &format!("/projects/{project}/pause"),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for path in ["/auth/tokens", "/users", "/providers/llm"] {
        let (status, _) = send(&server, Method::GET, path, &token).await;
        assert_eq!(status, StatusCode::OK, "GET {path}");
    }
    assert!(mcp_tool_names(&server, &token)
        .await
        .contains(&"memory_add".to_string()));
}

#[tokio::test]
async fn viewers_can_read_a_projects_memories_but_not_change_them() {
    let (server, pool) = build_test_app().await;
    let project = create_test_project(&pool, "viewer-mem", "Viewer Memories").await;
    create_user(&pool, "u-viewer", "member").await;
    add_member(&pool, &project, "u-viewer", "viewer").await;
    let token = create_test_token(&pool, "u-viewer", None).await;
    let missing = "00000000-0000-4000-8000-000000000000";
    let memories = format!("/projects/{project}/memories");

    let (status, _) = send(&server, Method::GET, &memories, &token).await;
    assert_eq!(status, StatusCode::OK);
    // Past the access check: the memory itself does not exist.
    for path in [
        format!("{memories}/{missing}"),
        format!("{memories}/{missing}/source"),
        format!("{memories}/context/{missing}"),
    ] {
        let (status, _) = send(&server, Method::GET, &path, &token).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "GET {path}");
    }

    for (method, path) in [
        (Method::POST, memories.clone()),
        (Method::PUT, format!("{memories}/{missing}")),
        (Method::DELETE, format!("{memories}/{missing}")),
        (Method::POST, format!("{memories}/flush")),
    ] {
        let (status, _) = send(&server, method.clone(), &path, &token).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
    }
}
