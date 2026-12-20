//! Lowering a file-size cap keeps the memories of unchanged indexed files.
//!
//! Before this, a file indexed under a big cap lost every memory to a
//! single `file_too_large` marker on the first pass after the cap was
//! lowered, whether it had changed or not. Now an unchanged file keeps its
//! rows (and costs no LLM or embedding call), a changed or new file over
//! the cap is skipped with a marker as before, and the pass logs a count.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::{routing::post, Json, Router};
use fold_core::api::projects::{project_index_health, IndexHealthVerdict};
use fold_core::config::{EmbeddingConfig, EmbeddingProvider, LlmConfig, LlmProvider};
use fold_core::db::{self, DbPool};
use fold_core::models::{MemoryCreate, MemorySource, MemoryType, Project};
use fold_core::services::{
    EmbeddingService, FoldStorageService, IndexerService, LlmService, MemoryService, QdrantService,
};
use fold_qdrant::QdrantConfig;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use tempfile::TempDir;

struct Harness {
    db: DbPool,
    memory: MemoryService,
    llm: Arc<LlmService>,
    indexer: IndexerService,
    llm_calls: Arc<AtomicUsize>,
    embed_calls: Arc<AtomicUsize>,
    _servers: Vec<tokio::task::JoinHandle<()>>,
}

async fn setup_harness() -> Harness {
    let db = db::init_pool(":memory:").await.unwrap();
    db::initialize_schema(&db).await.unwrap();

    let llm_calls = Arc::new(AtomicUsize::new(0));
    let llm_counter = Arc::clone(&llm_calls);
    let llm_app = Router::new().route(
        "/chat/completions",
        post(move |Json(body): Json<Value>| {
            let calls = Arc::clone(&llm_counter);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let prompt = body["messages"][0]["content"].as_str().unwrap_or("");
                let n = prompt.matches("### Section ").count();
                let content = if n > 0 && prompt.contains("\"sections\"") {
                    let sections: Vec<Value> = (1..=n)
                        .map(|id| json!({"id": id, "title": format!("Section {id}"), "summary": format!("Summary for section {id}.")}))
                        .collect();
                    json!({
                        "sections": sections,
                        "file": {
                            "title": "File title",
                            "summary": "Overall file summary.",
                            "keywords": ["cap"],
                            "tags": ["rust"],
                            "created_date": null
                        }
                    })
                    .to_string()
                } else {
                    json!({
                        "keywords": ["agent"],
                        "context": "Agent memory context.",
                        "tags": ["decision"],
                        "links": []
                    })
                    .to_string()
                };
                Json(json!({"choices": [{"message": {"content": content}}]}))
            }
        }),
    );
    let llm_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let llm_addr = llm_listener.local_addr().unwrap();
    let llm_srv = tokio::spawn(async move {
        let _ = axum::serve(llm_listener, llm_app).await;
    });

    let embed_calls = Arc::new(AtomicUsize::new(0));
    let embed_counter = Arc::clone(&embed_calls);
    let embed_app = Router::new().route(
        "/embeddings",
        post(move || {
            let calls = Arc::clone(&embed_counter);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Json(json!({"data": [{"embedding": vec![0.1_f32; 768], "index": 0}]}))
            }
        }),
    );
    let embed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let embed_addr = embed_listener.local_addr().unwrap();
    let embed_srv = tokio::spawn(async move {
        let _ = axum::serve(embed_listener, embed_app).await;
    });

    let llm = Arc::new(LlmService::from_config(&LlmConfig {
        providers: vec![LlmProvider {
            name: "mock".to_string(),
            provider_type: Some("openai_compat".to_string()),
            base_url: format!("http://{llm_addr}"),
            model: "mock".to_string(),
            api_key: "test".to_string(),
            priority: 1,
            extra_headers: None,
        }],
    }));
    let embeddings = Arc::new(
        EmbeddingService::from_config(&EmbeddingConfig {
            providers: vec![EmbeddingProvider {
                name: "openai".to_string(),
                base_url: format!("http://{embed_addr}"),
                model: "text-embedding-3-small".to_string(),
                api_key: "test".to_string(),
                priority: 1,
                search_priority: Some(1),
            }],
            dimension: 768,
        })
        .unwrap(),
    );
    let qdrant = Arc::new(
        QdrantService::new_stub_store(&QdrantConfig::new("http://127.0.0.1:1", "t_")).unwrap(),
    );
    let memory = MemoryService::new(
        db.clone(),
        qdrant,
        embeddings,
        llm.clone(),
        Arc::new(FoldStorageService::new()),
    );
    let indexer = IndexerService::new(memory.clone(), llm.clone()).with_job_logging(db.clone());

    Harness {
        db,
        memory,
        llm,
        indexer,
        llm_calls,
        embed_calls,
        _servers: vec![llm_srv, embed_srv],
    }
}

impl Harness {
    /// A second indexer over the same database: what a server restart
    /// sees, with no in-memory hash cache.
    fn restarted_indexer(&self) -> IndexerService {
        IndexerService::new(self.memory.clone(), self.llm.clone()).with_job_logging(self.db.clone())
    }

    fn reset_calls(&self) {
        self.llm_calls.store(0, Ordering::SeqCst);
        self.embed_calls.store(0, Ordering::SeqCst);
    }

    fn calls(&self) -> (usize, usize) {
        (
            self.llm_calls.load(Ordering::SeqCst),
            self.embed_calls.load(Ordering::SeqCst),
        )
    }
}

async fn add_project(db: &DbPool, id: &str, root: &Path) -> Project {
    let root_str = root.to_string_lossy().to_string();
    sqlx::query(
        "INSERT INTO projects (id, slug, name, provider, root_path) VALUES (?, ?, ?, 'local', ?)",
    )
    .bind(id)
    .bind(id)
    .bind(id)
    .bind(&root_str)
    .execute(db)
    .await
    .unwrap();
    let mut p = Project::new(id.to_string());
    p.id = id.to_string();
    p.slug = id.to_string();
    p.root_path = Some(root_str);
    p
}

async fn set_cap(db: &DbPool, project: &mut Project, cap: Option<i64>) {
    sqlx::query("UPDATE projects SET max_file_bytes = ? WHERE id = ?")
        .bind(cap)
        .bind(&project.id)
        .execute(db)
        .await
        .unwrap();
    project.max_file_bytes = cap;
}

async fn add_job(db: &DbPool, job_id: &str, project_id: &str) {
    sqlx::query(
        "INSERT INTO jobs (id, type, status, project_id) VALUES (?, 'index_project', 'running', ?)",
    )
    .bind(job_id)
    .bind(project_id)
    .execute(db)
    .await
    .unwrap();
}

async fn job_logs(db: &DbPool, job_id: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT message FROM job_logs WHERE job_id = ?")
        .bind(job_id)
        .fetch_all(db)
        .await
        .unwrap()
}

/// Every row the index holds for one file, in a form that shows any
/// change: id, content, updated_at and the metadata without the
/// over-cap stamp.
async fn file_rows(
    db: &DbPool,
    project_id: &str,
    path: &str,
) -> Vec<(String, String, String, String)> {
    sqlx::query_as(
        "SELECT id, COALESCE(content, ''), updated_at, \
                COALESCE(json_remove(metadata, '$.over_cap_checked'), '') \
         FROM memories WHERE project_id = ? AND file_path = ? ORDER BY id",
    )
    .bind(project_id)
    .bind(path)
    .fetch_all(db)
    .await
    .unwrap()
}

async fn marker_count(db: &DbPool, project_id: &str, path: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM memories WHERE project_id = ? AND file_path = ? \
           AND json_extract(metadata, '$.file_too_large') = 1",
    )
    .bind(project_id)
    .bind(path)
    .fetch_one(db)
    .await
    .unwrap()
}

/// A Rust file several chunks long, well over the small cap used below.
fn big_rust() -> String {
    let mut out = String::from("pub fn alpha(mut a: i64) -> i64 {\n");
    for i in 0..270 {
        out.push_str(&format!("    a = a.wrapping_add({i});\n"));
    }
    out.push_str("    a\n}\n\npub fn beta(mut b: i64) -> i64 {\n");
    for i in 0..270 {
        out.push_str(&format!("    b = b.wrapping_sub({i});\n"));
    }
    out.push_str("    b\n}\n");
    out
}

fn small_rust() -> String {
    "pub fn helper(x: u64) -> u64 {\n    let y = x.wrapping_mul(31);\n    y ^ 0x55aa\n}\n"
        .to_string()
}

const SMALL_CAP: i64 = 2_000;

#[tokio::test]
async fn unchanged_files_over_a_lowered_cap_keep_every_memory() {
    let h = setup_harness().await;
    let dir = TempDir::new().unwrap();
    let big = big_rust();
    assert!(big.len() as i64 > SMALL_CAP);
    assert!((small_rust().len() as i64) < SMALL_CAP);
    std::fs::write(dir.path().join("big.rs"), &big).unwrap();
    std::fs::write(dir.path().join("small.rs"), small_rust()).unwrap();
    let mut project = add_project(&h.db, "cap", dir.path()).await;

    // Indexed under the default (big) cap.
    add_job(&h.db, "job-1", "cap").await;
    h.indexer
        .index_project(&project, None, None, None, false, "job-1", None)
        .await
        .unwrap();
    let before = file_rows(&h.db, "cap", "big.rs").await;
    assert!(
        before.len() > 1,
        "big.rs indexed as a summary and its chunks"
    );
    assert_eq!(marker_count(&h.db, "cap", "big.rs").await, 0);

    // Cap lowered below big.rs: its memories stay, nothing is spent.
    set_cap(&h.db, &mut project, Some(SMALL_CAP)).await;
    h.reset_calls();
    add_job(&h.db, "job-2", "cap").await;
    h.indexer
        .index_project(&project, None, None, None, false, "job-2", None)
        .await
        .unwrap();
    assert_eq!(file_rows(&h.db, "cap", "big.rs").await, before);
    assert_eq!(marker_count(&h.db, "cap", "big.rs").await, 0);
    assert_eq!(
        h.calls(),
        (0, 0),
        "no LLM or embedding call for a kept file"
    );
    let logs = job_logs(&h.db, "job-2").await;
    assert!(
        logs.iter().any(|l| l.contains("1 files over the size cap")
            && l.contains("1 unchanged since indexing kept their memories")
            && l.contains("0 recorded as skipped")),
        "pass logs the count: {logs:?}"
    );
    assert_eq!(
        db::count_over_cap_kept_files(&h.db, "cap", SMALL_CAP as u64)
            .await
            .unwrap(),
        1
    );
    let listed = db::list_over_cap_kept_files(&h.db, "cap", SMALL_CAP as u64, 10)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].path, "big.rs");
    assert_eq!(listed[0].size_bytes, Some(big.len() as i64));
    assert_eq!(listed[0].max_file_bytes, Some(SMALL_CAP));
    // The stamp is not an unindexed file; project_index_health reports it
    // cleanly as informational over-cap kept without degrading the verdict.
    let unindexed = db::count_unindexed_files_by_reason(&h.db, "cap")
        .await
        .unwrap();
    assert!(unindexed.is_empty(), "{unindexed:?}");
    let health = project_index_health(&h.db, "cap", 0, 10).await.unwrap();
    assert_eq!(health.verdict, IndexHealthVerdict::Healthy);
    assert_eq!(health.files_indexed, 2);
    assert_eq!(health.files_skipped, 0);
    assert_eq!(health.files_failed, 0);
    assert_eq!(health.files_over_cap_kept, 1);
    assert_eq!(health.over_cap_kept_files.len(), 1);
    assert_eq!(health.over_cap_kept_files[0].path, "big.rs");
    assert_eq!(health.over_cap_kept_files[0].size, Some(big.len() as u64));
    assert_eq!(
        health.over_cap_kept_files[0].max_file_bytes,
        Some(SMALL_CAP as u64)
    );
    assert_eq!(health.unindexed_files.total, 0);
    assert!(health.unindexed_by_reason.is_empty());

    // After a restart (no hash cache) the stamp settles it again.
    let restarted = h.restarted_indexer();
    add_job(&h.db, "job-3", "cap").await;
    restarted
        .index_project(&project, None, None, None, false, "job-3", None)
        .await
        .unwrap();
    assert_eq!(file_rows(&h.db, "cap", "big.rs").await, before);
    assert_eq!(h.calls(), (0, 0));

    // Cap raised again: the stamped row is still the indexed one, so the
    // normal change detection skips it (a fresh indexer, so the answer
    // comes from the database, not the cache).
    set_cap(&h.db, &mut project, None).await;
    let restarted = h.restarted_indexer();
    add_job(&h.db, "job-4", "cap").await;
    let result = restarted
        .index_project(&project, None, None, None, false, "job-4", None)
        .await
        .unwrap();
    assert_eq!(result.indexed_files, 0);
    assert_eq!(file_rows(&h.db, "cap", "big.rs").await, before);
    assert_eq!(h.calls(), (0, 0), "a stamped row reads as unchanged");
    // A stamp made under another cap is not counted.
    assert_eq!(
        db::count_over_cap_kept_files(&h.db, "cap", 25 * 1024 * 1024)
            .await
            .unwrap(),
        0
    );
    let raised_health = project_index_health(&h.db, "cap", 0, 10).await.unwrap();
    assert_eq!(raised_health.verdict, IndexHealthVerdict::Healthy);
    assert_eq!(raised_health.files_over_cap_kept, 0);
    assert!(raised_health.over_cap_kept_files.is_empty());
}

#[tokio::test]
async fn a_force_reindex_under_a_lowered_cap_keeps_unchanged_files() {
    let h = setup_harness().await;
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("big.rs"), big_rust()).unwrap();
    let mut project = add_project(&h.db, "cap", dir.path()).await;
    add_job(&h.db, "job-1", "cap").await;
    h.indexer
        .index_project(&project, None, None, None, false, "job-1", None)
        .await
        .unwrap();
    let before = file_rows(&h.db, "cap", "big.rs").await;

    set_cap(&h.db, &mut project, Some(SMALL_CAP)).await;
    add_job(&h.db, "job-2", "cap").await;
    h.indexer
        .index_project(&project, None, None, None, true, "job-2", None)
        .await
        .unwrap();
    assert_eq!(file_rows(&h.db, "cap", "big.rs").await, before);
    assert_eq!(marker_count(&h.db, "cap", "big.rs").await, 0);
}

#[tokio::test]
async fn a_changed_file_over_a_lowered_cap_is_skipped() {
    let h = setup_harness().await;
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("big.rs"), big_rust()).unwrap();
    let mut project = add_project(&h.db, "cap", dir.path()).await;
    add_job(&h.db, "job-1", "cap").await;
    h.indexer
        .index_project(&project, None, None, None, false, "job-1", None)
        .await
        .unwrap();

    set_cap(&h.db, &mut project, Some(SMALL_CAP)).await;
    let mut changed = big_rust();
    changed.push_str("\npub fn gamma() -> i64 { 7 }\n");
    std::fs::write(dir.path().join("big.rs"), &changed).unwrap();
    h.reset_calls();
    add_job(&h.db, "job-2", "cap").await;
    h.indexer
        .index_project(&project, None, None, None, false, "job-2", None)
        .await
        .unwrap();

    let rows = file_rows(&h.db, "cap", "big.rs").await;
    assert_eq!(rows.len(), 1, "a changed file over the cap is one marker");
    assert_eq!(marker_count(&h.db, "cap", "big.rs").await, 1);
    assert_eq!(h.calls(), (0, 0));
    assert_eq!(
        db::count_over_cap_kept_files(&h.db, "cap", SMALL_CAP as u64)
            .await
            .unwrap(),
        0
    );
    let health = project_index_health(&h.db, "cap", 0, 10).await.unwrap();
    assert_eq!(health.verdict, IndexHealthVerdict::Degraded);
    assert_eq!(health.files_over_cap_kept, 0);
    assert_eq!(health.files_skipped, 1);
    assert_eq!(health.unindexed_by_reason.get("file_too_large"), Some(&1));
    let logs = job_logs(&h.db, "job-2").await;
    assert!(
        logs.iter()
            .any(|l| l
                .contains("0 unchanged since indexing kept their memories, 1 recorded as skipped")),
        "{logs:?}"
    );
}

#[tokio::test]
async fn a_changed_file_after_its_stamp_is_skipped() {
    // The stamp vouches only for the size, mtime and cap it was made
    // under: a later edit (new mtime) is read and found changed.
    let h = setup_harness().await;
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("big.rs"), big_rust()).unwrap();
    let mut project = add_project(&h.db, "cap", dir.path()).await;
    add_job(&h.db, "job-1", "cap").await;
    h.indexer
        .index_project(&project, None, None, None, false, "job-1", None)
        .await
        .unwrap();
    set_cap(&h.db, &mut project, Some(SMALL_CAP)).await;
    add_job(&h.db, "job-2", "cap").await;
    h.indexer
        .index_project(&project, None, None, None, false, "job-2", None)
        .await
        .unwrap();
    assert_eq!(marker_count(&h.db, "cap", "big.rs").await, 0);

    // Same length, different bytes, a different mtime.
    let edited = big_rust().replacen("alpha", "omega", 1);
    std::fs::write(dir.path().join("big.rs"), &edited).unwrap();
    let file = std::fs::File::options()
        .write(true)
        .open(dir.path().join("big.rs"))
        .unwrap();
    file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
        .unwrap();
    add_job(&h.db, "job-3", "cap").await;
    h.indexer
        .index_project(&project, None, None, None, false, "job-3", None)
        .await
        .unwrap();
    assert_eq!(marker_count(&h.db, "cap", "big.rs").await, 1);
}

#[tokio::test]
async fn a_new_file_over_the_cap_is_skipped() {
    let h = setup_harness().await;
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("big.rs"), big_rust()).unwrap();
    let mut project = add_project(&h.db, "cap", dir.path()).await;
    set_cap(&h.db, &mut project, Some(SMALL_CAP)).await;
    add_job(&h.db, "job-1", "cap").await;
    h.indexer
        .index_project(&project, None, None, None, false, "job-1", None)
        .await
        .unwrap();
    assert_eq!(file_rows(&h.db, "cap", "big.rs").await.len(), 1);
    assert_eq!(marker_count(&h.db, "cap", "big.rs").await, 1);
    assert_eq!(h.calls(), (0, 0));
}

#[tokio::test]
async fn a_lowered_cap_never_deletes_agent_memories() {
    let h = setup_harness().await;
    let dir = TempDir::new().unwrap();

    // 1. A fold/*.md agent memory larger than SMALL_CAP, keyed by its
    // frontmatter UUID (not path_hash) with source = 'agent'.
    let fold_id = "agent-fold-note-1";
    let fold_rel = format!("fold/a/g/{fold_id}.md");
    let fold_abs = dir.path().join(&fold_rel);
    std::fs::create_dir_all(fold_abs.parent().unwrap()).unwrap();
    let long_body = "Remember this architectural decision. ".repeat(80);
    let fold_md = format!(
        "---\nid: {fold_id}\ntitle: \"Long agent note\"\nauthor: agent\nmemory_type: decision\ncreated_at: 2026-12-20T00:00:00Z\nupdated_at: 2026-12-20T00:00:00Z\n---\n\n{long_body}\n"
    );
    assert!(fold_md.len() as i64 > SMALL_CAP);
    std::fs::write(&fold_abs, &fold_md).unwrap();

    // 2. A normal source file over SMALL_CAP with a separate agent memory
    // referencing the same file_path.
    std::fs::write(dir.path().join("big.rs"), big_rust()).unwrap();
    let mut project = add_project(&h.db, "cap", dir.path()).await;

    add_job(&h.db, "job-1", "cap").await;
    h.indexer
        .index_project(&project, None, None, None, false, "job-1", None)
        .await
        .unwrap();

    // Confirm the fold/*.md agent memory was imported under its UUID.
    let imported: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT id, source FROM memories WHERE project_id = 'cap' AND id = ?",
    )
    .bind(fold_id)
    .fetch_optional(&h.db)
    .await
    .unwrap();
    assert_eq!(
        imported,
        Some((fold_id.to_string(), Some("agent".to_string()))),
        "fold/*.md must be imported as an agent memory"
    );

    // Add a separate agent memory pointing at big.rs.
    let attached_id = "agent-note-on-big-rs";
    h.memory
        .add_for_indexing_job(
            "cap",
            "cap",
            "job-1",
            MemoryCreate {
                id: Some(attached_id.to_string()),
                memory_type: MemoryType::General,
                content: "Important agent note attached to big.rs".to_string(),
                title: Some("Note on big.rs".to_string()),
                file_path: Some("big.rs".to_string()),
                source: Some(MemorySource::Agent),
                metadata: HashMap::new(),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();

    // Lower the cap below both files and edit big.rs so big.rs enters
    // write_skip_marker -> delete_memories_by_file_path_except_index_failed.
    set_cap(&h.db, &mut project, Some(SMALL_CAP)).await;
    let mut changed = big_rust();
    changed.push_str("\npub fn delta() -> i64 { 9 }\n");
    std::fs::write(dir.path().join("big.rs"), &changed).unwrap();

    add_job(&h.db, "job-2", "cap").await;
    h.indexer
        .index_project(&project, None, None, None, false, "job-2", None)
        .await
        .unwrap();

    // The fold/*.md agent memory must survive, with no file_too_large marker.
    let fold_row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT id, source FROM memories WHERE project_id = 'cap' AND id = ?",
    )
    .bind(fold_id)
    .fetch_optional(&h.db)
    .await
    .unwrap();
    assert_eq!(
        fold_row,
        Some((fold_id.to_string(), Some("agent".to_string()))),
        "lowered cap must never delete fold/*.md agent memories"
    );
    assert_eq!(
        marker_count(&h.db, "cap", &fold_rel).await,
        0,
        "fold/*.md must not receive a file_too_large marker"
    );

    // The agent memory attached to big.rs must survive too, even though
    // big.rs's source='file' rows were replaced by a file_too_large marker.
    let attached_row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT id, source FROM memories WHERE project_id = 'cap' AND id = ?",
    )
    .bind(attached_id)
    .fetch_optional(&h.db)
    .await
    .unwrap();
    assert_eq!(
        attached_row,
        Some((attached_id.to_string(), Some("agent".to_string()))),
        "cap skip-marker delete must never delete non-file-source rows"
    );
    assert_eq!(marker_count(&h.db, "cap", "big.rs").await, 1);
}

#[tokio::test]
async fn legacy_skip_marker_with_drifted_content_is_not_treated_as_kept() {
    let h = setup_harness().await;
    let dir = TempDir::new().unwrap();
    let big = big_rust();
    std::fs::write(dir.path().join("big.rs"), &big).unwrap();
    let mut project = add_project(&h.db, "cap", dir.path()).await;

    // Seed a legacy pre-#37 marker whose content drifted from
    // SKIP_MARKER_CONTENT and whose content_hash happens to match big.rs.
    let memory_id = IndexerService::path_hash(&project.slug, "big.rs");
    let file_hash = hex::encode(Sha256::digest(big.as_bytes()));
    let metadata = json!({
        "binary_file": true,
        "content_hash": file_hash,
    })
    .to_string();
    sqlx::query(
        "INSERT INTO memories (id, project_id, type, source, file_path, content, metadata, created_at, updated_at) \
         VALUES (?, 'cap', 'codebase', 'file', 'big.rs', 'legacy drifted placeholder', ?, datetime('now'), datetime('now'))",
    )
    .bind(&memory_id)
    .bind(&metadata)
    .execute(&h.db)
    .await
    .unwrap();

    let state = h
        .memory
        .get_over_cap_state("cap", &memory_id)
        .await
        .unwrap()
        .expect("row exists");
    assert!(
        state.is_marker,
        "legacy marker must be recognised by its reason flag"
    );

    // Lowering the cap must treat it as a marker (skip it), never stamp
    // over_cap_checked or count it as kept.
    set_cap(&h.db, &mut project, Some(SMALL_CAP)).await;
    add_job(&h.db, "job-1", "cap").await;
    h.indexer
        .index_project(&project, None, None, None, false, "job-1", None)
        .await
        .unwrap();

    assert_eq!(marker_count(&h.db, "cap", "big.rs").await, 1);
    let health = project_index_health(&h.db, "cap", 0, 10).await.unwrap();
    assert_eq!(health.files_over_cap_kept, 0);
    assert_eq!(health.files_skipped, 1);
    assert_eq!(health.verdict, IndexHealthVerdict::Degraded);
}
