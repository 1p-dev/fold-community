//! Application state for Fold.
//!
//! Contains the shared state that is passed to all handlers.

use std::sync::Arc;

use crate::db::DbPool;
use crate::services::{
    AuthService, ContentResolverService, EmbeddingService, EventBroadcaster, FoldStorageService,
    GitHubService, GitLabService, GitLocalService, GitService, GraphService, IndexGuard,
    IndexerService, LinkerService, LlmService, MemoryService, MetaStorageService, ProjectService,
    ProviderRegistry, QdrantService,
};
use crate::{config, Result};
use std::path::PathBuf;

/// Application state shared across all handlers.
#[derive(Clone)]
pub struct AppState {
    /// Database connection pool.
    pub db: DbPool,
    /// Qdrant vector database service.
    pub qdrant: Arc<QdrantService>,
    /// Embedding generation service.
    pub embeddings: Arc<EmbeddingService>,
    /// LLM completion service.
    pub llm: Arc<LlmService>,
    /// GitHub API service.
    pub github: Arc<GitHubService>,
    /// GitLab API service.
    pub gitlab: Arc<GitLabService>,
    /// File source provider registry.
    pub providers: Arc<ProviderRegistry>,
    /// Memory management service (agentic).
    pub memory: MemoryService,
    /// Project management service.
    pub project: ProjectService,
    /// Codebase indexer service.
    pub indexer: IndexerService,
    /// Knowledge graph service.
    pub graph: GraphService,
    /// Auto-linking service.
    pub linker: Arc<LinkerService>,
    /// Authentication service.
    pub auth: AuthService,
    /// Local git operations service.
    pub git_local: Arc<GitLocalService>,
    /// Git integration service for auto-commit and sync.
    pub git_service: Arc<GitService>,
    /// Content resolver for external memory storage (legacy).
    pub content_resolver: Arc<ContentResolverService>,
    /// Fold storage service for hash-based memory storage.
    pub fold_storage: Arc<FoldStorageService>,
    /// Event broadcaster for SSE notifications.
    pub events: Arc<EventBroadcaster>,
    /// The gate every self-initiated indexing path asks first (issue #54).
    pub index_guard: IndexGuard,
}

impl AppState {
    /// Create a new application state, initializing all services.
    pub async fn new() -> Result<Self> {
        let config = config::config();

        // Initialize database
        let db = crate::db::init_pool(&config.database.path).await?;

        // Initialize database schema
        crate::db::initialize_schema(&db).await?;

        // Initialize core services
        let qdrant_config =
            fold_qdrant::QdrantConfig::new(&config.qdrant.url, &config.qdrant.collection_prefix);
        let qdrant = Arc::new(QdrantService::new(&qdrant_config).await?);
        let embeddings = Arc::new(EmbeddingService::new(db.clone(), &config.embedding).await?);
        let llm = Arc::new(
            LlmService::new_with_timeout(
                db.clone(),
                &config.llm,
                std::time::Duration::from_secs(config.llm_request_timeout_secs),
            )
            .await?,
        );
        // Built before any worker or handler that could start indexing, so
        // every path shares one probe cache (issue #54).
        let index_guard = IndexGuard::new(llm.clone(), embeddings.clone());
        let github = Arc::new(GitHubService::new());
        let gitlab = Arc::new(GitLabService::new());
        let git_local = Arc::new(GitLocalService::with_base_dir(&config.storage.repos_path));
        let providers = Arc::new(ProviderRegistry::with_defaults());

        // Initialize filesystem storage services
        let meta_storage = Arc::new(MetaStorageService::new(PathBuf::from(
            &config.storage.fold_path,
        )));
        let content_resolver = Arc::new(ContentResolverService::new(
            db.clone(),
            meta_storage.clone(),
        ));
        let fold_storage = Arc::new(FoldStorageService::new());

        // Initialize high-level services with agentic memory
        let memory = MemoryService::new(
            db.clone(),
            qdrant.clone(),
            embeddings.clone(),
            llm.clone(),
            fold_storage.clone(),
        );

        let project = ProjectService::new(db.clone(), qdrant.clone(), embeddings.clone());

        // Initialize git service (fold/ auto-commit disabled, kept for API compatibility)
        let git_service = Arc::new(GitService::new(
            db.clone(),
            memory.clone(),
            fold_storage.clone(),
            qdrant.clone(),
            embeddings.clone(),
        ));

        // Initialize indexer (no longer wired to git service)
        let indexer = IndexerService::new(memory.clone(), llm.clone())
            .with_job_logging(db.clone())
            .with_guard(index_guard.clone());

        let graph = GraphService::new(db.clone());

        let linker = Arc::new(LinkerService::new(
            db.clone(),
            memory.clone(),
            llm.clone(),
            qdrant.clone(),
            embeddings.clone(),
        ));

        // Wire up linker to indexer for holographic auto-linking
        let mut indexer = indexer;
        indexer.set_linker(linker.clone());
        indexer.set_concurrency_limit(config.indexing.concurrency_limit);

        let auth = AuthService::new(db.clone(), config.auth.clone());

        // Initialize event broadcaster for SSE
        let events = Arc::new(EventBroadcaster::new());

        Ok(Self {
            db,
            qdrant,
            embeddings,
            llm,
            github,
            gitlab,
            git_local,
            git_service,
            providers,
            memory,
            project,
            indexer,
            graph,
            linker,
            auth,
            content_resolver,
            fold_storage,
            events,
            index_guard,
        })
    }

    /// Create a new application state with a pre-existing event broadcaster.
    /// This allows the broadcaster to be created early for tracing integration.
    pub async fn new_with_events(events: Arc<EventBroadcaster>) -> Result<Self> {
        let config = config::config();

        // Initialize database
        let db = crate::db::init_pool(&config.database.path).await?;

        // Initialize database schema
        crate::db::initialize_schema(&db).await?;

        // Initialize core services
        let qdrant_config =
            fold_qdrant::QdrantConfig::new(&config.qdrant.url, &config.qdrant.collection_prefix);
        let qdrant = Arc::new(QdrantService::new(&qdrant_config).await?);
        let embeddings = Arc::new(EmbeddingService::new(db.clone(), &config.embedding).await?);
        let llm = Arc::new(
            LlmService::new_with_timeout(
                db.clone(),
                &config.llm,
                std::time::Duration::from_secs(config.llm_request_timeout_secs),
            )
            .await?,
        );
        // Built before any worker or handler that could start indexing, so
        // every path shares one probe cache (issue #54).
        let index_guard = IndexGuard::new(llm.clone(), embeddings.clone());
        let github = Arc::new(GitHubService::new());
        let gitlab = Arc::new(GitLabService::new());
        let git_local = Arc::new(GitLocalService::with_base_dir(&config.storage.repos_path));
        let providers = Arc::new(ProviderRegistry::with_defaults());

        // Initialize filesystem storage services
        let meta_storage = Arc::new(MetaStorageService::new(PathBuf::from(
            &config.storage.fold_path,
        )));
        let content_resolver = Arc::new(ContentResolverService::new(
            db.clone(),
            meta_storage.clone(),
        ));
        let fold_storage = Arc::new(FoldStorageService::new());

        // Initialize high-level services with agentic memory
        let memory = MemoryService::new(
            db.clone(),
            qdrant.clone(),
            embeddings.clone(),
            llm.clone(),
            fold_storage.clone(),
        );

        let project = ProjectService::new(db.clone(), qdrant.clone(), embeddings.clone());

        // Initialize git service (fold/ auto-commit disabled, kept for API compatibility)
        let git_service = Arc::new(GitService::new(
            db.clone(),
            memory.clone(),
            fold_storage.clone(),
            qdrant.clone(),
            embeddings.clone(),
        ));

        // Initialize indexer (no longer wired to git service)
        let indexer = IndexerService::new(memory.clone(), llm.clone())
            .with_job_logging(db.clone())
            .with_guard(index_guard.clone());

        let graph = GraphService::new(db.clone());

        let linker = Arc::new(LinkerService::new(
            db.clone(),
            memory.clone(),
            llm.clone(),
            qdrant.clone(),
            embeddings.clone(),
        ));

        // Wire up linker to indexer for holographic auto-linking
        let mut indexer = indexer;
        indexer.set_linker(linker.clone());
        indexer.set_concurrency_limit(config.indexing.concurrency_limit);

        let auth = AuthService::new(db.clone(), config.auth.clone());

        Ok(Self {
            db,
            qdrant,
            embeddings,
            llm,
            github,
            gitlab,
            git_local,
            git_service,
            providers,
            memory,
            project,
            indexer,
            graph,
            linker,
            auth,
            content_resolver,
            fold_storage,
            events,
            index_guard,
        })
    }
}
