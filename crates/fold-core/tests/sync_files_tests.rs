//! `POST /projects/:id/sync` brings the files of a project up to date: new and
//! changed files are indexed, deleted ones are removed, and an unchanged file
//! never reaches the LLM. `POST /projects/:id/notify-changes` that names no file
//! does the same for a local project.

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::http::header::AUTHORIZATION;
use axum::{routing::post, Json, Router};
use axum_test::TestServer;
use fold_core::config::{EmbeddingConfig, EmbeddingProvider, LlmConfig, LlmProvider};
use fold_core::db::{self, DbPool};
use fold_core::services::{
    CommitIndexerService, EmbeddingService, FoldStorageService, GitLocalService, IndexGuard,
    IndexerService, JobWorker, LlmService, MemoryService, QdrantService,
};
use fold_core::{api, AppState};
use serde_json::{json, Value};
use tempfile::TempDir;

struct Harness {
    pool: DbPool,
    server: TestServer,
    worker: JobWorker,
    memory: MemoryService,
    token: String,
    /// Every prompt sent to the LLM, without the availability probes.
    prompts: Arc<Mutex<Vec<String>>>,
    dir: TempDir,
    stubs: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        for stub in &self.stubs {
            stub.abort();
        }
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
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&prompts);
    let llm_app = Router::new().route(
        "/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen = Arc::clone(&seen);
            async move {
                let prompt = body["messages"][0]["content"].as_str().unwrap_or("");
                if prompt != "ping" {
                    seen.lock().unwrap().push(prompt.to_string());
                }
                let sections: Vec<Value> = (1..=prompt.matches("### Section ").count())
                    .map(|id| json!({"id": id, "title": "Section", "summary": "A section."}))
                    .collect();
                let content = json!({
                    "sections": sections,
                    "file": {
                        "title": "File",
                        "summary": "A file.",
                        "keywords": ["demo"],
                        "tags": ["rust"],
                        "created_date": null
                    }
                })
                .to_string();
                Json(json!({"choices": [{"message": {"content": content}}]}))
            }
        }),
    );
    let embed_app = Router::new().route(
        "/embeddings",
        post(|| async { Json(json!({"data": [{"embedding": vec![0.1_f32; 768], "index": 0}]})) }),
    );
    let (llm_url, llm_stub) = serve(llm_app).await;
    let (embed_url, embed_stub) = serve(embed_app).await;

    let pool = common::setup_test_db().await;
    sqlx::query(
        "INSERT INTO users (id, provider, subject, email, display_name, role, created_at) \
         VALUES ('test-user', 'github', 'subject', 'test@example.com', 'Test User', 'admin', datetime('now'))",
    )
    .execute(&pool)
    .await
    .unwrap();

    let llm = Arc::new(LlmService::from_config(&LlmConfig {
        providers: vec![LlmProvider {
            name: "mock".to_string(),
            provider_type: Some("openai_compat".to_string()),
            base_url: llm_url,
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
        QdrantService::new_stub_store(&fold_qdrant::QdrantConfig::new(
            "http://127.0.0.1:1",
            "sync_files_",
        ))
        .unwrap(),
    );
    let memory = MemoryService::new(
        pool.clone(),
        qdrant.clone(),
        embeddings.clone(),
        llm.clone(),
        Arc::new(FoldStorageService::new()),
    );
    let dir = TempDir::new().unwrap();

    let state = AppState {
        qdrant,
        memory: memory.clone(),
        indexer: IndexerService::new(memory.clone(), llm.clone()),
        git_local: Arc::new(GitLocalService::with_base_dir(dir.path().join("clones"))),
        index_guard: IndexGuard::new(llm.clone(), embeddings.clone()),
        llm,
        embeddings,
        ..common::build_test_state(pool.clone()).await
    };
    let worker = JobWorker::new(
        pool.clone(),
        memory.clone(),
        CommitIndexerService::new(pool.clone(), memory.clone()),
        state.github.clone(),
        state.git_local.clone(),
        state.indexer.clone(),
        state.llm.clone(),
        state.events.clone(),
        dir.path().join("clones"),
        state.index_guard.clone(),
    );
    let app = Router::new()
        .merge(api::routes(state.clone()))
        .with_state(state);
    let token = common::create_test_token(&pool, "test-user", None).await;

    Harness {
        server: TestServer::new(app).unwrap(),
        pool,
        worker,
        memory,
        token,
        prompts,
        dir,
        stubs: vec![llm_stub, embed_stub],
    }
}

impl Harness {
    async fn add_project(&self, slug: &str, provider: &str, root: &Path) -> String {
        let remote = |value: &str| (provider != "local").then(|| value.to_string());
        db::create_project(
            &self.pool,
            db::CreateProject {
                id: uuid::Uuid::new_v4().to_string(),
                slug: slug.to_string(),
                name: "Demo".to_string(),
                provider: provider.to_string(),
                root_path: root.to_string_lossy().to_string(),
                remote_owner: remote("owner"),
                remote_repo: remote("repo"),
                remote_branch: remote("main"),
                access_token: remote("project-test-value"),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .id
    }

    /// A project of `provider` whose clone was made from `origin`. The clone
    /// exists already, so the worker syncs it and never asks the real host.
    async fn add_remote_project(&self, slug: &str, provider: &str, origin: &Origin) -> String {
        let clone = GitLocalService::with_base_dir(self.dir.path().join("clones"))
            .get_repo_path(slug, "owner", "repo");
        std::fs::create_dir_all(clone.parent().unwrap()).unwrap();
        git2::Repository::clone(origin.root.to_str().unwrap(), &clone).unwrap();
        self.add_project(slug, provider, &clone).await
    }

    async fn sync(&self, project: &str) -> db::Job {
        self.call(project, "sync").await
    }

    /// Call the endpoint with an empty body and return the file job it names.
    async fn call(&self, project: &str, endpoint: &str) -> db::Job {
        let response = self
            .server
            .post(&format!("/projects/{project}/{endpoint}"))
            .add_header(AUTHORIZATION, common::bearer_auth(&self.token))
            .json(&json!({}))
            .await;
        assert_eq!(response.status_code().as_u16(), 200, "{}", response.text());
        let body: Value = response.json();
        let job_id = body["job_id"].as_str().expect("a job id").to_string();
        db::get_job(&self.pool, &job_id).await.unwrap()
    }

    /// Run a queued job to its end. Returns the prompts it sent to the LLM.
    async fn run(&self, job: &db::Job) -> Vec<String> {
        self.prompts.lock().unwrap().clear();
        db::claim_job_by_id(&self.pool, &job.id, self.worker.worker_id())
            .await
            .unwrap()
            .expect("the job can be claimed");
        self.worker
            .process_job(&job.id, &job.job_type)
            .await
            .unwrap();
        let done = db::get_job(&self.pool, &job.id).await.unwrap();
        assert_eq!(done.status, "completed");
        std::mem::take(&mut *self.prompts.lock().unwrap())
    }

    async fn indexed(&self, project: &str) -> Vec<String> {
        let mut paths = self.memory.list_indexed_file_paths(project).await.unwrap();
        paths.sort();
        paths
    }
}

/// The repository a clone is synced from.
struct Origin {
    root: PathBuf,
    repo: git2::Repository,
}

impl Origin {
    fn new(root: PathBuf) -> Self {
        let repo = git2::Repository::init(&root).unwrap();
        repo.set_head("refs/heads/main").unwrap();
        Self { root, repo }
    }

    fn commit(&self, written: &[(&str, String)], removed: &[&str]) {
        let mut index = self.repo.index().unwrap();
        for (path, content) in written {
            std::fs::write(self.root.join(path), content).unwrap();
            index.add_path(Path::new(path)).unwrap();
        }
        for path in removed {
            std::fs::remove_file(self.root.join(path)).unwrap();
            index.remove_path(Path::new(path)).unwrap();
        }
        index.write().unwrap();
        let tree = self.repo.find_tree(index.write_tree().unwrap()).unwrap();
        let author = git2::Signature::now("Test", "test@example.com").unwrap();
        let parent = self
            .repo
            .head()
            .ok()
            .map(|head| head.peel_to_commit().unwrap());
        let parents: Vec<&git2::Commit> = parent.iter().collect();
        self.repo
            .commit(Some("HEAD"), &author, &author, "change", &tree, &parents)
            .unwrap();
    }
}

/// A file too long for one section, so indexing it always asks the LLM.
/// Each function fits one section, so the file goes out in a single request, the
/// only kind the stub answers.
/// `name` is in every section, and so in every prompt about the file.
fn source(name: &str) -> String {
    let mut out = String::new();
    for part in ["first", "second"] {
        out.push_str(&format!("pub fn {name}_{part}(mut a: i64) -> i64 {{\n"));
        for i in 0..200 {
            out.push_str(&format!("    a = a.wrapping_add({i}); // {name}\n"));
        }
        out.push_str("    a\n}\n\n");
    }
    out
}

fn mentions(prompts: &[String], name: &str) -> bool {
    prompts.iter().any(|prompt| prompt.contains(name))
}

#[tokio::test]
async fn sync_of_a_remote_project_indexes_what_changed_and_nothing_else() {
    let h = setup().await;
    for provider in ["github", "gitlab"] {
        // Other names per provider: the same text would reuse the summaries of
        // the first project and never reach the LLM.
        let kept = format!("{provider}_kept");
        let after_edit = format!("{provider}_after_edit");
        let added = format!("{provider}_added");
        let origin = Origin::new(h.dir.path().join(format!("origin-{provider}")));
        origin.commit(
            &[
                ("kept.rs", source(&kept)),
                ("edited.rs", source(&format!("{provider}_before_edit"))),
                ("removed.rs", source(&format!("{provider}_removed"))),
            ],
            &[],
        );
        let project = h
            .add_remote_project(&format!("demo-{provider}"), provider, &origin)
            .await;

        let first = h.sync(&project).await;
        assert!(!h.run(&first).await.is_empty());
        assert_eq!(
            h.indexed(&project).await,
            ["edited.rs", "kept.rs", "removed.rs"],
            "{provider}"
        );

        origin.commit(
            &[
                ("edited.rs", source(&after_edit)),
                ("added.rs", source(&added)),
            ],
            &["removed.rs"],
        );
        let second = h.sync(&project).await;
        let prompts = h.run(&second).await;
        assert_eq!(
            h.indexed(&project).await,
            ["added.rs", "edited.rs", "kept.rs"],
            "{provider}"
        );
        assert!(mentions(&prompts, &after_edit) && mentions(&prompts, &added));
        assert!(
            !mentions(&prompts, &kept),
            "an unchanged file cost LLM work"
        );

        let third = h.sync(&project).await;
        assert_eq!(h.run(&third).await, Vec::<String>::new(), "nothing changed");
    }
}

/// A sync that meets a push still in the queue must not shrink to its files.
#[tokio::test]
async fn sync_widens_a_queued_push_to_the_whole_project() {
    let h = setup().await;
    let origin = Origin::new(h.dir.path().join("origin"));
    origin.commit(
        &[
            ("pushed.rs", source("pushed_file")),
            ("missed.rs", source("missed_file")),
        ],
        &[],
    );
    let project = h.add_remote_project("demo", "github", &origin).await;
    let push = db::admit_project_work(
        &h.pool,
        db::CreateJob::new(uuid::Uuid::new_v4().to_string(), db::JobType::IndexRepo)
            .with_project(&project)
            .with_payload(json!({ "files": ["pushed.rs"], "removed": [] })),
        db::DeferredWorkIntent::file_changes(),
    )
    .await
    .unwrap();

    let job = h.sync(&project).await;
    assert_eq!(job.id, push.job().unwrap().id, "one file job per project");
    h.run(&job).await;
    assert_eq!(h.indexed(&project).await, ["missed.rs", "pushed.rs"]);
}

#[tokio::test]
async fn sync_of_a_local_project_scans_its_folder() {
    let h = setup().await;
    let root = h.dir.path().join("local");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("kept.rs"), source("kept_file")).unwrap();
    std::fs::write(root.join("removed.rs"), source("removed_file")).unwrap();
    let project = h.add_project("demo", "local", &root).await;

    let first = h.sync(&project).await;
    h.run(&first).await;
    assert_eq!(h.indexed(&project).await, ["kept.rs", "removed.rs"]);

    std::fs::write(root.join("added.rs"), source("added_file")).unwrap();
    std::fs::remove_file(root.join("removed.rs")).unwrap();
    let second = h.sync(&project).await;
    let prompts = h.run(&second).await;
    assert_eq!(h.indexed(&project).await, ["added.rs", "kept.rs"]);
    assert!(mentions(&prompts, "added_file") && !mentions(&prompts, "kept_file"));
}

#[tokio::test]
async fn a_change_notice_without_files_scans_the_folder() {
    let h = setup().await;
    let root = h.dir.path().join("local");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("kept.rs"), source("kept_file")).unwrap();
    std::fs::write(root.join("removed.rs"), source("removed_file")).unwrap();
    let project = h.add_project("demo", "local", &root).await;

    let first = h.call(&project, "notify-changes").await;
    h.run(&first).await;
    assert_eq!(h.indexed(&project).await, ["kept.rs", "removed.rs"]);

    std::fs::write(root.join("added.rs"), source("added_file")).unwrap();
    std::fs::remove_file(root.join("removed.rs")).unwrap();
    let second = h.call(&project, "notify-changes").await;
    let prompts = h.run(&second).await;
    assert_eq!(h.indexed(&project).await, ["added.rs", "kept.rs"]);
    assert!(mentions(&prompts, "added_file") && !mentions(&prompts, "kept_file"));
}
