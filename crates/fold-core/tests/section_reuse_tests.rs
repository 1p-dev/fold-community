//! Integration tests for keeping the summaries of a changed file's unchanged
//! sections: what an edit sends to the LLM, and what the file's rows hold
//! afterwards.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::{routing::post, Json, Router};
use fold_core::config::{EmbeddingConfig, EmbeddingProvider, LlmConfig, LlmProvider};
use fold_core::db::{self, DbPool};
use fold_core::models::Project;
use fold_core::services::{
    ChunkerService, EmbeddingService, FoldStorageService, IndexResult, IndexerService, LlmService,
    MemoryService, QdrantService,
};
use fold_core::Error;
use fold_qdrant::QdrantConfig;
use serde_json::{json, Value};
use tempfile::TempDir;

const PROJECT: &str = "sections";
const GUIDE: &str = "guide.md";

/// What the stub LLM was asked, by kind of call.
#[derive(Default)]
struct Asked {
    /// Prompts that carried section text: single, batched or whole-file.
    sections: Vec<String>,
    /// File summaries written from the section summaries.
    files: Vec<String>,
}

struct Harness {
    db: DbPool,
    memory: MemoryService,
    indexer: IndexerService,
    /// An indexer on the same store whose LLM has no provider at all.
    indexer_without_llm: IndexerService,
    project: Project,
    root: TempDir,
    asked: Arc<Mutex<Asked>>,
    /// While set, file summaries come back empty, which fails the file.
    empty_file_summaries: Arc<AtomicBool>,
    jobs: AtomicUsize,
    _servers: Vec<tokio::task::JoinHandle<()>>,
}

/// A summary that names the first topic in the text, and the call that made it,
/// so a kept summary and a fresh one of the same text differ.
fn summary_of(text: &str, call: usize) -> Value {
    let topic = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .find(|word| word.starts_with("topic-"))
        .unwrap_or("no topic");
    json!({"title": format!("Title {topic}"), "summary": format!("About {topic}, call {call}.")})
}

fn answer(prompt: &str, call: usize, empty_file_summary: bool) -> String {
    let file = json!({
        "title": "The guide",
        "summary": if empty_file_summary { String::new() } else { format!("The whole guide, call {call}.") },
        "keywords": ["guide"],
        "tags": ["docs"],
        "created_date": null
    });
    let numbered = || -> Vec<Value> {
        prompt
            .split("### Section ")
            .skip(1)
            .enumerate()
            .map(|(i, text)| {
                let mut section = summary_of(text, call);
                section["id"] = json!(i + 1);
                section
            })
            .collect()
    };
    if prompt.starts_with("Summarise this section of a larger file") {
        summary_of(prompt, call).to_string()
    } else if prompt.contains("then the file as a whole") {
        json!({"sections": numbered(), "file": file}).to_string()
    } else if prompt.starts_with("Summarise each numbered section") {
        Value::Array(numbered()).to_string()
    } else if prompt.starts_with("Summarise this document based on its section outlines") {
        file.to_string()
    } else {
        json!({"links": []}).to_string()
    }
}

async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (url, server)
}

async fn setup() -> Harness {
    let db = db::init_pool(":memory:").await.unwrap();
    db::initialize_schema(&db).await.unwrap();

    let asked = Arc::new(Mutex::new(Asked::default()));
    let empty_file_summaries = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let (llm_url, llm_server) = {
        let asked = Arc::clone(&asked);
        let empty = Arc::clone(&empty_file_summaries);
        serve(Router::new().route(
            "/chat/completions",
            post(move |Json(body): Json<Value>| {
                let asked = Arc::clone(&asked);
                let call = calls.fetch_add(1, Ordering::SeqCst);
                let empty = empty.load(Ordering::SeqCst);
                async move {
                    let prompt = body["messages"][0]["content"].as_str().unwrap_or("");
                    let content = answer(prompt, call, empty);
                    let mut asked = asked.lock().unwrap();
                    if prompt.starts_with("Summarise this document") {
                        asked.files.push(prompt.to_string());
                    } else if prompt.starts_with("Summarise") {
                        asked.sections.push(prompt.to_string());
                    }
                    Json(json!({"choices": [{"message": {"content": content}}]}))
                }
            }),
        ))
        .await
    };
    let (embed_url, embed_server) = serve(Router::new().route(
        "/embeddings",
        post(|| async { Json(json!({"data": [{"embedding": vec![0.1_f32; 768], "index": 0}]})) }),
    ))
    .await;

    let embeddings = Arc::new(
        EmbeddingService::from_config(&EmbeddingConfig {
            providers: vec![EmbeddingProvider {
                name: "openai".to_string(),
                base_url: embed_url,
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
    let services = |providers: Vec<LlmProvider>| {
        let llm = Arc::new(LlmService::from_config(&LlmConfig { providers }));
        let memory = MemoryService::new(
            db.clone(),
            qdrant.clone(),
            embeddings.clone(),
            llm.clone(),
            Arc::new(FoldStorageService::new()),
        );
        let indexer = IndexerService::new(memory.clone(), llm).with_job_logging(db.clone());
        (memory, indexer)
    };
    let (memory, indexer) = services(vec![LlmProvider {
        name: "mock".to_string(),
        provider_type: Some("openai_compat".to_string()),
        base_url: llm_url,
        model: "mock".to_string(),
        api_key: "test".to_string(),
        priority: 1,
        extra_headers: None,
    }]);
    let (_, indexer_without_llm) = services(Vec::new());

    let root = TempDir::new().unwrap();
    let root_path = root.path().to_string_lossy().to_string();
    sqlx::query(
        "INSERT INTO projects (id, slug, name, provider, root_path) VALUES (?, ?, ?, 'local', ?)",
    )
    .bind(PROJECT)
    .bind(PROJECT)
    .bind(PROJECT)
    .bind(&root_path)
    .execute(&db)
    .await
    .unwrap();
    let mut project = Project::new(PROJECT.to_string());
    project.id = PROJECT.to_string();
    project.slug = PROJECT.to_string();
    project.root_path = Some(root_path);

    Harness {
        db,
        memory,
        indexer,
        indexer_without_llm,
        project,
        root,
        asked,
        empty_file_summaries,
        jobs: AtomicUsize::new(0),
        _servers: vec![llm_server, embed_server],
    }
}

/// One stored section row.
#[derive(Debug, Clone, PartialEq)]
struct Row {
    summary: String,
    lines: (i64, i64),
}

impl Harness {
    fn write(&self, text: &str) {
        std::fs::write(self.root.path().join(GUIDE), text).unwrap();
    }

    /// Run a pass with a fresh job and what it asked the LLM.
    async fn pass_with(
        &self,
        indexer: &IndexerService,
        force: bool,
    ) -> (fold_core::Result<IndexResult>, Asked, String) {
        let job = format!("job-{}", self.jobs.fetch_add(1, Ordering::SeqCst));
        sqlx::query(
            "INSERT INTO jobs (id, type, status, project_id) VALUES (?, 'reindex_repo', 'running', ?)",
        )
        .bind(&job)
        .bind(PROJECT)
        .execute(&self.db)
        .await
        .unwrap();
        *self.asked.lock().unwrap() = Asked::default();
        let result = indexer
            .index_project(&self.project, None, None, None, force, &job, None)
            .await;
        let asked = std::mem::take(&mut *self.asked.lock().unwrap());
        let log: Vec<String> = sqlx::query_scalar("SELECT message FROM job_logs WHERE job_id = ?")
            .bind(&job)
            .fetch_all(&self.db)
            .await
            .unwrap();
        (result, asked, log.join("\n"))
    }

    /// Write the file, index it, and return what was asked and the job's log.
    async fn index(&self, text: &str) -> (Asked, String) {
        self.write(text);
        let (result, asked, log) = self.pass_with(&self.indexer, false).await;
        let result = result.unwrap();
        assert_eq!((result.errors, result.indexed_files), (0, 1), "{result:?}");
        (asked, log)
    }

    /// The stored sections by the hash of the text each was made from.
    async fn rows(&self) -> HashMap<String, Row> {
        let rows: Vec<(Option<String>, String, i64, i64)> = sqlx::query_as(
            "SELECT json_extract(metadata, '$.section_hash'), content, line_start, line_end
             FROM memories WHERE project_id = ? AND file_path = ?
               AND json_extract(metadata, '$.chunk_index') IS NOT NULL",
        )
        .bind(PROJECT)
        .bind(GUIDE)
        .fetch_all(&self.db)
        .await
        .unwrap();
        rows.into_iter()
            .map(|(hash, summary, from, to)| {
                let lines = (from, to);
                (
                    hash.expect("every section has a hash"),
                    Row { summary, lines },
                )
            })
            .collect()
    }

    async fn execute(&self, sql: &str) -> u64 {
        sqlx::query(sql)
            .execute(&self.db)
            .await
            .unwrap()
            .rows_affected()
    }
}

/// One topic of the guide: big enough that the chunker gives it a section of
/// its own, and small enough to stay one.
fn section(topic: usize) -> String {
    let mut out = format!("## Section on topic-{topic}\n\n");
    for line in 0..34 {
        out.push_str(&format!(
            "Line {line} of topic-{topic} explains one more detail about how this part works.\n"
        ));
    }
    out.push('\n');
    out
}

fn guide(topics: impl IntoIterator<Item = usize>) -> String {
    topics.into_iter().map(section).collect()
}

fn chunks(text: &str) -> Vec<String> {
    ChunkerService::new()
        .sections(text, "markdown")
        .into_iter()
        .map(|chunk| chunk.content)
        .collect()
}

/// Every chunk of `new` that `old` does not hold was sent, once, and no other.
fn assert_only_new_text_was_sent(old: &str, new: &str, asked: &Asked) -> usize {
    let before: HashSet<String> = chunks(old).into_iter().collect();
    let mut sent = 0;
    for chunk in chunks(new) {
        let times: usize = asked
            .sections
            .iter()
            .map(|prompt| prompt.matches(chunk.as_str()).count())
            .sum();
        let expected = usize::from(!before.contains(&chunk));
        assert_eq!(times, expected, "sent {times} times: {}", &chunk[..60]);
        sent += times;
    }
    sent
}

#[tokio::test]
async fn a_small_edit_summarises_its_section_and_the_file_only() {
    let h = setup().await;
    let old = guide(0..12);
    let total = chunks(&old).len();
    assert!(
        total >= 10,
        "the guide must be a many-section file: {total}"
    );

    let (first, log) = h.index(&old).await;
    assert_eq!(assert_only_new_text_was_sent("", &old, &first), total);
    assert!(
        log.contains(&format!(
            "Section summary totals: kept=0 summarised={total}"
        )),
        "{log}"
    );
    let before = h.rows().await;
    assert_eq!(before.len(), total);

    let new = old.replace(
        "Line 30 of topic-5 explains",
        "Line 30 of topic-5 now explains",
    );
    let (asked, log) = h.index(&new).await;
    assert_eq!(assert_only_new_text_was_sent(&old, &new, &asked), 1);
    assert_eq!(asked.sections.len(), 1, "one call for the one section");
    assert_eq!(asked.files.len(), 1, "and one for the file");
    assert!(
        log.contains(&format!(
            "Section summary totals: kept={} summarised=1",
            total - 1
        )),
        "{log}"
    );

    // Every unchanged section reads exactly as before; the edited one is new.
    let after = h.rows().await;
    assert_eq!(after.len(), total);
    let kept = before
        .iter()
        .filter(|(hash, row)| after.get(*hash) == Some(*row))
        .count();
    assert_eq!(kept, total - 1);

    // The file summary was written from the kept summaries and the new one.
    for row in after.values().take(3) {
        assert!(asked.files[0].contains(&row.summary), "{}", asked.files[0]);
    }

    // Nothing is left of the old file: its rows all carry the new file's hash,
    // so the next pass skips it.
    let hashes: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT json_extract(metadata, '$.content_hash')) FROM memories WHERE file_path = ?",
    )
    .bind(GUIDE)
    .fetch_one(&h.db)
    .await
    .unwrap();
    assert_eq!(hashes, 1);
    let (result, asked, _) = h.pass_with(&h.indexer, false).await;
    assert_eq!(result.unwrap().skipped_files, 1);
    assert!(asked.sections.is_empty() && asked.files.is_empty());

    // A kept summary is kept again by the next edit.
    let newer = new.replace(
        "Line 10 of topic-9 explains",
        "Line 10 of topic-9 still explains",
    );
    let (asked, _) = h.index(&newer).await;
    assert_eq!(assert_only_new_text_was_sent(&new, &newer, &asked), 1);
}

#[tokio::test]
async fn sections_added_moved_and_removed_keep_the_rest() {
    let h = setup().await;
    let old = guide(0..10);
    h.index(&old).await;
    let before = h.rows().await;

    // A new section on top moves every other one down.
    let added = guide([20].into_iter().chain(0..10));
    let (asked, _) = h.index(&added).await;
    assert_eq!(assert_only_new_text_was_sent(&old, &added, &asked), 1);
    let after = h.rows().await;
    let shift = section(20).lines().count() as i64;
    for (hash, row) in &before {
        let now = &after[hash];
        assert_eq!(now.summary, row.summary);
        assert_eq!(now.lines, (row.lines.0 + shift, row.lines.1 + shift));
    }

    // Moving one and dropping another sends no section at all.
    let moved = guide([20, 0, 1, 2, 7, 3, 4, 5, 6, 8]);
    let (asked, _) = h.index(&moved).await;
    assert_eq!(assert_only_new_text_was_sent(&added, &moved, &asked), 0);
    assert!(asked.sections.is_empty());
    assert_eq!(asked.files.len(), 1);
    assert_eq!(h.rows().await.len(), chunks(&moved).len());
}

#[tokio::test]
async fn edits_far_apart_are_each_sent_under_their_own_number() {
    let h = setup().await;
    let old = guide(0..12);
    h.index(&old).await;
    let total = chunks(&old).len();

    let new = old
        .replace(
            "Line 5 of topic-1 explains",
            "Line 5 of topic-1 first explains",
        )
        .replace(
            "Line 5 of topic-8 explains",
            "Line 5 of topic-8 first explains",
        );
    let (asked, _) = h.index(&new).await;
    assert_eq!(assert_only_new_text_was_sent(&old, &new, &asked), 2);
    for (i, chunk) in chunks(&new).iter().enumerate() {
        if chunk.contains("first explains") {
            let label = format!("Section {} of {total}\n", i + 1);
            assert!(
                asked
                    .sections
                    .iter()
                    .any(|p| p.contains(&label) && p.contains(chunk.as_str())),
                "no call for {label}"
            );
        }
    }
    // Each summary landed on its own section.
    let summaries: Vec<String> = h
        .rows()
        .await
        .into_values()
        .map(|row| row.summary)
        .collect();
    for topic in 0..12 {
        let about = format!("About topic-{topic},");
        assert_eq!(
            summaries.iter().filter(|s| s.starts_with(&about)).count(),
            1,
            "{about}"
        );
    }
}

#[tokio::test]
async fn a_rebuild_or_a_force_pass_summarises_everything_again() {
    let h = setup().await;
    let text = guide(0..10);
    h.index(&text).await;
    let total = chunks(&text).len();

    let (result, asked, _) = h.pass_with(&h.indexer, true).await;
    assert_eq!(result.unwrap().errors, 0);
    assert_eq!(assert_only_new_text_was_sent("", &text, &asked), total);

    // index_version 0 is an operator asking for the file to be rebuilt.
    h.execute("UPDATE memories SET metadata = json_set(metadata, '$.index_version', 0)")
        .await;
    h.indexer.clear_cache(PROJECT).await;
    let (asked, _) = h.index(&text).await;
    assert_eq!(assert_only_new_text_was_sent("", &text, &asked), total);
}

#[tokio::test]
async fn rows_that_cannot_be_trusted_are_summarised_again() {
    let h = setup().await;
    let old = guide(0..10);
    h.index(&old).await;
    let total = chunks(&old).len();

    // A row whose summary was changed behind the indexer's back.
    let changed = h
        .execute("UPDATE memories SET content = 'poisoned' WHERE json_extract(metadata, '$.chunk_index') = 2")
        .await;
    assert_eq!(changed, 1);
    let new = old.replace(
        "Line 30 of topic-7 explains",
        "Line 30 of topic-7 now explains",
    );
    let (asked, log) = h.index(&new).await;
    assert_eq!(asked.sections.len(), 2);
    assert!(
        log.contains(&format!("kept={} summarised=2", total - 2)),
        "{log}"
    );
    assert!(h.rows().await.values().all(|row| row.summary != "poisoned"));

    // Rows from before the hash was stored: whole once, then only the change.
    h.execute("UPDATE memories SET metadata = json_remove(metadata, '$.section_hash')")
        .await;
    let newer = new.replace(
        "Line 30 of topic-3 explains",
        "Line 30 of topic-3 now explains",
    );
    let (asked, _) = h.index(&newer).await;
    assert_eq!(assert_only_new_text_was_sent("", &newer, &asked), total);
    let newest = newer.replace(
        "Line 30 of topic-4 explains",
        "Line 30 of topic-4 now explains",
    );
    let (asked, _) = h.index(&newest).await;
    assert_eq!(assert_only_new_text_was_sent(&newer, &newest, &asked), 1);
}

#[tokio::test]
async fn an_outage_leaves_the_old_sections_for_the_next_attempt() {
    let h = setup().await;
    let old = guide(0..10);
    h.index(&old).await;
    let before = h.rows().await;

    let new = old.replace(
        "Line 30 of topic-5 explains",
        "Line 30 of topic-5 now explains",
    );
    h.write(&new);
    let (result, _, _) = h.pass_with(&h.indexer_without_llm, false).await;
    assert!(
        matches!(result, Err(Error::LlmUnavailable(_))),
        "{result:?}"
    );
    assert_eq!(
        h.rows().await,
        before,
        "a stalled attempt must not touch the file's memories"
    );
    let hits = h.memory.search(PROJECT, PROJECT, "topic", 5).await.unwrap();
    assert!(!hits.is_empty(), "and they stay searchable");

    let (asked, _) = h.index(&new).await;
    assert_eq!(assert_only_new_text_was_sent(&old, &new, &asked), 1);
}

#[tokio::test]
async fn a_failed_attempt_leaves_its_marker_and_nothing_else() {
    let h = setup().await;
    let old = guide(0..10);
    h.index(&old).await;

    let new = old.replace(
        "Line 30 of topic-5 explains",
        "Line 30 of topic-5 now explains",
    );
    h.write(&new);
    h.empty_file_summaries.store(true, Ordering::SeqCst);
    let (result, _, _) = h.pass_with(&h.indexer, false).await;
    assert_eq!(result.unwrap().errors, 1);
    let left: Vec<Option<i64>> = sqlx::query_scalar(
        "SELECT json_extract(metadata, '$.index_failed') FROM memories WHERE file_path = ?",
    )
    .bind(GUIDE)
    .fetch_all(&h.db)
    .await
    .unwrap();
    assert_eq!(left, vec![Some(1)], "only the failure marker is left");

    h.empty_file_summaries.store(false, Ordering::SeqCst);
    h.index(&new).await;
    assert_eq!(h.rows().await.len(), chunks(&new).len());
}

/// A file that turns into one short enough to index raw must not keep the
/// sections of its longer self.
#[tokio::test]
async fn a_file_cut_down_to_a_note_drops_its_old_sections() {
    let h = setup().await;
    h.index(&guide(0..10)).await;
    let note = "One line is all that is left of the guide.";
    assert!(chunks(note).is_empty(), "the note must take the raw path");
    let (asked, _) = h.index(note).await;
    assert!(asked.sections.is_empty() && asked.files.is_empty());
    let left: Vec<String> = sqlx::query_scalar("SELECT content FROM memories WHERE file_path = ?")
        .bind(GUIDE)
        .fetch_all(&h.db)
        .await
        .unwrap();
    assert_eq!(left, vec![note.to_string()]);
}
