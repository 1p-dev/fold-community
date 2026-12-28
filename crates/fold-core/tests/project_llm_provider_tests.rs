//! The admin API that decides which LLM provider, and so whose account, pays for
//! a project's calls.

mod common;

use axum::http::{header::AUTHORIZATION, HeaderValue, StatusCode};
use common::{bearer_auth, build_test_app, create_test_project, create_test_token};
use fold_core::db::{self, DbPool};
use serde_json::{json, Value};

async fn token_for_role(pool: &DbPool, role: &str) -> HeaderValue {
    let id = format!("{role}-user");
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at)
         VALUES (?, 'local', ?, ?, ?, ?, datetime('now'))",
    )
    .bind(&id)
    .bind(&id)
    .bind(format!("{id}@example.com"))
    .bind(&id)
    .bind(role)
    .execute(pool)
    .await
    .expect("insert user");
    bearer_auth(&create_test_token(pool, &id, None).await)
}

async fn chosen(pool: &DbPool, project: &str) -> Option<String> {
    db::get_project_llm_provider_id(pool, project)
        .await
        .expect("read the project's provider")
}

#[tokio::test]
async fn an_admin_chooses_the_provider_and_returns_to_the_default() {
    let (server, pool) = build_test_app().await;
    let admin = token_for_role(&pool, "admin").await;
    let project = create_test_project(&pool, "paid-apart", "Paid apart").await;

    // Two accounts of one type, told apart by label.
    let mut ids = Vec::new();
    for name in ["team-a", "team-b"] {
        let response = server
            .post("/providers/llm")
            .add_header(AUTHORIZATION, admin.clone())
            .json(&json!({
                "name": name,
                "provider_type": "openai_compat",
                "projects_only": true,
                "api_key": "REPLACE_WITH_GENERATED_TOKEN",
                "config": {"endpoint": "http://127.0.0.1:1/v1"}
            }))
            .await;
        response.assert_status_ok();
        let body: Value = response.json();
        assert_eq!(body["projects_only"], true);
        assert_eq!(body["config"]["provider_type"], "openai_compat");
        ids.push(body["id"].as_str().unwrap().to_string());
    }

    let url = format!("/projects/{project}/llm-provider");
    let response = server
        .get(&url)
        .add_header(AUTHORIZATION, admin.clone())
        .await;
    response.assert_status_ok();
    assert!(response.json::<Value>()["provider"].is_null());

    let response = server
        .put(&url)
        .add_header(AUTHORIZATION, admin.clone())
        .json(&json!({ "provider_id": ids[1] }))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["provider"]["name"], "team-b");
    assert!(
        !body.to_string().contains("REPLACE_WITH"),
        "the key stays in the provider store"
    );
    assert_eq!(chosen(&pool, &project).await.as_deref(), Some(&*ids[1]));

    // A provider in use can't be deleted from under its project.
    let response = server
        .delete(&format!("/providers/llm/{}", ids[1]))
        .add_header(AUTHORIZATION, admin.clone())
        .await;
    response.assert_status(StatusCode::CONFLICT);

    let response = server
        .put(&url)
        .add_header(AUTHORIZATION, admin.clone())
        .json(&json!({ "provider_id": null }))
        .await;
    response.assert_status_ok();
    assert_eq!(chosen(&pool, &project).await, None);
    server
        .delete(&format!("/providers/llm/{}", ids[1]))
        .add_header(AUTHORIZATION, admin)
        .await
        .assert_status_ok();
}

#[tokio::test]
async fn a_refused_choice_changes_nothing() {
    let (server, pool) = build_test_app().await;
    let admin = token_for_role(&pool, "admin").await;
    let project = create_test_project(&pool, "kept", "Kept").await;
    let provider = |name: &'static str, enabled| db::CreateLlmProvider {
        name: name.to_string(),
        enabled,
        priority: 1,
        auth_type: "api_key".to_string(),
        api_key: Some("unused".to_string()),
        config: json!({"provider_type": "openai_compat"}),
        projects_only: true,
    };
    let current = db::create_llm_provider(&pool, provider("current", true))
        .await
        .unwrap();
    let disabled = db::create_llm_provider(&pool, provider("disabled", false))
        .await
        .unwrap();
    db::set_project_llm_provider_id(&pool, &project, Some(&current.id))
        .await
        .unwrap();

    let url = format!("/projects/{project}/llm-provider");
    for body in [
        // Leaving the field out, or misspelling it, is not "use the default".
        json!({}),
        json!({ "llm_provider_id": null }),
        json!({ "provider_id": "no-such-provider" }),
        json!({ "provider_id": disabled.id }),
    ] {
        let response = server
            .put(&url)
            .add_header(AUTHORIZATION, admin.clone())
            .json(&body)
            .await;
        assert!(
            response.status_code().is_client_error(),
            "accepted {body}: {}",
            response.status_code()
        );
        assert_eq!(
            chosen(&pool, &project).await.as_deref(),
            Some(current.id.as_str())
        );
    }
}

#[tokio::test]
async fn only_server_admins_see_or_choose_who_pays() {
    let (server, pool) = build_test_app().await;
    let project = create_test_project(&pool, "members", "Members").await;
    let member = token_for_role(&pool, "member").await;
    token_for_role(&pool, "admin").await;
    let scope = serde_json::to_string(&[&project]).unwrap();
    let scoped_admin = bearer_auth(&create_test_token(&pool, "admin-user", Some(&scope)).await);

    // A member with full rights on the project still may not.
    sqlx::query(
        "INSERT INTO project_members (project_id, user_id, role) VALUES (?, 'member-user', 'member')",
    )
    .bind(&project)
    .execute(&pool)
    .await
    .expect("add project member");

    let url = format!("/projects/{project}/llm-provider");
    for (who, token) in [("member", member), ("scoped admin token", scoped_admin)] {
        for response in [
            server
                .get(&url)
                .add_header(AUTHORIZATION, token.clone())
                .await,
            server
                .put(&url)
                .add_header(AUTHORIZATION, token.clone())
                .json(&json!({ "provider_id": null }))
                .await,
            server
                .get("/providers/llm/token-usage")
                .add_header(AUTHORIZATION, token.clone())
                .await,
        ] {
            assert_eq!(response.status_code(), StatusCode::FORBIDDEN, "{who}");
        }
    }
    server
        .get(&url)
        .await
        .assert_status(StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn editing_a_labelled_provider_keeps_its_type_and_scope() {
    let (server, pool) = build_test_app().await;
    let admin = token_for_role(&pool, "admin").await;
    let provider = db::create_llm_provider(
        &pool,
        db::CreateLlmProvider {
            name: "team-a".to_string(),
            enabled: true,
            priority: 1,
            auth_type: "api_key".to_string(),
            api_key: Some("unused".to_string()),
            config: json!({"provider_type": "openai_compat", "model": "old"}),
            projects_only: true,
        },
    )
    .await
    .unwrap();

    let response = server
        .put(&format!("/providers/llm/{}", provider.id))
        .add_header(AUTHORIZATION, admin)
        .json(&json!({ "config": {"model": "new"} }))
        .await;
    response.assert_status_ok();
    let body: Value = response.json();
    assert_eq!(body["config"]["model"], "new");
    assert_eq!(body["config"]["provider_type"], "openai_compat");
    assert_eq!(body["projects_only"], true);
}
