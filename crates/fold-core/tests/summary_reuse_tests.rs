//! Integration tests for cross-project file summary reuse.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::{routing::post, Json, Router};
use fold_core::config::{EmbeddingConfig, EmbeddingProvider, LlmConfig, LlmProvider};
use fold_core::db::{self, DbPool};
use fold_core::models::{MemoryUpdate, Project};
use fold_core::Error;
use fold_core::services::{
    ChunkerService, EmbeddingService, FoldStorageService, IndexerService, LinkerService,
    LlmService, MemoryService, QdrantService,
};
use fold_qdrant::QdrantConfig;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn sha256_hex(s: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(s.as_bytes());
    hex::encode(hasher.finalize())
}

struct Harness {
    db: DbPool,
    qdrant: Arc<QdrantService>,
    embeddings: Arc<EmbeddingService>,
    memory: MemoryService,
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
                            "title": "Reused file title",
                            "summary": "Overall file summary from LLM.",
                            "keywords": ["reuse", "pipeline"],
                            "tags": ["rust"],
                            "created_date": null
                        }
                    })
                    .to_string()
                } else {
                    json!({"links": []}).to_string()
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
    let qdrant =
        Arc::new(QdrantService::new_stub_store(&QdrantConfig::new("http://127.0.0.1:1", "t_")).unwrap());
    let memory = MemoryService::new(
        db.clone(),
        qdrant.clone(),
        embeddings.clone(),
        llm.clone(),
        Arc::new(FoldStorageService::new()),
    );
    let linker = Arc::new(LinkerService::new(
        db.clone(),
        memory.clone(),
        llm.clone(),
        qdrant.clone(),
        embeddings.clone(),
    ));
    let mut indexer = IndexerService::new(memory.clone(), llm).with_job_logging(db.clone());
    indexer.set_linker(linker);

    Harness {
        db,
        qdrant,
        embeddings,
        memory,
        indexer,
        llm_calls,
        embed_calls,
        _servers: vec![llm_srv, embed_srv],
    }
}

async fn add_project(db: &DbPool, id: &str, root: &Path) -> Project {
    let root_str = root.to_string_lossy().to_string();
    sqlx::query("INSERT INTO projects (id, slug, name, provider, root_path) VALUES (?, ?, ?, 'local', ?)")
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

async fn add_job(db: &DbPool, job_id: &str, project_id: &str) {
    sqlx::query("INSERT INTO jobs (id, type, status, project_id) VALUES (?, 'index_project', 'running', ?)")
        .bind(job_id)
        .bind(project_id)
        .execute(db)
        .await
        .unwrap();
}

fn single_chunk_rust() -> String {
    "pub fn helper(x: u64) -> u64 {\n    let y = x.wrapping_mul(31);\n    y ^ 0x55aa\n}\n"
        .to_string()
}

fn multi_chunk_rust() -> String {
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

#[tokio::test]
async fn metadata_content_hash_index_exists_after_migration() {
    let fresh = db::init_pool(":memory:").await.unwrap();
    db::initialize_schema(&fresh).await.unwrap();
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_memories_meta_content_hash'",
    )
    .fetch_one(&fresh)
    .await
    .unwrap();
    assert_eq!(count, 1);

    let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
        "EXPLAIN QUERY PLAN SELECT project_id, file_path FROM memories WHERE json_extract(metadata, '$.content_hash') = 'abc'",
    )
    .fetch_all(&fresh)
    .await
    .unwrap();
    assert!(plan.iter().any(|(_, _, _, d)| d.contains("idx_memories_meta_content_hash")));

    let legacy = db::init_pool(":memory:").await.unwrap();
    sqlx::query("CREATE TABLE projects (id TEXT PRIMARY KEY, slug TEXT UNIQUE NOT NULL, name TEXT NOT NULL, provider TEXT NOT NULL DEFAULT 'local', root_path TEXT NOT NULL)")
        .execute(&legacy)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE memories (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, type TEXT NOT NULL, source TEXT, content TEXT, content_hash TEXT, metadata TEXT)")
        .execute(&legacy)
        .await
        .unwrap();
    db::initialize_schema(&legacy).await.unwrap();
    let migrated: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_memories_meta_content_hash'",
    )
    .fetch_one(&legacy)
    .await
    .unwrap();
    assert_eq!(migrated, 1);
}

#[tokio::test]
async fn reuse_hit_skips_llm_and_is_searchable_under_new_path() {
    let single = single_chunk_rust();
    let multi = multi_chunk_rust();
    assert_eq!(ChunkerService::new().sections(&single, "rust").len(), 1);
    assert!(ChunkerService::new().sections(&multi, "rust").len() > 1);

    let h = setup_harness().await;
    let dir_a = TempDir::new().unwrap();
    std::fs::write(dir_a.path().join("old_engine.rs"), &multi).unwrap();
    std::fs::write(dir_a.path().join("old_helper.rs"), &single).unwrap();
    let proj_a = add_project(&h.db, "proj-a", dir_a.path()).await;
    add_job(&h.db, "job-a", "proj-a").await;
    h.indexer.index_project(&proj_a, None, None, None, false, "job-a", None).await.unwrap();

    // Also strip index_version on Project A to verify any stored version is reusable.
    sqlx::query("UPDATE memories SET metadata = json_remove(metadata, '$.index_version') WHERE project_id = 'proj-a'")
        .execute(&h.db)
        .await
        .unwrap();

    h.llm_calls.store(0, Ordering::SeqCst);
    h.embed_calls.store(0, Ordering::SeqCst);

    let dir_b = TempDir::new().unwrap();
    std::fs::create_dir_all(dir_b.path().join("src")).unwrap();
    std::fs::write(dir_b.path().join("src/engine.rs"), &multi).unwrap();
    std::fs::write(dir_b.path().join("src/helper.rs"), &single).unwrap();
    let proj_b = add_project(&h.db, "proj-b", dir_b.path()).await;
    add_job(&h.db, "job-b", "proj-b").await;

    let res = h.indexer.index_project(&proj_b, None, None, None, false, "job-b", None).await.unwrap();
    assert_eq!(res.summary_reuse_hits, 2);
    assert_eq!(res.summary_reuse_misses, 0);
    assert_eq!(h.llm_calls.load(Ordering::SeqCst), 0, "hit must make zero LLM calls");
    assert!(h.embed_calls.load(Ordering::SeqCst) > 0, "hit must still embed for new project");

    let logs: Vec<String> = sqlx::query_scalar("SELECT message FROM job_logs WHERE job_id = 'job-b'")
        .fetch_all(&h.db)
        .await
        .unwrap();
    assert!(logs.iter().any(|m| m.contains("Summary reuse totals: reuse_hits=2 reuse_misses=0")));

    let hits = h.memory.search("proj-b", "proj-b", "file summary", 20).await.unwrap();
    let paths: HashSet<&str> = hits.iter().filter_map(|r| r.memory.file_path.as_deref()).collect();
    assert!(paths.contains("src/engine.rs") && paths.contains("src/helper.rs"));

    let sentinel = h
        .memory
        .get("proj-b", &IndexerService::path_hash("proj-b", "src/engine.rs"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sentinel.title.as_deref(), Some("Reused file title"));
    assert_eq!(sentinel.content.as_deref(), Some("Overall file summary from LLM."));
    assert_eq!(sentinel.keywords_vec(), vec!["reuse", "pipeline"]);
    assert_eq!(sentinel.tags_vec(), vec!["rust"]);
    assert!(sentinel.context.as_deref().unwrap_or("").contains("src/engine.rs"));
}

#[tokio::test]
async fn reuse_miss_and_language_mismatch_call_llm() {
    let h = setup_harness().await;
    let body = single_chunk_rust();

    let dir_a = TempDir::new().unwrap();
    std::fs::write(dir_a.path().join("orig.rs"), &body).unwrap();
    let proj_a = add_project(&h.db, "proj-a", dir_a.path()).await;
    add_job(&h.db, "job-a", "proj-a").await;
    h.indexer.index_project(&proj_a, None, None, None, false, "job-a", None).await.unwrap();

    h.llm_calls.store(0, Ordering::SeqCst);

    let dir_b = TempDir::new().unwrap();
    std::fs::write(dir_b.path().join("novel.rs"), "pub fn fresh(n: i32) -> i32 {\n    let m = n + 1;\n    m * 2\n}\n").unwrap();
    std::fs::write(dir_b.path().join("same_bytes.py"), &body).unwrap();
    let proj_b = add_project(&h.db, "proj-b", dir_b.path()).await;
    add_job(&h.db, "job-b", "proj-b").await;

    let res = h.indexer.index_project(&proj_b, None, None, None, false, "job-b", None).await.unwrap();
    assert_eq!(res.summary_reuse_hits, 0);
    assert_eq!(res.summary_reuse_misses, 2);
    assert!(h.llm_calls.load(Ordering::SeqCst) >= 2);
}

/// The pieces of one long line all say "line 1", so a copy that did not record
/// what each piece held may have been cut elsewhere, and its summaries would
/// land on other text.
#[tokio::test]
async fn pieces_of_one_long_line_are_reused_only_when_their_text_is_known() {
    let h = setup_harness().await;
    let line: String = (0..2_200).map(|i| format!("<td>{i:08}</td> ")).collect();
    let pieces = ChunkerService::new().sections(&line, "html");
    assert!(pieces.len() > 1 && pieces.iter().all(|p| (p.start_line, p.end_line) == (1, 1)));

    let index = |id: &'static str| {
        let (h, line) = (&h, &line);
        async move {
            let dir = TempDir::new().unwrap();
            std::fs::write(dir.path().join(format!("{id}.html")), line).unwrap();
            let project = add_project(&h.db, id, dir.path()).await;
            let job = format!("job-{id}");
            add_job(&h.db, &job, id).await;
            let result = h
                .indexer
                .index_project(&project, None, None, None, false, &job, None)
                .await
                .unwrap();
            (result.summary_reuse_hits, result.summary_reuse_misses)
        }
    };
    assert_eq!(index("first").await, (0, 1));
    assert_eq!(index("copy").await, (1, 0), "same pieces, same summaries");

    sqlx::query("UPDATE memories SET metadata = json_remove(metadata, '$.section_hash')")
        .execute(&h.db)
        .await
        .unwrap();
    assert_eq!(index("later").await, (0, 1));
}

#[tokio::test]
async fn deleting_source_project_leaves_reused_copy_intact() {
    let h = setup_harness().await;
    let multi = multi_chunk_rust();

    let dir_a = TempDir::new().unwrap();
    std::fs::write(dir_a.path().join("a.rs"), &multi).unwrap();
    let proj_a = add_project(&h.db, "proj-a", dir_a.path()).await;
    add_job(&h.db, "job-a", "proj-a").await;
    h.indexer.index_project(&proj_a, None, None, None, false, "job-a", None).await.unwrap();

    h.llm_calls.store(0, Ordering::SeqCst);

    let dir_b = TempDir::new().unwrap();
    std::fs::write(dir_b.path().join("b.rs"), &multi).unwrap();
    let proj_b = add_project(&h.db, "proj-b", dir_b.path()).await;
    add_job(&h.db, "job-b", "proj-b").await;
    let res = h.indexer.index_project(&proj_b, None, None, None, false, "job-b", None).await.unwrap();
    assert_eq!(res.summary_reuse_hits, 1);
    assert_eq!(h.llm_calls.load(Ordering::SeqCst), 0);

    h.memory.delete_all_for_project("proj-a", "proj-a").await.unwrap();
    sqlx::query("DELETE FROM projects WHERE id = 'proj-a'").execute(&h.db).await.unwrap();

    let hits = h.memory.search("proj-b", "proj-b", "summary", 10).await.unwrap();
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|r| r.memory.file_path.as_deref() == Some("b.rs")));
}

#[tokio::test]
async fn reuse_hit_succeeds_without_waiting_when_llm_is_unavailable() {
    let h = setup_harness().await;
    let multi = multi_chunk_rust();

    let dir_a = TempDir::new().unwrap();
    std::fs::write(dir_a.path().join("orig.rs"), &multi).unwrap();
    let proj_a = add_project(&h.db, "proj-a", dir_a.path()).await;
    add_job(&h.db, "job-a", "proj-a").await;
    h.indexer.index_project(&proj_a, None, None, None, false, "job-a", None).await.unwrap();

    // Indexer with an unavailable LLM (no configured providers: is_available() == false).
    // Without the gate skip, this would block 300s and return Error::Llm.
    let dead_llm = Arc::new(LlmService::from_config(&LlmConfig { providers: vec![] }));
    assert!(!dead_llm.is_available().await);
    let mem_b = MemoryService::new(
        h.db.clone(),
        h.qdrant.clone(),
        h.embeddings.clone(),
        dead_llm.clone(),
        Arc::new(FoldStorageService::new()),
    );
    let linker_b = Arc::new(LinkerService::new(
        h.db.clone(),
        mem_b.clone(),
        dead_llm.clone(),
        h.qdrant.clone(),
        h.embeddings.clone(),
    ));
    let mut indexer_b = IndexerService::new(mem_b.clone(), dead_llm).with_job_logging(h.db.clone());
    indexer_b.set_linker(linker_b);

    let dir_b = TempDir::new().unwrap();
    std::fs::write(dir_b.path().join("copied.rs"), &multi).unwrap();
    let proj_b = add_project(&h.db, "proj-b", dir_b.path()).await;
    add_job(&h.db, "job-b", "proj-b").await;

    let started = std::time::Instant::now();
    let res = indexer_b
        .index_project(&proj_b, None, None, None, false, "job-b", None)
        .await
        .expect("reuse hit must succeed even when LLM is unavailable");

    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "reuse hit must not enter the LLM availability wait loop (took {:?})",
        started.elapsed()
    );
    assert_eq!(res.summary_reuse_hits, 1);
    assert_eq!(res.summary_reuse_misses, 0);
    assert_eq!(res.errors, 0);

    let hits = mem_b.search("proj-b", "proj-b", "summary", 10).await.unwrap();
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|r| r.memory.file_path.as_deref() == Some("copied.rs")));
}

#[tokio::test]
async fn edited_source_is_rejected_and_not_reused() {
    let h = setup_harness().await;
    let multi = multi_chunk_rust();

    let dir_a = TempDir::new().unwrap();
    std::fs::write(dir_a.path().join("orig.rs"), &multi).unwrap();
    let proj_a = add_project(&h.db, "proj-a", dir_a.path()).await;
    add_job(&h.db, "job-a", "proj-a").await;
    h.indexer
        .index_project(&proj_a, None, None, None, false, "job-a", None)
        .await
        .unwrap();

    // Updating a file-source memory on a local project must be refused (matches MCP).
    let sentinel_id = IndexerService::path_hash("proj-a", "orig.rs");
    let update_err = h
        .memory
        .update(
            "proj-a",
            "proj-a",
            &sentinel_id,
            MemoryUpdate {
                content: Some("poisoned summary text".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect_err("updating a file-source memory must be rejected");
    assert!(
        matches!(update_err, Error::Validation(_)),
        "expected Error::Validation, got {update_err:?}"
    );

    // Simulate a pre-fix historical edit where content was mutated without updating content_hash.
    sqlx::query("UPDATE memories SET content = 'poisoned summary text', updated_at = datetime('now', '+1 minute') WHERE id = ?")
        .bind(&sentinel_id)
        .execute(&h.db)
        .await
        .unwrap();

    h.llm_calls.store(0, Ordering::SeqCst);

    let dir_b = TempDir::new().unwrap();
    std::fs::write(dir_b.path().join("copy.rs"), &multi).unwrap();
    let proj_b = add_project(&h.db, "proj-b", dir_b.path()).await;
    add_job(&h.db, "job-b", "proj-b").await;
    let res = h
        .indexer
        .index_project(&proj_b, None, None, None, false, "job-b", None)
        .await
        .unwrap();

    assert_eq!(res.summary_reuse_hits, 0);
    assert_eq!(res.summary_reuse_misses, 1);
    assert!(h.llm_calls.load(Ordering::SeqCst) >= 1);

    let b_sentinel = h
        .memory
        .get("proj-b", &IndexerService::path_hash("proj-b", "copy.rs"))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(
        b_sentinel.content.as_deref(),
        Some("poisoned summary text"),
        "tampered summary must never be reused"
    );
}

#[tokio::test]
async fn partial_mismatched_range_failed_and_raw_sources_miss() {
    let h = setup_harness().await;
    let multi = multi_chunk_rust();
    let single = single_chunk_rust();

    // 1. Partial source (chunk 1 deleted) -> miss
    let dir_a = TempDir::new().unwrap();
    std::fs::write(dir_a.path().join("a.rs"), &multi).unwrap();
    let proj_a = add_project(&h.db, "proj-a", dir_a.path()).await;
    add_job(&h.db, "job-a", "proj-a").await;
    h.indexer.index_project(&proj_a, None, None, None, false, "job-a", None).await.unwrap();
    sqlx::query("DELETE FROM memories WHERE project_id = 'proj-a' AND json_extract(metadata, '$.chunk_index') = 1")
        .execute(&h.db)
        .await
        .unwrap();

    h.llm_calls.store(0, Ordering::SeqCst);
    let dir_b = TempDir::new().unwrap();
    std::fs::write(dir_b.path().join("b.rs"), &multi).unwrap();
    let proj_b = add_project(&h.db, "proj-b", dir_b.path()).await;
    add_job(&h.db, "job-b", "proj-b").await;
    let res_b = h.indexer.index_project(&proj_b, None, None, None, false, "job-b", None).await.unwrap();
    assert_eq!(res_b.summary_reuse_hits, 0);
    assert_eq!(res_b.summary_reuse_misses, 1);
    assert!(h.llm_calls.load(Ordering::SeqCst) >= 1);

    // 2. Chunk line-range mismatch -> miss (alter proj-b's chunk 0 line_end, remove proj-a)
    h.memory.delete_all_for_project("proj-a", "proj-a").await.unwrap();
    sqlx::query("UPDATE memories SET line_end = line_end + 5 WHERE project_id = 'proj-b' AND json_extract(metadata, '$.chunk_index') = 0")
        .execute(&h.db)
        .await
        .unwrap();
    h.llm_calls.store(0, Ordering::SeqCst);
    let dir_c = TempDir::new().unwrap();
    std::fs::write(dir_c.path().join("c.rs"), &multi).unwrap();
    let proj_c = add_project(&h.db, "proj-c", dir_c.path()).await;
    add_job(&h.db, "job-c", "proj-c").await;
    let res_c = h.indexer.index_project(&proj_c, None, None, None, false, "job-c", None).await.unwrap();
    assert_eq!(res_c.summary_reuse_hits, 0);
    assert_eq!(res_c.summary_reuse_misses, 1);

    // 3. index_failed marker and raw_content rows -> both miss
    let single_hash = sha256_hex(&single);
    for (proj_id, flag) in [("proj-failed", "index_failed"), ("proj-raw", "raw_content")] {
        let dir_src = TempDir::new().unwrap();
        let _ = add_project(&h.db, proj_id, dir_src.path()).await;
        let meta = json!({"content_hash": single_hash, "chunk_index": 0, flag: true}).to_string();
        sqlx::query(
            "INSERT INTO memories (id, project_id, type, source, title, content, content_hash, file_path, language, line_start, line_end, metadata)
             VALUES (?, ?, 'codebase', 'file', 't', 'some text', ?, 'f.rs', 'rust', 1, 4, ?)",
        )
        .bind(format!("id-{proj_id}"))
        .bind(proj_id)
        .bind(sha256_hex("some text"))
        .bind(&meta)
        .execute(&h.db)
        .await
        .unwrap();
    }

    h.llm_calls.store(0, Ordering::SeqCst);
    let dir_d = TempDir::new().unwrap();
    std::fs::write(dir_d.path().join("d.rs"), &single).unwrap();
    let proj_d = add_project(&h.db, "proj-d", dir_d.path()).await;
    add_job(&h.db, "job-d", "proj-d").await;
    let res_d = h.indexer.index_project(&proj_d, None, None, None, false, "job-d", None).await.unwrap();
    assert_eq!(res_d.summary_reuse_hits, 0);
    assert_eq!(res_d.summary_reuse_misses, 1);
    assert!(h.llm_calls.load(Ordering::SeqCst) >= 1);
}
