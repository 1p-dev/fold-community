//! Regression tests for clone concurrency and failed-pull memory safety:
//! - Two jobs for the same project cannot work on its clone at the same time.
//! - A reindex whose pull fails aborts before walking and removes no memories.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use axum::{routing::post, Json, Router};
use fold_core::config::{EmbeddingConfig, EmbeddingProvider, LlmConfig, LlmProvider};
use fold_core::db::{self, CreateJob, CreateProject, DbPool, JobPriority, JobType};
use fold_core::services::{
    CommitIndexerService, EmbeddingService, EventBroadcaster, FoldStorageService, GitHubService,
    GitLocalService, IndexGuard, IndexerService, JobWorker, LlmService, MemoryService,
    QdrantService,
};
use serde_json::json;
use tempfile::TempDir;

async fn setup_db() -> DbPool {
    let pool = db::init_pool(":memory:").await.unwrap();
    db::migrate(&pool).await.unwrap();
    pool
}

async fn insert_project(pool: &DbPool, id: &str, slug: &str, provider: &str, root: &Path) {
    let remote = |value: &str| (provider != "local").then(|| value.to_string());
    db::create_project(
        pool,
        CreateProject {
            id: id.to_string(),
            slug: slug.to_string(),
            name: slug.to_string(),
            provider: provider.to_string(),
            root_path: root.to_string_lossy().to_string(),
            remote_owner: remote("owner"),
            remote_repo: remote("repo"),
            remote_branch: remote("main"),
            access_token: remote("test-token"),
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (url, server)
}

fn commit_files(repo: &git2::Repository, files: &[(&str, &str)]) -> git2::Oid {
    let workdir = repo.workdir().unwrap();
    for (path, content) in files {
        let full = workdir.join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&full, content).unwrap();
    }
    let mut index = repo.index().unwrap();
    for (path, _) in files {
        index.add_path(Path::new(path)).unwrap();
    }
    index.write().unwrap();
    let tree_id = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_id).unwrap();
    let sig = git2::Signature::now("Test", "test@example.com").unwrap();
    let parent = repo
        .head()
        .ok()
        .and_then(|h| h.peel_to_commit().ok())
        .map(|c| vec![c])
        .unwrap_or_default();
    let parents: Vec<&git2::Commit> = parent.iter().collect();
    repo.commit(Some("HEAD"), &sig, &sig, "commit", &tree, &parents)
        .unwrap()
}

/// Two jobs that touch the same project's clone (`index_repo`, `reindex_repo`,
/// `sync_commits`) must never be claimed to run at the same time, while
/// non-clone jobs and jobs for other projects remain claimable.
#[tokio::test]
async fn two_clone_jobs_for_one_project_cannot_run_at_the_same_time() {
    let pool = setup_db().await;
    let dir = TempDir::new().unwrap();
    insert_project(&pool, "proj-a", "proj-a", "github", dir.path()).await;
    insert_project(&pool, "proj-b", "proj-b", "github", dir.path()).await;

    db::create_job(
        &pool,
        CreateJob::new("a-reindex".to_string(), JobType::ReindexRepo)
            .with_project("proj-a")
            .with_priority(JobPriority::High),
    )
    .await
    .unwrap();
    db::create_job(
        &pool,
        CreateJob::new("a-commits".to_string(), JobType::SyncCommits).with_project("proj-a"),
    )
    .await
    .unwrap();
    db::create_job(
        &pool,
        CreateJob::new("a-push".to_string(), JobType::IndexRepo).with_project("proj-a"),
    )
    .await
    .unwrap();
    db::create_job(
        &pool,
        CreateJob::new("a-heal".to_string(), JobType::HealEmbeddings).with_project("proj-a"),
    )
    .await
    .unwrap();
    db::create_job(
        &pool,
        CreateJob::new("b-commits".to_string(), JobType::SyncCommits).with_project("proj-b"),
    )
    .await
    .unwrap();

    // Claim proj-a's reindex job.
    let first = db::claim_job(&pool, "worker-1")
        .await
        .unwrap()
        .expect("a-reindex should be claimed");
    assert_eq!(first.id, "a-reindex");

    // Non-indexing claim skips a-commits while a-reindex is running, but can
    // still claim proj-a's heal_embeddings and proj-b's sync_commits.
    let mut non_clone_claimed = Vec::new();
    while let Some(job) = db::claim_non_indexing_job(&pool, "worker-2").await.unwrap() {
        non_clone_claimed.push(job.id);
    }
    non_clone_claimed.sort();
    assert_eq!(non_clone_claimed, vec!["a-heal", "b-commits"]);

    // Neither claim_job nor claim_non_indexing_job may claim a-commits or
    // a-push while a-reindex is running.
    assert!(
        db::claim_job(&pool, "worker-3").await.unwrap().is_none(),
        "must not claim a second clone job for proj-a while a-reindex runs"
    );
    assert!(
        db::claim_non_indexing_job(&pool, "worker-3")
            .await
            .unwrap()
            .is_none(),
        "must not claim a-commits while a-reindex runs"
    );

    // Pausing a-reindex (e.g. during an LLM outage) releases the running
    // exclusion so embedding-only sync_commits can proceed.
    db::pause_job_owned(&pool, "a-reindex", "worker-1", "LLM unavailable")
        .await
        .unwrap()
        .expect("a-reindex pauses");

    let commits = db::claim_non_indexing_job(&pool, "worker-2")
        .await
        .unwrap()
        .expect("a-commits becomes claimable once a-reindex is paused");
    assert_eq!(commits.id, "a-commits");

    // While a-commits is running, a-push must wait.
    assert!(
        db::claim_job(&pool, "worker-3").await.unwrap().is_none(),
        "must not claim a-push while a-commits runs"
    );

    // Completing a-commits unblocks a-push.
    db::complete_job(&pool, "a-commits", None).await.unwrap();
    let push = db::claim_job(&pool, "worker-3")
        .await
        .unwrap()
        .expect("a-push becomes claimable once a-commits completes");
    assert_eq!(push.id, "a-push");
}

/// When pulling a remote repository fails (whether because the clone is locked
/// or because the remote is unreachable), the reindex must abort without
/// walking the tree or removing any existing memories.
#[tokio::test]
async fn reindex_whose_pull_fails_removes_no_memories() {
    let dir = TempDir::new().unwrap();
    let origin_path = dir.path().join("origin");
    let origin = git2::Repository::init(&origin_path).unwrap();
    origin.set_head("refs/heads/main").unwrap();
    commit_files(
        &origin,
        &[
            ("kept.md", "Kept file content."),
            ("still-here.md", "Another file present in the clone."),
        ],
    );

    let clones_dir = dir.path().join("clones");
    let git_local = Arc::new(GitLocalService::with_base_dir(&clones_dir));
    let clone_path = git_local.get_repo_path("demo", "owner", "repo");
    std::fs::create_dir_all(clone_path.parent().unwrap()).unwrap();
    git2::Repository::clone(origin_path.to_str().unwrap(), &clone_path).unwrap();

    // Sentinel proving the clone directory was not deleted and re-cloned.
    let marker = clone_path.join(".git").join("still-the-same-clone");
    std::fs::write(&marker, "keep").unwrap();

    // Advance origin so a real sync must update the index and worktree.
    commit_files(&origin, &[("kept.md", "Updated file content.")]);

    let llm_app = Router::new().route(
        "/chat/completions",
        post(|| async { Json(json!({"choices": [{"message": {"content": "ok"}}]})) }),
    );
    let embed_app = Router::new().route(
        "/embeddings",
        post(|| async { Json(json!({"data": [{"embedding": vec![0.1_f32; 768], "index": 0}]})) }),
    );
    let (llm_url, llm_stub) = serve(llm_app).await;
    let (embed_url, embed_stub) = serve(embed_app).await;

    let pool = setup_db().await;
    insert_project(&pool, "proj-remote", "demo", "github", &clone_path).await;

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
            "clone_collision_",
        ))
        .unwrap(),
    );
    let memory = MemoryService::new(
        pool.clone(),
        qdrant,
        embeddings.clone(),
        llm.clone(),
        Arc::new(FoldStorageService::new()),
    );

    // Record indexed file memories, including one path absent from the clone
    // on disk: if orphan cleanup ran after a failed pull, it would delete
    // `absent-from-disk.md`.
    memory
        .add_index_skip_marker("proj-remote", "mem-kept", "kept.md", HashMap::new())
        .await
        .unwrap();
    memory
        .add_index_skip_marker(
            "proj-remote",
            "mem-absent",
            "absent-from-disk.md",
            HashMap::new(),
        )
        .await
        .unwrap();

    let worker = JobWorker::new(
        pool.clone(),
        memory.clone(),
        CommitIndexerService::new(pool.clone(), memory.clone()),
        Arc::new(GitHubService::new()),
        git_local,
        IndexerService::new(memory.clone(), llm.clone()),
        llm.clone(),
        Arc::new(EventBroadcaster::new()),
        clones_dir,
        IndexGuard::new(llm, embeddings),
    );

    // Case 1: pull fails because `.git/index.lock` is held.
    let index_lock = clone_path.join(".git").join("index.lock");
    std::fs::write(&index_lock, "").unwrap();

    let job1 = uuid::Uuid::new_v4().to_string();
    db::create_job(
        &pool,
        CreateJob::new(job1.clone(), JobType::ReindexRepo).with_project("proj-remote"),
    )
    .await
    .unwrap();
    db::claim_job_by_id(&pool, &job1, worker.worker_id())
        .await
        .unwrap()
        .expect("job1 claimable");

    worker
        .process_job(&job1, "reindex_repo")
        .await
        .expect_err("reindex must fail when pull fails due to index.lock");

    let mut indexed = memory.list_indexed_file_paths("proj-remote").await.unwrap();
    indexed.sort();
    assert_eq!(
        indexed,
        vec!["absent-from-disk.md", "kept.md"],
        "a failed pull due to a lock must not remove any memories"
    );
    assert!(
        marker.exists(),
        "a locked clone must not be deleted and re-cloned"
    );
    let logs: Vec<(String, String)> =
        sqlx::query_as("SELECT level, message FROM job_logs WHERE job_id = ? ORDER BY id")
            .bind(&job1)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(
        logs.iter()
            .any(|(level, msg)| level == "error" && msg.contains("Failed to pull latest changes")),
        "job log must record the failed pull: {logs:?}"
    );
    std::fs::remove_file(&index_lock).unwrap();
    db::fail_job(&pool, &job1, "pull failed").await.unwrap();

    // Case 2: pull fails because the remote is unreachable (origin removed).
    drop(origin);
    std::fs::remove_dir_all(&origin_path).unwrap();

    let job2 = uuid::Uuid::new_v4().to_string();
    db::create_job(
        &pool,
        CreateJob::new(job2.clone(), JobType::ReindexRepo).with_project("proj-remote"),
    )
    .await
    .unwrap();
    db::claim_job_by_id(&pool, &job2, worker.worker_id())
        .await
        .unwrap()
        .expect("job2 claimable");

    worker
        .process_job(&job2, "reindex_repo")
        .await
        .expect_err("reindex must fail when remote is unreachable");

    let mut indexed = memory.list_indexed_file_paths("proj-remote").await.unwrap();
    indexed.sort();
    assert_eq!(
        indexed,
        vec!["absent-from-disk.md", "kept.md"],
        "a failed pull due to unreachable remote must not remove any memories"
    );
    assert!(
        marker.exists(),
        "an unreachable remote must not delete the existing clone"
    );

    llm_stub.abort();
    embed_stub.abort();
}
