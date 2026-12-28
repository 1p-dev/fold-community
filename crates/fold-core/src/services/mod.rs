//! Service layer for Fold.
//!
//! Contains business logic and external service integrations:
//! - Embeddings (local via fastembed)
//! - LLM (multi-provider with fallback)
//! - Qdrant (vector storage)
//! - Memory (agentic memory with LLM-powered evolution)
//! - FoldStorage (hash-based storage in fold/ directory)
//! - Project (project management)
//! - Indexer (codebase indexing)
//! - Index (SQLite index management with rebuild capability)
//! - Git (auto-commit and sync for fold/ directory)
//! - MetaStorage (filesystem-centric memory storage - legacy)
//! - ContentResolver (resolve memory content from external storage)
//! - FileSource (abstraction for file providers)
//! - GitHub/GitLab (git provider APIs)
//! - CommitIndexer (git commit → memory indexing)
//! - Graph (relationship queries)
//! - Linker (auto-linking)
//! - Auth (OIDC flows)
//! - AttachmentStorage (content-addressed file storage)

mod attachment_storage;
mod auth;
mod claudecode;
mod commit_indexer;
mod content_resolver;
pub mod decay;
mod embeddings_bridge;
mod event_broadcaster;
pub mod events;
pub mod file_source;
mod file_watcher;
pub mod fold_storage;
mod git;
mod git_local;
mod github;
mod gitlab;
pub mod graph;
mod index;
mod index_guard;
mod indexer;
mod job_worker;
mod linker;
mod llm;
pub mod markdown;
// pub(crate) so the marker-durability tests in db/index_health.rs can
// exercise insert_memory_row, the upsert every marker resolution rides on.
pub(crate) mod memory;
mod meta_storage;
mod metadata_sync;
mod permissions;
mod pr_indexer;
mod project;
mod sse_tracing_layer;
mod token_usage;

pub use auth::AuthService;
pub use claudecode::{ClaudeCodeInfo, ClaudeCodeService};
pub use commit_indexer::{CommitIndexResult, CommitIndexerService};
pub use content_resolver::ContentResolverService;
pub use embeddings_bridge::EmbeddingService;
pub use event_broadcaster::{EventBroadcaster, SharedEventBroadcaster};
pub use file_source::{FileSourceProvider, ProviderRegistry};
pub use file_watcher::FileWatcher;
pub use fold_chunker::{ChunkStrategy, ChunkerConfig, ChunkerService, CodeChunk};
pub use fold_embeddings::{
    default_dimension, default_endpoint, default_model, EmbeddingCallbacks, EmbeddingConfig,
    EmbeddingProviderConfig, Error as EmbeddingError, NoOpCallbacks, RuntimeEmbeddingProvider,
};
pub use fold_qdrant::{CollectionInfo, QdrantService, SearchFilter, VectorSearchResult};
pub use fold_storage::{
    storage_error_to_error, storage_memory_to_memory, FoldStorageExt, FoldStorageService,
    MemoryData, MemoryFrontmatter, StorageMemory,
};
pub use git::GitService;
pub use git_local::GitLocalService;
pub use github::{
    check_account_provider, get_token_for_provider, get_valid_token, get_valid_token_with_config,
    refresh_github_token, GitHubCommit, GitHubFile, GitHubPullRequestBranch, GitHubPullRequestInfo,
    GitHubService, GitHubUser,
};
pub use gitlab::GitLabService;
pub use graph::GraphService;
pub use index_guard::{
    EmbeddingReadiness, GuardRefusalStatus, GuardRequest, GuardVerdict, IndexGuard, IndexPath,
    ProviderNeeds, RefusalCode, RefusalReason, ScopeEstimate, WorkOrigin,
    SELF_INITIATED_REEMBED_BOUND, UNKNOWN_SCOPE,
};
pub use indexer::{
    format_rebuild_requested, FileIndexError, FileTurn, IndexJobCheckpoint, IndexResult,
    IndexerService, ProgressCallback, StoredFileRules, StoredPathVerdict, INDEX_FORMAT_VERSION,
    MAX_FILE_ERROR_DETAILS,
};
pub use job_worker::{JobWorker, JobWorkerHandle};
pub use linker::LinkerService;
pub use llm::{LlmDeferralInfo, LlmRoute, LlmService};
pub use memory::{MemorySearchFilters, MemoryService};
pub use meta_storage::MetaStorageService;
pub use metadata_sync::MetadataSyncService;
pub use permissions::{PermissionService, ProjectAccess};
pub use pr_indexer::{PrIndexOutcome, PrIndexerService};
pub use project::ProjectService;
pub use sse_tracing_layer::SseTracingLayer;
