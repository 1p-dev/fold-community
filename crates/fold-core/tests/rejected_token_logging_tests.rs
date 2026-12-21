//! Rejected API token logging integration tests.
//!
//! Verifies that unknown, revoked, expired, and malformed tokens each emit a
//! warn log line with the reason, safe token identifier (token id or 8-char
//! prefix, never the secret), route path (without query string), and socket
//! client IP (never untrusted X-Forwarded-For), and that floods are rate-limited.

mod common;

use axum::Router;
use fold_core::api;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tracing_subscriber::fmt::MakeWriter;

#[derive(Clone)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

struct BufferWriter(Arc<Mutex<Vec<u8>>>);

impl Write for BufferWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for SharedBuffer {
    type Writer = BufferWriter;

    fn make_writer(&'a self) -> Self::Writer {
        BufferWriter(self.0.clone())
    }
}

fn captured_text(buf: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&buf.lock().unwrap()).into_owned()
}

fn clear_buffer(buf: &Arc<Mutex<Vec<u8>>>) {
    buf.lock().unwrap().clear();
}

#[tokio::test]
async fn rejected_tokens_log_warn_with_socket_ip_safe_id_and_rate_limit() {
    let log_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(SharedBuffer(log_buf.clone()))
        .finish();
    tracing::subscriber::set_global_default(subscriber)
        .expect("single-test binary installs tracing subscriber once");

    let pool = common::setup_test_db().await;
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at) \
         VALUES ('log-user', 'github', 'log-subj', 'log@test.invalid', 'Log User', 'member', datetime('now'))",
    )
    .execute(&pool)
    .await
    .unwrap();

    // Seed a revoked token and an expired token with distinct secrets we assert never leak.
    let revoked_secret = "RevokedSecretCanary999";
    let revoked_raw = format!("fold_revk1234_{revoked_secret}");
    let revoked_hash = hex::encode(Sha256::digest(revoked_raw.as_bytes()));
    sqlx::query(
        "INSERT INTO api_tokens (id, user_id, name, token_prefix, token_hash, project_ids, revoked_at, created_at) \
         VALUES ('tok-revoked-id', 'log-user', 'Revoked', 'revk1234', ?, '[]', datetime('now', '-1 hour'), datetime('now'))",
    )
    .bind(&revoked_hash)
    .execute(&pool)
    .await
    .unwrap();

    let expired_secret = "ExpiredSecretCanary888";
    let expired_raw = format!("fold_expd5678_{expired_secret}");
    let expired_hash = hex::encode(Sha256::digest(expired_raw.as_bytes()));
    sqlx::query(
        "INSERT INTO api_tokens (id, user_id, name, token_prefix, token_hash, project_ids, expires_at, created_at) \
         VALUES ('tok-expired-id', 'log-user', 'Expired', 'expd5678', ?, '[]', datetime('now', '-1 hour'), datetime('now'))",
    )
    .bind(&expired_hash)
    .execute(&pool)
    .await
    .unwrap();

    let valid_raw = "fold_good2468_ValidSecretPart1234";
    let valid_hash = hex::encode(Sha256::digest(valid_raw.as_bytes()));
    sqlx::query(
        "INSERT INTO api_tokens (id, user_id, name, token_prefix, token_hash, project_ids, created_at) \
         VALUES ('tok-valid-id', 'log-user', 'Valid', 'good2468', ?, '[]', datetime('now'))",
    )
    .bind(&valid_hash)
    .execute(&pool)
    .await
    .unwrap();

    let state = common::build_test_state(pool).await;
    let app = Router::new()
        .merge(api::routes(state.clone()))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let client = reqwest::Client::new();
    let base = format!("http://{addr}");
    let spoofed_ip = "203.0.113.99";

    // 1. Unknown token via query param with spoofed X-Forwarded-For:
    //    logs reason=unknown, prefix=unkn9012, route=/projects (no ?token=), socket client_ip=127.0.0.1.
    let unknown_secret = "UnknownSecretCanary777";
    let unknown_raw = format!("fold_unkn9012_{unknown_secret}");
    clear_buffer(&log_buf);
    let resp = client
        .get(format!("{base}/projects?token={unknown_raw}"))
        .header("X-Forwarded-For", spoofed_ip)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    let log = captured_text(&log_buf);
    assert!(log.contains("API token rejected"), "missing warn: {log}");
    assert!(
        log.contains("reason=\"unknown\"") || log.contains("reason=unknown"),
        "{log}"
    );
    assert!(log.contains("unkn9012"), "missing safe prefix: {log}");
    assert!(log.contains("/projects"), "missing route: {log}");
    assert!(log.contains("127.0.0.1"), "missing socket IP: {log}");
    assert!(!log.contains(unknown_secret), "secret leaked in log: {log}");
    assert!(
        !log.contains("?token="),
        "query string leaked in log: {log}"
    );
    assert!(
        !log.contains(spoofed_ip),
        "untrusted X-Forwarded-For logged: {log}"
    );

    // 2. Revoked token on require_token route: logs reason=revoked and token_id.
    clear_buffer(&log_buf);
    let resp = client
        .get(format!("{base}/projects"))
        .header("Authorization", format!("Bearer {revoked_raw}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    let log = captured_text(&log_buf);
    assert!(log.contains("revoked"), "{log}");
    assert!(log.contains("tok-revoked-id"), "{log}");
    assert!(log.contains("revk1234"), "{log}");
    assert!(log.contains("127.0.0.1"), "{log}");
    assert!(
        !log.contains(revoked_secret),
        "revoked secret leaked: {log}"
    );

    // 3. Expired token on require_auth route (/status): logs reason=expired and token_id.
    clear_buffer(&log_buf);
    let resp = client
        .get(format!("{base}/status"))
        .header("Authorization", format!("Bearer {expired_raw}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    let log = captured_text(&log_buf);
    assert!(log.contains("expired"), "{log}");
    assert!(log.contains("tok-expired-id"), "{log}");
    assert!(log.contains("expd5678"), "{log}");
    assert!(log.contains("/status"), "{log}");
    assert!(log.contains("127.0.0.1"), "{log}");
    assert!(
        !log.contains(expired_secret),
        "expired secret leaked: {log}"
    );

    // 4. Malformed token (non-fold secret): logs reason=malformed, never logs the secret.
    let malformed_secret = "not_a_fold_secret_canary_666";
    clear_buffer(&log_buf);
    let resp = client
        .get(format!("{base}/projects"))
        .header("Authorization", format!("Bearer {malformed_secret}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    let log = captured_text(&log_buf);
    assert!(log.contains("malformed"), "{log}");
    assert!(
        !log.contains(malformed_secret),
        "malformed secret leaked: {log}"
    );

    // 4b. Non-Bearer Authorization header (e.g. Basic from reverse proxy) + valid ?token=
    //     falls back to ?token= and succeeds with 200 OK and zero rejection warns.
    clear_buffer(&log_buf);
    let resp = client
        .get(format!("{base}/projects?token={valid_raw}"))
        .header("Authorization", "Basic dXNlcjpwYXNz")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let log = captured_text(&log_buf);
    assert!(
        !log.contains("API token rejected"),
        "valid ?token= fallback with Basic header must not log a rejection: {log}"
    );

    // 4c. Non-Bearer Authorization header WITHOUT ?token= still logs reason=malformed and 401.
    clear_buffer(&log_buf);
    let resp = client
        .get(format!("{base}/projects"))
        .header("Authorization", "Basic dXNlcjpwYXNz")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    let log = captured_text(&log_buf);
    assert!(log.contains("API token rejected"), "missing warn: {log}");
    assert!(log.contains("malformed"), "{log}");
    assert!(
        !log.contains("dXNlcjpwYXNz"),
        "Basic header credentials leaked in log: {log}"
    );

    // 5. Flood of repeated bad tokens with the same prefix is rate-limited (3 lines max per window).
    clear_buffer(&log_buf);
    for _ in 0..12 {
        let resp = client
            .get(format!("{base}/projects"))
            .header("Authorization", "Bearer fold_flod1111_FloodCanary555")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    }
    let log = captured_text(&log_buf);
    let warn_count = log.matches("API token rejected").count();
    assert_eq!(
        warn_count, 3,
        "expected per-prefix rate limit of 3 warns, got {warn_count}: {log}"
    );
    assert!(
        !log.contains("FloodCanary555"),
        "flood secret leaked: {log}"
    );

    server_handle.abort();
}
