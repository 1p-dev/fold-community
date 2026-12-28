//! Indexer service for codebase indexing.
//!
//! Scans project directories, detects languages, and indexes source files
//! with LLM-generated summaries. Summaries are written to fold/a/b/hash.md
//! using hash-based storage for deduplication.
//!
//! Also extracts semantic chunks (functions, classes, sections) using tree-sitter
//! AST parsing for code and text-splitter for prose. Each chunk becomes its own
//! Memory with the same file_path as the source file, enabling fine-grained search.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use futures::stream::{self, StreamExt, TryStreamExt};
use sha2::{Digest, Sha256};
use tokio::fs;
use tracing::{debug, info, warn};

// ---------------------------------------------------------------------------
// Process memory profiling (zero dependencies)
// ---------------------------------------------------------------------------

/// Read the current process RSS (Resident Set Size) in megabytes.
#[cfg(windows)]
fn process_memory_mb() -> Option<f64> {
    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(
            process: isize,
            ppsmemcounters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    unsafe {
        let mut counters = std::mem::MaybeUninit::<ProcessMemoryCounters>::zeroed().assume_init();
        counters.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
        let result = K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb);
        if result != 0 {
            Some(counters.working_set_size as f64 / (1024.0 * 1024.0))
        } else {
            None
        }
    }
}

#[cfg(not(windows))]
fn process_memory_mb() -> Option<f64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|line| line.split_whitespace().nth(1)?.parse::<f64>().ok())
                .map(|kb| kb / 1024.0)
        })
}

/// Format RSS for log output, e.g. "142.3 MB".
fn rss_label() -> String {
    process_memory_mb()
        .map(|mb| format!("{:.1} MB", mb))
        .unwrap_or_else(|| "? MB".to_string())
}

use crate::db::{DbPool, LogLevel};
use crate::error::{Error, Result};
use crate::models::{MemoryCreate, MemorySource, MemoryType, Project};

use super::{
    ChunkerService, FoldStorageService, IndexGuard, LinkerService, LlmRoute, LlmService,
    MemoryService,
};

/// The size cap Fold shipped with before it became configurable (#43).
///
/// No longer enforced — `crate::config::effective_max_file_bytes` (given
/// the project's `max_file_bytes`) is. It stays as the threshold for "this
/// file is big enough that its cost is worth stating up front", so raising
/// the cap tells you what you bought.
pub const LEGACY_MAX_FILE_SIZE: u64 = 2_000_000;

/// The chunk count and summariser input a file of `bytes` implies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IndexCostEstimate {
    /// Chunks the file will be cut into.
    pub chunks: u64,
    /// Prompt tokens those chunks will be summarised with. Input only:
    /// completions are a few hundred tokens per chunk on top.
    pub summary_input_tokens: u64,
}

/// Estimate what summarising a file of `bytes` will cost, before spending it.
///
/// Size-only, so it never reads the file. `chunks` is the fewest sections the
/// file can be cut into: none holds more than the section budget of its
/// language, and since cuts fall where the text allows, real sections are
/// smaller and there can be up to about three times as many.
///
/// `summary_input_tokens` does not depend on where the cuts fall: sections
/// never overlap, so the summariser reads the file once. Tokens use the
/// conventional four-bytes-a-token ratio.
pub fn estimate_index_cost(bytes: u64, language: &str) -> IndexCostEstimate {
    let budget =
        ChunkerService::with_config(configured_chunker_config()).section_budget(language) as u64;
    IndexCostEstimate {
        chunks: bytes.div_ceil(budget).max(1),
        summary_input_tokens: bytes.div_ceil(4),
    }
}

/// A file large enough that the cost of indexing it is worth stating.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LargeFileCost {
    /// Path relative to the project root.
    pub path: String,
    pub bytes: u64,
    /// Chunk estimate (see [`estimate_index_cost`] for its error direction).
    pub chunks: u64,
    pub summary_input_tokens: u64,
    /// Set after the walk: true only when this pass actually indexed the
    /// file. The pricing list is built before change detection runs, so an
    /// unchanged file is priced but never read; the completion log must not
    /// claim it was indexed (#43).
    #[serde(default)]
    pub indexed: bool,
}

/// Price every file in the walk that is over [`LEGACY_MAX_FILE_SIZE`] and
/// within `max_file_bytes`, largest first.
///
/// One `stat` per file in the walk and no reads at all, so even a few
/// hundred megabytes of exports cost microseconds against a pass that runs
/// for minutes. Files the cap still rejects are left out — they are not
/// about to be paid for; they get a `file_too_large` marker instead.
async fn large_file_costs(
    files: &[PathBuf],
    root: &Path,
    max_file_bytes: u64,
) -> Vec<LargeFileCost> {
    let mut costs = Vec::new();
    for path in files {
        let Ok(metadata) = fs::metadata(path).await else {
            continue;
        };
        let bytes = metadata.len();
        if bytes <= LEGACY_MAX_FILE_SIZE || bytes > max_file_bytes {
            continue;
        }
        let rel_path = IndexerService::relative_path(root, path);
        let estimate = estimate_index_cost(bytes, &IndexerService::detect_language(&rel_path));
        costs.push(LargeFileCost {
            path: rel_path,
            bytes,
            chunks: estimate.chunks,
            summary_input_tokens: estimate.summary_input_tokens,
            indexed: false,
        });
    }
    costs.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    costs
}

/// Which stage of indexing a failure came from, for an `index_failed`
/// marker's metadata.
///
/// The skip *reason* stays a single `index_failed` — one row state, one
/// entry in the stats breakdown — while this narrows it enough for an
/// operator to know whether to look at the summariser or the embedder.
fn failure_stage(error: &Error) -> &'static str {
    match error {
        Error::Llm(_) | Error::LlmUnavailable(_) => "summary",
        Error::Embedding(_) | Error::EmbeddingUnavailable(_) => "embedding",
        Error::VectorStore(_) => "vector_store",
        Error::Database(_) => "storage",
        _ => "other",
    }
}

/// Maximum input tokens the embedding provider accepts for one text.
///
/// 8,192 is the limit of OpenAI's `text-embedding-3-*` models — the family
/// behind the production rejections in issue #53 — and a common ceiling
/// elsewhere. The indexer cannot know which provider in the fallback chain
/// will serve a request, and the provider config carries no per-model
/// input limit today, so this stays one conservative constant rather than
/// new config surface; a provider with a larger window merely receives
/// slightly shorter embedding texts.
const EMBED_INPUT_TOKEN_LIMIT: usize = 8_192;

/// Byte budget for one embedding input: a conservative estimate of
/// 1.5 bytes per token (`EMBED_INPUT_TOKEN_LIMIT * 3 / 2` = 12,288 bytes).
///
/// The ratio comes from the failing production content, not the usual
/// 3-4 bytes-per-token prose heuristics: the issue #53 tenant's dense
/// markdown tables, JSON and code passed 8,192 tokens within a 16,000-byte
/// chunk plus a short summary — under 2 bytes per token — so 2 is the
/// observed edge, not a safe margin. 1.5 keeps punctuation-dense text
/// inside the limit and leaves headroom for the metadata lines
/// `build_embedding_text` appends (title, context), while still letting
/// three quarters of a maximal 16,000-byte chunk reach the vector.
pub(crate) const EMBED_INPUT_BYTE_BUDGET: usize = EMBED_INPUT_TOKEN_LIMIT / 2 * 3;

/// Upper bound in bytes on a whole embedding input: the bounded text plus
/// the context, keyword, tag and title lines `build_embedding_text` joins
/// after it. Those lines are normally a few hundred bytes, so ordinary
/// inputs never reach it; it stops an oversized title or keyword list (an
/// LLM that echoes a chunk back as its title) carrying an input past any
/// budget. 4 KiB of headroom over the text budget.
pub(crate) const EMBED_JOINED_BYTE_BUDGET: usize = EMBED_INPUT_BYTE_BUDGET + 4_096;

/// Largest index not exceeding `index` that lies on a UTF-8 character
/// boundary of `s`. (Mirror of the private helpers in llm.rs/memory.rs.)
fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Bound one chunk's embedding text to the provider input budget (#53).
///
/// Preference order: chunk plus summary (the normal, most searchable
/// input); the chunk alone when the pair would overflow; a UTF-8-safe
/// prefix of the chunk when even the chunk alone would. Truncation only
/// affects the embedded text — the stored memory content is untouched,
/// and a shortened embedding still lands the chunk in search.
///
/// Returns the text and whether anything was dropped, so the caller can
/// record that bounding kicked in.
///
/// The in-place heal calls this same function, so a healed row is sent
/// exactly what a fresh index of its file sends.
pub(crate) fn bounded_embedding_text(chunk: &str, summary: &str, budget: usize) -> (String, bool) {
    let combined_len = if summary.is_empty() {
        chunk.len()
    } else {
        chunk.len() + 2 + summary.len()
    };
    if combined_len <= budget {
        let text = if summary.is_empty() {
            chunk.to_string()
        } else {
            format!("{}\n\n{}", chunk, summary)
        };
        return (text, false);
    }
    if chunk.len() <= budget {
        return (chunk.to_string(), true);
    }
    (
        chunk[..floor_char_boundary(chunk, budget)].to_string(),
        true,
    )
}

/// Seconds and nanoseconds since the Unix epoch for a file's mtime, or
/// `(0, 0)` when the platform or filesystem does not report one. Only ever
/// compared with itself, as part of a synthetic stat hash standing in for
/// unread content.
fn file_mtime_secs_nanos(metadata: &std::fs::Metadata) -> (i64, u32) {
    match metadata.modified() {
        Ok(t) => match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => {
                let d = e.duration();
                (-(d.as_secs() as i64), d.subsec_nanos())
            }
        },
        Err(_) => (0, 0),
    }
}

/// Seconds since the Unix epoch for a file's mtime, or 0 when the platform
/// or filesystem does not report one. Only ever compared with itself, as
/// part of the synthetic hash standing in for unread content.
fn file_mtime_secs(metadata: &std::fs::Metadata) -> i64 {
    file_mtime_secs_nanos(metadata).0
}

/// True for filesystem errors that mean this file cannot be opened or read
/// as things stand and will not heal on its own (permission denied / EACCES
/// / EPERM, or unsupported filesystem objects). Transient server or race
/// errors (not found, interrupted, too many open files, I/O errors) stay
/// ordinary failures so they are retried.
fn is_unreadable_io_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
    )
}

/// Process UID/GID/supplementary-groups string read once from
/// `/proc/self/status` on Unix (empty on platforms without procfs).
///
/// Folded into `unreadable` fingerprints so changing the Fold container's own
/// UID/GID or group membership invalidates settled `unreadable` markers on
/// the next pass even though file inode metadata did not change.
#[cfg(unix)]
fn process_unix_identity() -> &'static str {
    static IDENTITY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    IDENTITY.get_or_init(|| {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .map(|status| {
                status
                    .lines()
                    .filter(|l| {
                        l.starts_with("Uid:")
                            || l.starts_with("Gid:")
                            || l.starts_with("Groups:")
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
    })
}

/// Unix-specific inode and process fields included in an `unreadable` marker's
/// synthetic fingerprint.
#[derive(Debug, Clone, Copy)]
struct UnixStatFingerprint<'a> {
    mode: u32,
    uid: u32,
    gid: u32,
    ctime_secs: i64,
    ctime_nanos: i64,
    process_identity: &'a str,
}

/// Format the error text stored on an `unreadable` marker. Uses the
/// project-relative path (never the server's absolute filesystem path) and
/// bounds the stored length to 500 characters, matching `mark_file_failed`.
fn unreadable_error_message(op: &str, rel_path: &str, err: &std::io::Error) -> String {
    format!("Failed to {op} {rel_path}: {err}")
        .chars()
        .take(500)
        .collect()
}

/// Version of the indexing format (chunking strategy + summary style).
/// Stamped into every file-source memory's metadata. Files stamped with an
/// OLDER version re-index on their project's next full pass even when their
/// content hash is unchanged. Memories without a stamp (pre-versioning)
/// count as CURRENT so existing indexes stay intact; stamp them with an old
/// value (e.g. 0) to deliberately trigger a rebuild for one project.
///
/// - 1: chunks of up to 16,000 bytes, by parsed nodes, headings or lines.
/// - 2: sections that are each embedded whole (`ChunkerService::sections`).
pub const INDEX_FORMAT_VERSION: u32 = 2;

/// The first format cut by `ChunkerService::sections`.
const SECTIONS_FORMAT_VERSION: u32 = 2;

/// Whether a row's text came from `ChunkerService::sections`, by the
/// `index_version` it was stored with. Rows without one are older.
pub(crate) fn is_cut_into_sections(stored_version: Option<u32>) -> bool {
    stored_version.is_some_and(|version| version >= SECTIONS_FORMAT_VERSION)
}

/// A file at most this big gets its links from similarity and paths alone.
/// Asking the LLM for more costs a call a file, which used to be made only
/// for files too big for one chunk; sections are smaller than chunks were, so
/// without this limit most files would pay it.
const LLM_LINK_MIN_FILE_BYTES: usize = 16_000;

/// Metadata key on a section row: the SHA-256 of the source text its summary
/// was made from (the row's own `content_hash` metadata is the whole file's).
/// Rows stored before it existed have none, so the first edit of such a file
/// summarises it whole and later ones do not.
pub(crate) const SECTION_HASH_KEY: &str = "section_hash";

/// True only for an explicit operator request to rebuild an unchanged file:
/// its `index_version` stamped 0. Any real version (older or newer) and an
/// unstamped row count as current, so bumping [`INDEX_FORMAT_VERSION`] can
/// never re-summarise a fleet on upgrade (policy: rebuilds are opt-in, see
/// concepts/decisions/force-reindex.md and issue #42).
pub fn format_rebuild_requested(stored_version: Option<u32>) -> bool {
    stored_version == Some(0)
}

/// Language detection by extension
const LANGUAGE_MAP: &[(&str, &str)] = &[
    // Systems languages
    (".rs", "rust"),
    (".c", "c"),
    (".h", "c"),
    (".cpp", "cpp"),
    (".cc", "cpp"),
    (".cxx", "cpp"),
    (".hpp", "cpp"),
    (".hxx", "cpp"),
    (".zig", "zig"),
    // JVM languages
    (".java", "java"),
    (".kt", "kotlin"),
    (".kts", "kotlin"),
    (".scala", "scala"),
    (".sc", "scala"),
    // .NET languages
    (".cs", "csharp"),
    (".fs", "fsharp"),
    (".vb", "vb"),
    // Scripting languages
    (".py", "python"),
    (".pyi", "python"),
    (".rb", "ruby"),
    (".php", "php"),
    (".lua", "lua"),
    (".ex", "elixir"),
    (".exs", "elixir"),
    (".erl", "erlang"),
    (".sh", "bash"),
    (".bash", "bash"),
    (".zsh", "zsh"),
    (".fish", "fish"),
    (".pl", "perl"),
    (".pm", "perl"),
    // Web languages
    (".js", "javascript"),
    (".mjs", "javascript"),
    (".cjs", "javascript"),
    (".jsx", "jsx"),
    (".ts", "typescript"),
    (".mts", "typescript"),
    (".cts", "typescript"),
    (".tsx", "tsx"),
    (".html", "html"),
    (".htm", "html"),
    (".css", "css"),
    (".scss", "scss"),
    (".sass", "sass"),
    (".less", "less"),
    (".vue", "vue"),
    (".svelte", "svelte"),
    // Mobile languages
    (".swift", "swift"),
    (".m", "objc"),
    (".mm", "objcpp"),
    // Other languages
    (".go", "go"),
    (".r", "r"),
    (".R", "r"),
    (".jl", "julia"),
    (".clj", "clojure"),
    (".cljs", "clojure"),
    (".hs", "haskell"),
    (".ml", "ocaml"),
    (".mli", "ocaml"),
    (".dart", "dart"),
    (".groovy", "groovy"),
    (".gradle", "groovy"),
    // Data/config formats
    (".json", "json"),
    (".jsonc", "json"),
    (".toml", "toml"),
    (".yaml", "yaml"),
    (".yml", "yaml"),
    (".xml", "xml"),
    (".sql", "sql"),
    (".graphql", "graphql"),
    (".gql", "graphql"),
    (".proto", "protobuf"),
    // Infrastructure
    (".dockerfile", "dockerfile"),
    (".tf", "terraform"),
    (".tfvars", "terraform"),
    (".hcl", "hcl"),
    // Documentation
    (".md", "markdown"),
    (".mdx", "markdown"),
    (".rst", "rst"),
    (".txt", "text"),
    (".log", "text"),
    (".csv", "csv"),
    (".tsv", "tsv"),
    // Config files (common names without extension detection)
    (".env", "env"),
    (".ini", "ini"),
    (".cfg", "ini"),
    (".conf", "conf"),
    (".properties", "properties"),
];

/// How long a job keeps a file slot before it offers it to the jobs waiting.
///
/// The slot queue is first come, first served, so giving a slot back after
/// every file would make jobs alternate file by file. That is only fair when
/// files cost the same: a job skipping thousands of unchanged files would wait
/// for one of another job's slow files before each skip, and look stuck for
/// hours. A turn measured in time lets it skip as many as fit.
const FILE_TURN: std::time::Duration = std::time::Duration::from_secs(10);

/// A file slot a job keeps from one file to the next, until its turn is spent
/// (see [`IndexerService::index_file_in_turn`]). Dropping it frees the slot.
#[derive(Default)]
pub struct FileTurn {
    held: Option<(tokio::sync::OwnedSemaphorePermit, std::time::Instant)>,
}

/// Service for indexing codebases into memories.
#[derive(Clone)]
pub struct IndexerService {
    memory_service: MemoryService,
    llm: Arc<LlmService>,
    fold_storage: Arc<FoldStorageService>,
    linker: Option<Arc<LinkerService>>,
    file_hashes: Arc<tokio::sync::RwLock<HashMap<String, HashMap<String, String>>>>,
    /// Per-job scheduling window. Retries may lower this without changing the
    /// process-wide file limit.
    concurrency_limit: usize,
    /// Process-wide file indexing slots, shared by all project jobs.
    file_slots: Arc<tokio::sync::Semaphore>,
    /// How long one turn on a file slot lasts. [`FILE_TURN`] outside tests.
    file_turn: std::time::Duration,
    /// Process-wide LLM summary-call slots, shared by all files and project jobs.
    summary_slots: Arc<tokio::sync::Semaphore>,
    /// Chunker service for extracting semantic code chunks
    chunker: Arc<ChunkerService>,
    /// Shared slowdown state for LLM error bursts
    throttle: Arc<LlmThrottle>,
    /// Pool used only to write job log lines. Optional so tests can build
    /// an indexer without one; logging is best-effort either way.
    job_log_db: Option<DbPool>,
    /// Shared index guard so the summariser gate sees cached probe failures
    /// before spending a provider call.
    guard: Option<IndexGuard>,
    /// Counts `File::open` attempts in tests so we can prove unchanged
    /// `unreadable` files are skipped without re-opening them on later passes.
    #[cfg(test)]
    open_attempts: Arc<AtomicUsize>,
}

/// Progress callback for indexing
pub type ProgressCallback = Box<dyn Fn(usize, usize, &str) + Send + Sync>;

/// Cancellation flag — set to `true` to stop indexing early.
pub type CancellationFlag = Arc<std::sync::atomic::AtomicBool>;

/// Durable per-job file checkpoint used by force reindex resumptions.
#[derive(Clone)]
pub struct IndexJobCheckpoint {
    db: DbPool,
    job_id: String,
}

impl IndexJobCheckpoint {
    pub fn new(db: DbPool, job_id: impl Into<String>) -> Self {
        Self {
            db,
            job_id: job_id.into(),
        }
    }
}

/// Cap on per-file failure details retained per pass. `errors` keeps the
/// full count; only the first failures carry a path and message, so a
/// multi-thousand-file failure burst cannot flood the job log.
pub const MAX_FILE_ERROR_DETAILS: usize = 50;

/// A single file that failed to index, with the reason.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FileIndexError {
    /// Path relative to the project root.
    pub path: String,
    pub error: String,
}

/// The rules a stored file row must still meet to be returned.
///
/// They are the ones the indexer applies before it reads a file: a project
/// root outside the system directories, a plain relative path, the
/// project's include and exclude patterns, and no `.foldignore` marker on
/// the way. Every read that returns memory content leaves out a row they
/// do not admit; the startup prune and the orphan cleanup of every full
/// pass delete the ones refused for safety (see [`StoredPathVerdict`]).
/// Only index rows (`source = 'file'`) are judged; agent and git rows hold
/// no file's content.
#[derive(Debug, Clone)]
pub struct StoredFileRules {
    root: PathBuf,
    include: Vec<String>,
    exclude: Vec<String>,
    /// The root, as stored or resolved through links, is in, at or above a
    /// system directory: every row of the project is refused.
    root_in_system_dir: bool,
}

/// What [`StoredFileRules`] say of one stored path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredPathVerdict {
    /// The index may hold a file at this path.
    Admitted,
    /// Only the path's form is wrong (`./a.rs`, `src\a.rs`, `a//b.rs`, or
    /// one with no plain form at all): the file it names is not one the
    /// rules refuse. The row is left out of reads but never deleted; the
    /// next full pass indexes the file under its plain path and removes
    /// this row as an orphan.
    MisshapenOnly,
    /// Refused for safety: the project is rooted in a system directory, or
    /// the file the path names is excluded by the patterns or sits under a
    /// `.foldignore`. Left out of reads and deleted by the prune.
    Refused,
}

impl StoredFileRules {
    /// The rules of one project, from its stored settings.
    pub fn for_project(project: &crate::db::Project) -> Self {
        let root = PathBuf::from(&project.root_path);
        let root_in_system_dir = IndexerService::overlaps_system_dir(&root)
            || std::fs::canonicalize(&root)
                .is_ok_and(|canonical| IndexerService::overlaps_system_dir(&canonical));
        Self {
            root,
            include: project.index_patterns_vec(),
            exclude: project.effective_ignore_patterns(),
            root_in_system_dir,
        }
    }

    /// Judge one stored path. A misshapen path is judged by the plain path
    /// it names (backslashes as separators, `.` and empty segments dropped,
    /// `..` applied), so `./.env` is refused like `.env`.
    pub async fn verdict(&self, file_path: &str) -> StoredPathVerdict {
        if self.root_in_system_dir {
            return StoredPathVerdict::Refused;
        }
        let plain = IndexerService::is_plain_relative_path(file_path);
        let named = if plain {
            Some(file_path.to_string())
        } else {
            Self::plain_form(file_path)
        };
        if let Some(named) = named {
            if IndexerService::is_path_excluded(&named, &self.include, &self.exclude)
                || IndexerService::is_under_foldignore(&self.root, &named).await
            {
                return StoredPathVerdict::Refused;
            }
        }
        if plain {
            StoredPathVerdict::Admitted
        } else {
            StoredPathVerdict::MisshapenOnly
        }
    }

    /// The plain relative form of a misshapen stored path, or None for an
    /// absolute path or one that climbs above the root.
    fn plain_form(file_path: &str) -> Option<String> {
        let path = file_path.replace('\\', "/");
        if path.starts_with('/') || path.as_bytes().get(1) == Some(&b':') {
            return None;
        }
        let mut parts: Vec<&str> = Vec::new();
        for segment in path.split('/') {
            match segment {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                name => parts.push(name),
            }
        }
        (!parts.is_empty()).then(|| parts.join("/"))
    }

    /// True when the index may hold a file at `file_path`.
    pub async fn admits_path(&self, file_path: &str) -> bool {
        self.verdict(file_path).await == StoredPathVerdict::Admitted
    }

    /// True when a row with this source and path may be returned.
    pub async fn admits_row(&self, source: Option<&str>, file_path: Option<&str>) -> bool {
        match (source, file_path) {
            (Some("file"), Some(path)) => self.admits_path(path).await,
            _ => true,
        }
    }

    /// Keep only the items whose row the rules admit; `row` names an
    /// item's source and file path.
    pub async fn retain<T>(
        &self,
        items: &mut Vec<T>,
        row: impl Fn(&T) -> (Option<&str>, Option<&str>),
    ) {
        let mut keep = Vec::with_capacity(items.len());
        for item in items.iter() {
            let (source, file_path) = row(item);
            keep.push(self.admits_row(source, file_path).await);
        }
        let mut keep = keep.into_iter();
        items.retain(|_| keep.next().unwrap_or(false));
    }
}

/// Result of indexing operation
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct IndexResult {
    pub total_files: usize,
    pub indexed_files: usize,
    pub skipped_files: usize,
    pub errors: usize,
    /// File paths whose memories were removed because the file no longer
    /// exists in the walk (deleted, renamed, or newly excluded).
    pub orphans_removed: usize,
    pub duration_seconds: f64,
    /// First [`MAX_FILE_ERROR_DETAILS`] per-file failures.
    #[serde(default)]
    pub error_details: Vec<FileIndexError>,
    /// Of `errors`, how many were on files that already carried an
    /// `index_failed` marker before this pass began (issue #48): the
    /// failure was recorded by a previous job, not discovered now. The
    /// snapshot is taken before the walk starts, so markers this pass
    /// writes itself never count.
    #[serde(default)]
    pub errors_previously_known: usize,
    /// Files over [`LEGACY_MAX_FILE_SIZE`] that this pass was willing to
    /// index, with what each one costs to summarise. Recorded on the job so
    /// whoever raised the cap can see what they bought (#43).
    #[serde(default)]
    pub large_files: Vec<LargeFileCost>,
    /// Files whose LLM summaries were reused across projects.
    #[serde(default)]
    pub summary_reuse_hits: usize,
    /// Files that missed reuse and called the LLM.
    #[serde(default)]
    pub summary_reuse_misses: usize,
}

/// Counters one index pass shares across its concurrent files.
#[derive(Default)]
struct PassCounters {
    /// Summary reuse hits and misses.
    hits: AtomicUsize,
    misses: AtomicUsize,
    /// Sections of changed files that kept their summary because their
    /// source text is unchanged, and sections sent to the LLM.
    sections_kept: AtomicUsize,
    sections_summarised: AtomicUsize,
    /// Files over the size cap whose indexed memories were kept because
    /// the file is unchanged.
    over_cap_kept: AtomicUsize,
    /// Files over the size cap recorded as skipped: new, changed, or
    /// already a `file_too_large` marker.
    over_cap_skipped: AtomicUsize,
}

impl IndexResult {
    /// True when at least one file needed indexing and every one failed.
    /// Skipped (unchanged) files do not count as attempts.
    pub fn all_attempted_failed(&self) -> bool {
        self.errors > 0 && self.indexed_files == 0
    }

    /// True when every error this pass recorded was on a file that
    /// already carried a current `index_failed` marker before the pass
    /// began (issue #48).
    pub fn only_known_failures(&self) -> bool {
        self.errors > 0 && self.errors_previously_known >= self.errors
    }

    /// Whether the pass outcome should fail the job (issue #48).
    ///
    /// The all-attempted-failed rule exists so a pass where every file
    /// that needed indexing failed does not read as success with a null
    /// error. But when each of those failures was already recorded by a
    /// previous job (a current `index_failed` marker predates this
    /// pass), a job-level error only re-buys the same LLM work on every
    /// retry without adding information: the per-file records already
    /// carry the failure and keep the health verdict degraded. Such a
    /// pass completes with its failed counts instead. A new failure, or
    /// a previously clean file starting to fail, still trips the rule.
    pub fn errors_should_fail_job(&self) -> bool {
        self.all_attempted_failed() && !self.only_known_failures()
    }

    /// Per-file diagnostic lines for the job log: one line per captured
    /// failure, plus a trailing note when the capture cap truncated.
    pub fn error_log_lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .error_details
            .iter()
            .map(|d| format!("Failed to index {}: {}", d.path, d.error))
            .collect();
        let suppressed = self.errors.saturating_sub(self.error_details.len());
        if suppressed > 0 {
            lines.push(format!(
                "{} further file failures not shown (first {} logged; see server logs for the rest)",
                suppressed,
                self.error_details.len()
            ));
        }
        lines
    }

    /// Error message for a pass where every attempted file failed.
    pub fn all_failed_error(&self) -> String {
        match self.error_details.first() {
            Some(d) => format!(
                "All {} files that needed indexing failed; first error: {}: {}",
                self.errors, d.path, d.error
            ),
            None => format!("All {} files that needed indexing failed", self.errors),
        }
    }
}

/// Resolved dates for a file from git, LLM, and filesystem sources.
struct ResolvedDates {
    created_at: Option<DateTime<Utc>>,
    updated_at: Option<DateTime<Utc>>,
}

/// Slowdown mode: when LLM failures burst (SLOWDOWN_ERROR_THRESHOLD within
/// SLOWDOWN_ERROR_WINDOW_SECS), pause indexing briefly and then run at half
/// speed for a while, giving a struggling provider breathing room instead
/// of sustained full pressure. Re-trips (extending) if errors continue.
const SLOWDOWN_ERROR_THRESHOLD: usize = 5;
const SLOWDOWN_ERROR_WINDOW_SECS: u64 = 60;
const SLOWDOWN_PAUSE_SECS: u64 = 60;
const SLOWDOWN_HALF_SPEED_SECS: u64 = 600;

/// Shared throttle state across all clones of the indexer (the provider is
/// a global resource, so concurrent jobs share one slowdown).
#[derive(Default)]
struct LlmThrottle {
    /// Timestamps of recent LLM failures (sliding window)
    recent_errors: std::sync::Mutex<std::collections::VecDeque<std::time::Instant>>,
    /// All LLM-bound work waits until this instant
    paused_until: std::sync::Mutex<Option<std::time::Instant>>,
    /// Half-speed mode is active until this instant
    slow_until: std::sync::Mutex<Option<std::time::Instant>>,
}

/// Chunker settings taken from the server config.
///
/// Only the byte ceiling is configurable, and for sections only downwards;
/// line and AST sizing stay at the chunker's own defaults. The in-place heal
/// re-cuts files with these same settings to find each chunk row's text.
pub(crate) fn configured_chunker_config() -> fold_chunker::ChunkerConfig {
    fold_chunker::ChunkerConfig {
        max_chunk_bytes: crate::config::config().indexing.max_chunk_bytes,
        ..Default::default()
    }
}

impl IndexerService {
    fn configured_concurrency_limits(llm: &LlmService) -> (usize, usize) {
        let indexing = &crate::config::config().indexing;
        (
            indexing.concurrency_limit.max(1),
            indexing.effective_chunk_summary_concurrency(llm.all_providers_local()),
        )
    }

    /// Create a new indexer service.
    pub fn new(memory_service: MemoryService, llm: Arc<LlmService>) -> Self {
        let (file_limit, summary_limit) = Self::configured_concurrency_limits(&llm);
        Self {
            memory_service,
            llm,
            fold_storage: Arc::new(FoldStorageService::new()),
            linker: None,
            file_hashes: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            concurrency_limit: file_limit,
            file_slots: Arc::new(tokio::sync::Semaphore::new(file_limit)),
            file_turn: FILE_TURN,
            summary_slots: Arc::new(tokio::sync::Semaphore::new(summary_limit)),
            chunker: Arc::new(ChunkerService::with_config(configured_chunker_config())),
            throttle: Arc::new(LlmThrottle::default()),
            job_log_db: None,
            guard: None,
            #[cfg(test)]
            open_attempts: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Create a new indexer service with a specific fold storage service.
    pub fn with_fold_storage(
        memory_service: MemoryService,
        llm: Arc<LlmService>,
        fold_storage: Arc<FoldStorageService>,
    ) -> Self {
        let (file_limit, summary_limit) = Self::configured_concurrency_limits(&llm);
        Self {
            memory_service,
            llm,
            fold_storage,
            linker: None,
            file_hashes: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            concurrency_limit: file_limit,
            file_slots: Arc::new(tokio::sync::Semaphore::new(file_limit)),
            file_turn: FILE_TURN,
            summary_slots: Arc::new(tokio::sync::Semaphore::new(summary_limit)),
            chunker: Arc::new(ChunkerService::with_config(configured_chunker_config())),
            throttle: Arc::new(LlmThrottle::default()),
            job_log_db: None,
            guard: None,
            #[cfg(test)]
            open_attempts: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Let the indexer write job log lines.
    ///
    /// Without a pool the indexer still logs through `tracing`; with one,
    /// per-job notices (the large-file bill, for instance) also reach
    /// `GET /jobs/:id/logs`, where an operator will actually look.
    pub fn with_job_logging(mut self, db: DbPool) -> Self {
        self.job_log_db = Some(db);
        self
    }

    /// Attach the shared [`IndexGuard`] so LLM-needing files see cached
    /// probe failures immediately without issuing extra provider calls.
    pub fn with_guard(mut self, guard: IndexGuard) -> Self {
        self.guard = Some(guard);
        self
    }

    /// Best-effort job log line. A logging failure must never fail a pass.
    async fn log_to_job(&self, job_id: &str, level: LogLevel, message: &str) {
        let Some(db) = self.job_log_db.as_ref() else {
            return;
        };
        if let Err(e) = crate::db::create_job_log(
            db,
            crate::db::CreateJobLog {
                job_id: job_id.to_string(),
                level,
                message: message.to_string(),
                metadata: None,
            },
        )
        .await
        {
            warn!(job_id, error = %e, "Failed to write job log line");
        }
    }

    /// Record an LLM failure; trip slowdown mode on a burst.
    fn record_llm_failure(&self) {
        let now = std::time::Instant::now();
        let window = std::time::Duration::from_secs(SLOWDOWN_ERROR_WINDOW_SECS);
        let trip = {
            let mut errs = self.throttle.recent_errors.lock().unwrap();
            errs.push_back(now);
            while errs
                .front()
                .is_some_and(|t| now.duration_since(*t) > window)
            {
                errs.pop_front();
            }
            if errs.len() >= SLOWDOWN_ERROR_THRESHOLD {
                let count = errs.len();
                errs.clear();
                Some(count)
            } else {
                None
            }
        };
        if let Some(count) = trip {
            *self.throttle.paused_until.lock().unwrap() =
                Some(now + std::time::Duration::from_secs(SLOWDOWN_PAUSE_SECS));
            *self.throttle.slow_until.lock().unwrap() = Some(
                now + std::time::Duration::from_secs(
                    SLOWDOWN_PAUSE_SECS + SLOWDOWN_HALF_SPEED_SECS,
                ),
            );
            warn!(
                errors_in_window = count,
                window_secs = SLOWDOWN_ERROR_WINDOW_SECS,
                pause_secs = SLOWDOWN_PAUSE_SECS,
                half_speed_secs = SLOWDOWN_HALF_SPEED_SECS,
                "SLOWDOWN: high LLM error rate — pausing, then resuming at 50% speed"
            );
        }
    }

    /// Gate before LLM-bound work: waits out a pause and reports whether
    /// half-speed mode is active. Logs once when the slowdown ends.
    async fn throttle_gate(&self) -> bool {
        let pause = *self.throttle.paused_until.lock().unwrap();
        if let Some(until) = pause {
            let now = std::time::Instant::now();
            if until > now {
                tokio::time::sleep(until - now).await;
            }
        }
        let slow = *self.throttle.slow_until.lock().unwrap();
        match slow {
            Some(until) if until > std::time::Instant::now() => true,
            Some(_) => {
                let mut s = self.throttle.slow_until.lock().unwrap();
                if s.is_some() {
                    *s = None;
                    *self.throttle.paused_until.lock().unwrap() = None;
                    info!("SLOWDOWN ended, resuming full speed");
                }
                false
            }
            None => false,
        }
    }

    /// Set the linker service for auto-linking memories.
    pub fn set_linker(&mut self, linker: Arc<LinkerService>) {
        self.linker = Some(linker);
    }

    /// Get this job's file scheduling window.
    pub fn concurrency_limit(&self) -> usize {
        self.concurrency_limit
    }

    /// Set this job's file scheduling window. The process-wide limit remains
    /// fixed so retry backoff on a clone cannot alter other active jobs.
    pub fn set_concurrency_limit(&mut self, limit: usize) {
        self.concurrency_limit = limit.max(1); // Ensure at least 1
    }

    /// Make sure `turn` holds a file slot, waiting for one if needed.
    ///
    /// A turn that still has time left keeps its slot. A spent one gives the
    /// slot back and queues again, behind every job already waiting; with
    /// nobody waiting it gets the slot straight back. A file is never
    /// interrupted, so a turn can overrun by the file it is on.
    async fn take_file_turn(&self, turn: &mut FileTurn) {
        if let Some((_, since)) = &turn.held {
            if since.elapsed() < self.file_turn {
                return;
            }
        }
        turn.held = None;
        let permit = Arc::clone(&self.file_slots)
            .acquire_owned()
            .await
            .expect("file semaphore is never closed");
        turn.held = Some((permit, std::time::Instant::now()));
    }

    /// Occupy every free file slot, as other jobs would.
    #[cfg(test)]
    pub(crate) fn occupy_file_slots(&self) -> tokio::sync::OwnedSemaphorePermit {
        Arc::clone(&self.file_slots)
            .try_acquire_many_owned(self.file_slots.available_permits() as u32)
            .expect("the free slots can be taken")
    }

    async fn acquire_summary_slot(&self) -> tokio::sync::OwnedSemaphorePermit {
        Arc::clone(&self.summary_slots)
            .acquire_owned()
            .await
            .expect("summary semaphore is never closed")
    }

    /// Detect programming language from file extension.
    pub fn detect_language(path: &str) -> String {
        let path = Path::new(path);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{}", e.to_lowercase()))
            .unwrap_or_default();

        LANGUAGE_MAP
            .iter()
            .find(|(e, _)| *e == ext)
            .map(|(_, lang)| lang.to_string())
            .unwrap_or_default()
    }

    /// Check if a path matches any of the glob patterns.
    ///
    /// User patterns match with glob's defaults, as they always have. The
    /// built-in safety patterns (`fold_models::is_safety_pattern`) never let
    /// a `*` cross a `/`, so a name pattern stays inside one path segment.
    /// The built-in secret patterns among them also match regardless of
    /// case, so `server.PEM` is caught like `server.pem`, and the
    /// environment-file ones never match a template such as `sample.env`.
    fn matches_patterns(path: &str, patterns: &[String]) -> bool {
        patterns.iter().any(|pattern| {
            let Ok(compiled) = glob::Pattern::new(pattern) else {
                return false;
            };
            let options = glob::MatchOptions {
                case_sensitive: !fold_models::is_secret_pattern(pattern),
                require_literal_separator: fold_models::is_safety_pattern(pattern),
                require_literal_leading_dot: false,
            };
            compiled.matches_with(path, options)
                && !(fold_models::is_env_file_pattern(pattern)
                    && fold_models::is_env_template(path))
        })
    }

    /// Public version of matches_patterns for use by other services (e.g. job_worker).
    pub fn matches_patterns_pub(path: &str, patterns: &[String]) -> bool {
        Self::matches_patterns(path, patterns)
    }

    /// True when a glob pattern's final path segment explicitly targets a
    /// dot-leading name (e.g. `**/.cursorrules`, `.editorconfig`, `**/.*`).
    /// Generic patterns such as `**/*` do not count, even though
    /// `glob::Pattern` with default options lets `*` match a leading dot.
    pub fn pattern_targets_dotfile(pattern: &str) -> bool {
        pattern
            .rsplit('/')
            .next()
            .is_some_and(|segment| segment.starts_with('.'))
    }

    /// Default dotfile exclusion layer (#52): the `**/.*` exclude that is
    /// merged at read time, the way safety ignores are, so existing projects
    /// with a stored `exclude: []` get it too. It is overridable, unlike
    /// safety ignores: an include pattern that explicitly targets a
    /// dot-leading name (see [`Self::pattern_targets_dotfile`]) re-admits the
    /// dotfiles it matches. A generic include such as `**/*` does not.
    ///
    /// Precedence: safety ignores are checked separately and always win, so a
    /// credential dotfile like `.env` stays blocked even when explicitly
    /// included. This function only answers whether the default layer
    /// excludes `rel_path`.
    ///
    /// `rel_path` must be relative to the project root with `/` separators,
    /// as produced by the walker, the watcher and the change-notification
    /// paths.
    pub fn is_default_dotfile_excluded(rel_path: &str, include_patterns: &[String]) -> bool {
        let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
        if !file_name.starts_with('.') {
            return false;
        }
        !include_patterns.iter().any(|pattern| {
            Self::pattern_targets_dotfile(pattern)
                && Self::matches_patterns(rel_path, std::slice::from_ref(pattern))
        })
    }

    /// True for a path in the form the indexer stores: relative to the
    /// root, forward slashes, every segment a real name (no empty, `.` or
    /// `..` segment), and no NUL or backslash.
    pub fn is_plain_relative_path(path: &str) -> bool {
        !path.is_empty()
            && !path.contains(['\0', '\\'])
            && path
                .split('/')
                .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
    }

    /// True when the patterns keep `rel_path` out of the index, decided the
    /// way the walker decides: each directory on the way down against the
    /// excludes, then the file against the excludes, the `.fold/` rule, the
    /// includes and the default dotfile layer (#52).
    ///
    /// `include` is the project's include list and `exclude` its full
    /// exclude list (safety ignores included). The indexer applies this
    /// before reading a file, and the file routes before serving one.
    pub fn is_path_excluded(rel_path: &str, include: &[String], exclude: &[String]) -> bool {
        let mut walked = rel_path
            .match_indices('/')
            .map(|(end, _)| &rel_path[..end])
            .chain(std::iter::once(rel_path));
        walked.any(|path| Self::matches_patterns(path, exclude))
            || rel_path.split('/').next() == Some(".fold")
            || !Self::matches_patterns(rel_path, include)
            || Self::is_default_dotfile_excluded(rel_path, include)
    }

    /// True when `path` is, is inside, or contains one of the kernel's
    /// views of processes, devices and system state (`/proc`, `/sys`,
    /// `/dev`). No project may be rooted there: a root of `/proc/self` would
    /// index and serve the server's own environment. `path` should have its
    /// symlinks resolved first; project creation and relocation refuse
    /// such roots, and the indexer and the file routes refuse them again
    /// on the canonical root, for projects made before that check or whose
    /// root was swapped for a link since.
    pub fn overlaps_system_dir(path: &Path) -> bool {
        ["/proc", "/sys", "/dev"].iter().any(|dir| {
            let dir = Path::new(dir);
            path.starts_with(dir) || dir.starts_with(path)
        })
    }

    /// True when `root`, or any directory between it and the file at
    /// `rel_path`, holds a `.foldignore` marker. The walker never enters
    /// such a directory and the watcher drops changes under one; the gate
    /// before every read and the file routes ask the same question here.
    /// A marker counts when it exists, as the walker and watcher test it.
    /// `rel_path` is a plain relative path under `root`.
    pub async fn is_under_foldignore(root: &Path, rel_path: &str) -> bool {
        let mut dir = root.to_path_buf();
        let mut segments: Vec<&str> = rel_path.split('/').collect();
        segments.pop(); // the file itself
        if Self::holds_foldignore(&dir).await {
            return true;
        }
        for segment in segments {
            dir.push(segment);
            if Self::holds_foldignore(&dir).await {
                return true;
            }
        }
        false
    }

    async fn holds_foldignore(dir: &Path) -> bool {
        fs::try_exists(dir.join(".foldignore"))
            .await
            .unwrap_or(false)
    }

    /// Generate a full SHA256 hash of file content for change detection.
    /// Returns the full 64-char hex hash.
    fn content_hash(content: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(content.as_bytes());
        let result = hasher.finalize();
        hex::encode(result)
    }

    /// Generate a stable memory ID from project slug and file path.
    /// This ensures the same file always maps to the same memory ID,
    /// allowing proper updates when file content changes.
    /// The ID is consistent across machines (uses slug + normalised relative path).
    pub fn path_hash(project_slug: &str, file_path: &str) -> String {
        let mut hasher = Sha256::new();
        // Normalise path separators to forward slashes for cross-platform consistency
        let normalised_path = file_path.replace('\\', "/");
        hasher.update(format!("{}/{}", project_slug, normalised_path).as_bytes());
        let result = hasher.finalize();
        let full_hash = hex::encode(result);
        // Format first 32 chars as UUID (xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx)
        format!(
            "{}-{}-{}-{}-{}",
            &full_hash[0..8],
            &full_hash[8..12],
            &full_hash[12..16],
            &full_hash[16..20],
            &full_hash[20..32]
        )
    }

    /// Index a project's codebase.
    ///
    /// `force` bypasses content-hash change detection so every file is
    /// re-summarised and re-embedded (e.g. after a chunker change).
    pub async fn index_project(
        &self,
        project: &Project,
        author: Option<&str>,
        progress: Option<ProgressCallback>,
        cancel: Option<CancellationFlag>,
        force: bool,
        job_id: &str,
        checkpoint: Option<IndexJobCheckpoint>,
    ) -> Result<IndexResult> {
        let root_path = project
            .root_path
            .as_ref()
            .ok_or_else(|| Error::Validation("Project has no root_path configured".to_string()))?;

        let root = PathBuf::from(root_path);
        if !root.exists() {
            return Err(Error::NotFound(format!(
                "Project root path does not exist: {}",
                root_path
            )));
        }
        if fs::canonicalize(&root)
            .await
            .is_ok_and(|canonical| Self::overlaps_system_dir(&canonical))
        {
            return Err(Error::Validation(format!(
                "Project root resolves into a system directory: {}",
                root_path
            )));
        }

        let start_time = Utc::now();
        let mut stats = IndexResult {
            total_files: 0,
            indexed_files: 0,
            skipped_files: 0,
            errors: 0,
            orphans_removed: 0,
            duration_seconds: 0.0,
            error_details: Vec::new(),
            errors_previously_known: 0,
            large_files: Vec::new(),
            summary_reuse_hits: 0,
            summary_reuse_misses: 0,
        };

        // Find all matching files
        let max_file_bytes = crate::config::effective_max_file_bytes(project.max_file_bytes);
        let index_patterns = project.index_patterns_vec();
        let ignore_patterns = project.effective_ignore_patterns();

        debug!(
            project = %project.slug,
            include = ?index_patterns,
            exclude_count = ignore_patterns.len(),
            root = %root.display(),
            "File discovery patterns"
        );

        let files = self
            .find_files(&root, &index_patterns, &ignore_patterns)
            .await?;

        // Normalised relative paths of every file in this walk — kept for
        // orphan cleanup after a complete pass.
        let walked_paths: std::collections::HashSet<String> = files
            .iter()
            .map(|p| {
                p.strip_prefix(&root)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();

        stats.total_files = files.len();

        // Price the expensive files before the walk starts. A file over the
        // old 2 MB cap only reaches the summariser because someone raised
        // the limit, and ask 4 of #43 is that they see the bill first, not
        // in next month's provider invoice.
        stats.large_files = large_file_costs(&files, &root, max_file_bytes).await;
        if !stats.large_files.is_empty() {
            let chunks: u64 = stats.large_files.iter().map(|f| f.chunks).sum();
            let tokens: u64 = stats
                .large_files
                .iter()
                .map(|f| f.summary_input_tokens)
                .sum();
            // Priced from size alone, before change detection: an unchanged
            // large file is counted here but skipped by the walk, and the
            // chunk figure is an approximation (short-line content runs
            // higher, prose can run lower). The token figure is what the
            // summariser bill scales with.
            let message = format!(
                "{} file(s) over {} MB will be summarised if all are new or changed: about {} chunks \
                 (content with many short lines runs higher) and about {} summariser input tokens. Largest: {}",
                stats.large_files.len(),
                LEGACY_MAX_FILE_SIZE / 1_000_000,
                chunks,
                tokens,
                stats
                    .large_files
                    .first()
                    .map(|f| format!("{} ({} bytes)", f.path, f.bytes))
                    .unwrap_or_default(),
            );
            warn!(project = %project.slug, "{}", message);
            self.log_to_job(job_id, LogLevel::Warn, &message).await;
        }

        // Resolve git dates for every file in one history walk instead of a
        // full revwalk per file (O(files x commits) otherwise). Files absent
        // from the map have no git history; per-file processing must not
        // fall back to its own walk.
        let git_dates: Option<Arc<HashMap<String, fold_git::GitFileDates>>> =
            if fold_git::GitLocalService::is_git_repo(&root) {
                let walk_start = std::time::Instant::now();
                let map =
                    fold_git::get_repo_file_dates_async(root.clone(), walked_paths.clone()).await;
                if let Some(ref map) = map {
                    debug!(
                        project = %project.slug,
                        dated_files = map.len(),
                        duration_ms = walk_start.elapsed().as_millis() as u64,
                        "Resolved git dates in a single history walk"
                    );
                }
                map.map(Arc::new)
            } else {
                None
            };

        info!(
            project = %project.slug,
            files = files.len(),
            concurrency = self.concurrency_limit,
            force,
            rss = %rss_label(),
            "MEMORY_PROFILE: index_project start"
        );

        // Paths that already carried an index_failed marker before this
        // pass started (issue #48). Snapshot taken now so failures this
        // pass writes itself never read as previously known. On a query
        // error the set is empty, which only means a pure repeat-failure
        // pass errors into retry as it always did.
        let previously_failed: Arc<std::collections::HashSet<String>> = Arc::new(
            self.memory_service
                .list_index_failed_paths(&project.id)
                .await
                .unwrap_or_else(|e| {
                    warn!(project = %project.slug, error = %e,
                        "Could not load prior index-failure markers; treating all failures as new");
                    Default::default()
                }),
        );

        // Which of the priced large files this pass actually indexes, by
        // relative path; marked onto stats.large_files after the walk.
        let large_paths: Arc<std::collections::HashSet<String>> =
            Arc::new(stats.large_files.iter().map(|f| f.path.clone()).collect());
        let large_indexed = Arc::new(std::sync::Mutex::new(
            std::collections::HashSet::<String>::new(),
        ));

        // Use atomic counters for thread-safe stats
        let indexed_count = Arc::new(AtomicUsize::new(0));
        let skipped_count = Arc::new(AtomicUsize::new(0));
        let reuse_counters = Arc::new(PassCounters::default());
        let error_count = Arc::new(AtomicUsize::new(0));
        let known_error_count = Arc::new(AtomicUsize::new(0));
        let processed_count = Arc::new(AtomicUsize::new(0));
        let error_details = Arc::new(std::sync::Mutex::new(Vec::<FileIndexError>::new()));

        let total_files = files.len();
        let progress = Arc::new(progress);
        // Say how much there is to do before the first file: this job may
        // now wait for a slot behind others.
        if total_files > 0 {
            if let Some(ref callback) = *progress {
                callback(0, total_files, "");
            }
        }
        let cancel = cancel.unwrap_or_else(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));

        // Raised when a file exhausts the embedding wait-for-recovery
        // patience or hits an unavailable LLM provider:
        // - `embeddings_stalled` always stops scheduling further files.
        // - `llm_saw_unavailable` records that at least one file needed the
        //   LLM and could not get it (so the pass ends with LlmUnavailable and
        //   skips orphan cleanup).
        // - `llm_stop_walk` stops scheduling further files ONLY when the live
        //   probe passes while real calls fail (otherwise `wait_for_llm_slot`
        //   fails fast with zero calls, so carrying on lets raw/single-chunk
        //   and reused-summary files later in the walk still index).
        let embeddings_stalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let llm_saw_unavailable = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let llm_stop_walk = Arc::new(std::sync::atomic::AtomicBool::new(false));

        // Each job works through its files in up to its local window of lanes.
        // The shared semaphore bounds actual file processing across every
        // active project job, and each lane holds its slot for a turn at a
        // time so that every running job keeps moving.
        let queue = Arc::new(std::sync::Mutex::new(files.into_iter()));
        stream::iter(0..self.concurrency_limit)
            .for_each_concurrent(self.concurrency_limit, |_| {
                let queue = Arc::clone(&queue);
                let indexed_count = Arc::clone(&indexed_count);
                let skipped_count = Arc::clone(&skipped_count);
                let reuse_counters = Arc::clone(&reuse_counters);
                let error_count = Arc::clone(&error_count);
                let known_error_count = Arc::clone(&known_error_count);
                let previously_failed = Arc::clone(&previously_failed);
                let error_details = Arc::clone(&error_details);
                let processed_count = Arc::clone(&processed_count);
                let progress = Arc::clone(&progress);
                let cancel = Arc::clone(&cancel);
                let project = project.clone();
                let root = root.clone();
                let author = author.map(String::from);
                let job_id = job_id.to_string();
                let checkpoint = checkpoint.clone();
                let git_dates = git_dates.clone();
                let embeddings_stalled = Arc::clone(&embeddings_stalled);
                let llm_saw_unavailable = Arc::clone(&llm_saw_unavailable);
                let llm_stop_walk = Arc::clone(&llm_stop_walk);
                let large_paths = Arc::clone(&large_paths);
                let large_indexed = Arc::clone(&large_indexed);

                async move {
                    let mut turn = FileTurn::default();
                    loop {
                        let next = queue.lock().unwrap().next();
                        let Some(file_path) = next else {
                            return;
                        };

                        // Check cancellation before processing each file
                        if cancel.load(Ordering::Relaxed)
                            || embeddings_stalled.load(Ordering::Relaxed)
                            || llm_stop_walk.load(Ordering::Relaxed)
                        {
                            return;
                        }

                        self.take_file_turn(&mut turn).await;

                        // Cancellation may have happened while this lane waited
                        // for a global slot.
                        if cancel.load(Ordering::Relaxed)
                            || embeddings_stalled.load(Ordering::Relaxed)
                            || llm_stop_walk.load(Ordering::Relaxed)
                        {
                            return;
                        }

                        match self
                            .index_file_inner(
                                &file_path,
                                &project,
                                &root,
                                author.as_deref(),
                                force,
                                &job_id,
                                checkpoint.as_ref(),
                                Some(&cancel),
                                git_dates.as_deref(),
                                Some(reuse_counters.as_ref()),
                            )
                            .await
                        {
                            Ok(indexed) => {
                                if indexed {
                                    indexed_count.fetch_add(1, Ordering::Relaxed);
                                    if !large_paths.is_empty() {
                                        let rel = IndexerService::relative_path(&root, &file_path);
                                        if large_paths.contains(&rel) {
                                            large_indexed.lock().unwrap().insert(rel);
                                        }
                                    }
                                } else {
                                    skipped_count.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            Err(e) => {
                                if matches!(&e, Error::EmbeddingUnavailable(_)) {
                                    embeddings_stalled.store(true, Ordering::Relaxed);
                                } else if matches!(&e, Error::LlmUnavailable(_)) {
                                    llm_saw_unavailable.store(true, Ordering::Relaxed);
                                    // When the live probe fails (401/403/500/no LLM),
                                    // wait_for_llm_slot now fails fast with zero calls,
                                    // so continuing lets raw/single-chunk and reused
                                    // files later in the walk still index. When the
                                    // probe passes while real calls fail, stop the walk
                                    // immediately to avoid burning calls per file.
                                    let route = self.llm.route_for_project(&project.id).await;
                                    let probe_ok = match self.guard.as_ref() {
                                        Some(guard) => guard.probe_llm_after_failure(&route).await,
                                        None => self.llm.is_available_on(&route).await,
                                    };
                                    if probe_ok {
                                        llm_stop_walk.store(true, Ordering::Relaxed);
                                    }
                                } else {
                                    let rel_path = Self::relative_path(&root, &file_path);
                                    // A failure already recorded by a previous
                                    // job (marker predates this pass) is known,
                                    // not news; the count feeds the issue #48
                                    // complete-with-failures decision.
                                    if previously_failed.contains(&rel_path) {
                                        known_error_count.fetch_add(1, Ordering::Relaxed);
                                    }
                                    // Leave a countable record so the file does
                                    // not read as healthy until it is retried
                                    // (#43). Skipped for a provider outage
                                    // above: that says nothing about the file.
                                    self.mark_file_failed(&project, &rel_path, &e, &job_id)
                                        .await;
                                }
                                warn!(
                                    file = %file_path.display(),
                                    error = %e,
                                    "CHUNK_FAIL: error indexing file"
                                );
                                error_count.fetch_add(1, Ordering::Relaxed);
                                let mut details = error_details.lock().unwrap();
                                if details.len() < MAX_FILE_ERROR_DETAILS {
                                    details.push(FileIndexError {
                                        path: file_path
                                            .strip_prefix(&root)
                                            .unwrap_or(&file_path)
                                            .display()
                                            .to_string(),
                                        error: e.to_string(),
                                    });
                                }
                            }
                        }

                        let completed = processed_count.fetch_add(1, Ordering::Relaxed) + 1;

                        // Log RSS every 5 files to track memory growth
                        if completed % 5 == 0 || completed == total_files {
                            info!(
                                project = %project.slug,
                                job_id = %job_id,
                                completed,
                                total = total_files,
                                rss = %rss_label(),
                                "MEMORY_PROFILE: progress"
                            );
                        }

                        if let Some(ref callback) = *progress {
                            callback(completed, total_files, &file_path.display().to_string());
                        }
                    }
                }
            })
            .await;

        // Extract final counts
        stats.indexed_files = indexed_count.load(Ordering::Relaxed);
        stats.skipped_files = skipped_count.load(Ordering::Relaxed);
        stats.summary_reuse_hits = reuse_counters.hits.load(Ordering::Relaxed);
        stats.summary_reuse_misses = reuse_counters.misses.load(Ordering::Relaxed);
        stats.errors = error_count.load(Ordering::Relaxed);
        stats.errors_previously_known = known_error_count.load(Ordering::Relaxed);
        stats.error_details = std::mem::take(&mut *error_details.lock().unwrap());
        {
            let indexed = large_indexed.lock().unwrap();
            for large in &mut stats.large_files {
                large.indexed = indexed.contains(&large.path);
            }
        }

        // A sustained embedding outage stops the pass. Completed files are
        // durable (change detection skips them on the next attempt), the
        // stalled ones left no partial state, and the error tells the job
        // worker to pause until the provider recovers. Orphan cleanup must
        // not run on this incomplete walk.
        if embeddings_stalled.load(Ordering::Relaxed) {
            warn!(
                project = %project.slug,
                indexed = stats.indexed_files,
                total = stats.total_files,
                "Index pass stalled: embedding provider unavailable"
            );
            return Err(Error::EmbeddingUnavailable(format!(
                "index pass for {} stalled after {} of {} files ({} indexed, {} skipped); \
                 the job will pause and resume when the embedding provider recovers",
                project.slug,
                processed_count.load(Ordering::Relaxed),
                stats.total_files,
                stats.indexed_files,
                stats.skipped_files
            )));
        }

        if llm_saw_unavailable.load(Ordering::Relaxed) {
            warn!(
                project = %project.slug,
                indexed = stats.indexed_files,
                total = stats.total_files,
                "Index pass stalled: LLM provider unavailable"
            );
            return Err(Error::LlmUnavailable(format!(
                "index pass for {} stalled after {} of {} files ({} indexed, {} skipped); \
                 the job will pause and resume when the LLM provider recovers",
                project.slug,
                processed_count.load(Ordering::Relaxed),
                stats.total_files,
                stats.indexed_files,
                stats.skipped_files
            )));
        }

        // Orphan cleanup: remove memories for files no longer in the walk
        // (deleted, renamed, or newly excluded). Strictly guarded:
        // - only after a COMPLETE pass — a cancelled run must never treat
        //   unvisited files as orphans;
        // - only when the walk saw at least one file — an empty walk usually
        //   means a missing mount or broken clone, not an empty project.
        if !cancel.load(Ordering::Relaxed) && !walked_paths.is_empty() {
            match self
                .memory_service
                .list_indexed_file_paths(&project.id)
                .await
            {
                Ok(db_paths) => {
                    let orphans: Vec<String> = db_paths
                        .into_iter()
                        .filter(|p| !walked_paths.contains(p))
                        .collect();
                    for path in &orphans {
                        match self
                            .memory_service
                            .delete_by_file_path(&project.id, &project.slug, path)
                            .await
                        {
                            Ok(deleted) => {
                                debug!(file = %path, deleted, "Removed orphaned file memories");
                                stats.orphans_removed += 1;
                            }
                            Err(e) => {
                                warn!(file = %path, error = %e, "Failed to remove orphaned file memories");
                            }
                        }
                    }
                    if stats.orphans_removed > 0 {
                        info!(
                            project = %project.slug,
                            orphans = stats.orphans_removed,
                            "Orphan cleanup removed memories for files no longer in the tree"
                        );
                    }
                }
                Err(e) => {
                    warn!(
                        project = %project.slug,
                        error = %e,
                        "Orphan cleanup skipped: failed to list indexed paths"
                    );
                }
            }
        }

        let over_cap_kept = reuse_counters.over_cap_kept.load(Ordering::Relaxed);
        let over_cap_skipped = reuse_counters.over_cap_skipped.load(Ordering::Relaxed);
        if over_cap_kept + over_cap_skipped > 0 {
            let max_file_bytes = crate::config::effective_max_file_bytes(project.max_file_bytes);
            warn!(
                project = %project.slug,
                job_id = %job_id,
                over_cap_kept,
                over_cap_skipped,
                max_file_bytes,
                "Files over the project size cap this pass"
            );
            self.log_to_job(
                job_id,
                LogLevel::Warn,
                &format!(
                    "{} files over the size cap ({} bytes): {} unchanged since indexing kept their memories, {} recorded as skipped",
                    over_cap_kept + over_cap_skipped,
                    max_file_bytes,
                    over_cap_kept,
                    over_cap_skipped
                ),
            )
            .await;
        }

        let duration = (Utc::now() - start_time).num_milliseconds() as f64 / 1000.0;
        stats.duration_seconds = duration;

        info!(
            project = %project.slug,
            job_id = %job_id,
            reuse_hits = stats.summary_reuse_hits,
            reuse_misses = stats.summary_reuse_misses,
            "Summary reuse totals"
        );
        self.log_to_job(
            job_id,
            LogLevel::Info,
            &format!(
                "Summary reuse totals: reuse_hits={} reuse_misses={}",
                stats.summary_reuse_hits, stats.summary_reuse_misses
            ),
        )
        .await;
        self.log_to_job(
            job_id,
            LogLevel::Info,
            &format!(
                "Section summary totals: kept={} summarised={}",
                reuse_counters.sections_kept.load(Ordering::Relaxed),
                reuse_counters.sections_summarised.load(Ordering::Relaxed)
            ),
        )
        .await;

        info!(
            project = %project.slug,
            indexed = stats.indexed_files,
            total = stats.total_files,
            errors = stats.errors,
            duration_s = duration,
            rss = %rss_label(),
            "MEMORY_PROFILE: index_project complete"
        );

        Ok(stats)
    }

    /// Resolve created and updated dates for a file.
    ///
    /// For `created_at`, picks the earliest date from:
    /// 1. Git first-commit date (most reliable for cloned repos)
    /// 2. LLM-extracted date from file content (YYYY-MM-DD)
    /// 3. Filesystem created timestamp
    /// 4. Filesystem modified timestamp
    ///
    /// For `updated_at`, uses:
    /// 1. Git last-commit date
    /// 2. Filesystem modified timestamp (fallback)
    async fn resolve_file_dates(
        file_path: &Path,
        repo_root: &Path,
        rel_path: &str,
        llm_date: Option<&str>,
        git_dates: Option<&HashMap<String, fold_git::GitFileDates>>,
    ) -> ResolvedDates {
        let mut created_candidates: Vec<DateTime<Utc>> = Vec::new();
        let mut updated_at: Option<DateTime<Utc>> = None;

        // 1. Git history (most reliable for cloned repos where filesystem dates are meaningless)
        let resolved_git_dates = match git_dates {
            // Job-level map from a single history walk. A miss means the
            // file has no git history; do not fall back to a per-file walk.
            Some(map) => map.get(rel_path).cloned(),
            // Single-file path (watcher, direct calls): walk for this file.
            None => {
                fold_git::get_file_dates_async(repo_root.to_path_buf(), file_path.to_path_buf())
                    .await
            }
        };
        if let Some(git_dates) = resolved_git_dates {
            if let Some(first) = git_dates.first_commit {
                created_candidates.push(first);
            }
            if let Some(last) = git_dates.last_commit {
                updated_at = Some(last);
            }
        }

        // 2. Parse LLM-extracted date
        if let Some(date_str) = llm_date {
            if let Ok(naive) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
                if let Some(dt) = naive.and_hms_opt(0, 0, 0) {
                    created_candidates.push(DateTime::from_naive_utc_and_offset(dt, Utc));
                }
            }
        }

        // 3. Filesystem metadata timestamps
        if let Ok(metadata) = fs::metadata(file_path).await {
            if let Ok(created) = metadata.created() {
                created_candidates.push(DateTime::from(created));
            }
            if let Ok(modified) = metadata.modified() {
                created_candidates.push(DateTime::from(modified));
                if updated_at.is_none() {
                    updated_at = Some(DateTime::from(modified));
                }
            }
        }

        ResolvedDates {
            created_at: created_candidates.into_iter().min(),
            updated_at,
        }
    }

    /// Find all files matching the patterns.
    async fn find_files(
        &self,
        root: &Path,
        include_patterns: &[String],
        exclude_patterns: &[String],
    ) -> Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        self.walk_dir(root, root, include_patterns, exclude_patterns, &mut files)
            .await?;
        Ok(files)
    }

    /// Recursively walk directory.
    async fn walk_dir(
        &self,
        root: &Path,
        current: &Path,
        include: &[String],
        exclude: &[String],
        files: &mut Vec<PathBuf>,
    ) -> Result<()> {
        // Skip directories containing a .foldignore marker
        if current.join(".foldignore").exists() {
            debug!(dir = %current.display(), "Skipping directory: .foldignore marker found");
            return Ok(());
        }

        let mut entries = fs::read_dir(current).await.map_err(|e| {
            Error::Internal(format!(
                "Failed to read directory {}: {}",
                current.display(),
                e
            ))
        })?;

        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| Error::Internal(format!("Failed to read entry: {}", e)))?
        {
            let path = entry.path();
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");

            // Check exclusions first
            if Self::matches_patterns(&rel_path, exclude) {
                continue;
            }

            // Always skip the .fold/ metadata directory to prevent feedback loops
            if rel_path == ".fold" || rel_path.starts_with(".fold/") {
                continue;
            }

            // Never follow a symlink, to a file or to a directory. Patterns
            // are checked against the name walked, so a followed link would
            // carry its target in under the link's own name: `config.txt`
            // pointing at `.env`, or `docs` pointing at a dot directory or
            // outside the root. A target inside the root is indexed under
            // its own path when the walk reaches it, or not at all. The
            // entry's own type is read without following the link.
            let file_type = match entry.file_type().await {
                Ok(file_type) => file_type,
                Err(e) => {
                    debug!(path = %rel_path, error = %e, "Skipping entry with unreadable type");
                    continue;
                }
            };
            if file_type.is_symlink() {
                debug!(path = %rel_path, "Skipping symlink: links are never followed");
                continue;
            }

            if file_type.is_dir() {
                Box::pin(self.walk_dir(root, &path, include, exclude, files)).await?;
            } else if file_type.is_file()
                && Self::matches_patterns(&rel_path, include)
                // Default dotfile layer (#52): merged at read time; an
                // explicit dotfile include re-admits, safety ignores were
                // already checked above and always win.
                && !Self::is_default_dotfile_excluded(&rel_path, include)
            {
                files.push(path);
            }
        }

        Ok(())
    }

    /// Index a single file.
    ///
    /// Uses content hash for:
    /// 1. Change detection - skip unchanged files (bypassed when `force` is set)
    /// 2. Memory ID - derive from first 16 chars of hash
    /// 3. Fold storage path - fold/a/b/hash.md
    ///
    /// `force` re-summarises and re-embeds the file even when its content
    /// hash is unchanged — used for full re-chunks after chunker changes.
    ///
    /// On a per-file error (anything other than a provider outage or a path
    /// validation error), writes the same `index_failed` marker that the
    /// project walk writes so pushed files that fail are visible in project
    /// health and counted by issue #48's known-failure rule.
    #[allow(clippy::too_many_arguments)]
    pub async fn index_file(
        &self,
        file_path: &Path,
        project: &Project,
        root: &Path,
        author: Option<&str>,
        force: bool,
        job_id: &str,
        checkpoint: Option<&IndexJobCheckpoint>,
    ) -> Result<bool> {
        self.index_file_in_turn(
            &mut FileTurn::default(),
            file_path,
            project,
            root,
            author,
            force,
            job_id,
            checkpoint,
        )
        .await
    }

    /// [`Self::index_file`] for a job with several files: pass the same
    /// `turn` for each, and drop it after the last.
    #[allow(clippy::too_many_arguments)]
    pub async fn index_file_in_turn(
        &self,
        turn: &mut FileTurn,
        file_path: &Path,
        project: &Project,
        root: &Path,
        author: Option<&str>,
        force: bool,
        job_id: &str,
        checkpoint: Option<&IndexJobCheckpoint>,
    ) -> Result<bool> {
        self.take_file_turn(turn).await;
        let result = self
            .index_file_inner(
                file_path, project, root, author, force, job_id, checkpoint, None, None, None,
            )
            .await;
        if let Err(ref e) = result {
            if !matches!(
                e,
                Error::EmbeddingUnavailable(_) | Error::LlmUnavailable(_) | Error::Validation(_)
            ) {
                if let Some(rel_path) = Self::plain_relative_path(root, file_path) {
                    self.mark_file_failed(project, &rel_path, e, job_id).await;
                }
            }
        }
        result
    }

    /// Plain relative, forward-slashed path under `root`, or `None` when
    /// `file_path` is outside `root` or contains traversal segments.
    fn plain_relative_path(root: &Path, file_path: &Path) -> Option<String> {
        file_path
            .strip_prefix(root)
            .ok()
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .filter(|rel| Self::is_plain_relative_path(rel))
    }

    /// Index a single file after the caller has acquired a global file slot.
    ///
    /// `git_dates` is the job-level map from a single history walk. `None`
    /// (the single-file path) falls back to a per-file walk.
    #[allow(clippy::too_many_arguments)]
    async fn index_file_inner(
        &self,
        file_path: &Path,
        project: &Project,
        root: &Path,
        author: Option<&str>,
        force: bool,
        job_id: &str,
        checkpoint: Option<&IndexJobCheckpoint>,
        cancel: Option<&CancellationFlag>,
        git_dates: Option<&HashMap<String, fold_git::GitFileDates>>,
        reuse_counters: Option<&PassCounters>,
    ) -> Result<bool> {
        // Index only a regular file reached without following a symlink.
        // Every path to the indexer passes through here (the walk, the
        // watcher, webhook and notify-changes payloads), so this decides
        // for all of them: the path as given, relative to the root, must be
        // the path it resolves to. A link to `.env` or to any other file
        // the patterns would exclude, a link to a directory, a chain of
        // links and a link out of the root all fail, whatever the link
        // itself is called. A given path that is not a plain relative path
        // under the root (`..`, an absolute path) can only come from a
        // forged or unvalidated queue payload, and stays a loud error.
        let given_rel = Self::plain_relative_path(root, file_path).ok_or_else(|| {
            Error::Validation(format!(
                "File is outside the project root: {}",
                file_path.display()
            ))
        })?;
        if fs::symlink_metadata(file_path)
            .await
            .is_ok_and(|meta| meta.file_type().is_symlink())
        {
            self.forget_unindexable_path(project, &given_rel).await;
            return Ok(false);
        }
        let canonical_root = fs::canonicalize(root).await.map_err(|e| {
            Error::Internal(format!(
                "Failed to resolve project root {}: {}",
                root.display(),
                e
            ))
        })?;
        if Self::overlaps_system_dir(&canonical_root) {
            return Err(Error::Validation(format!(
                "Project root resolves into a system directory: {}",
                canonical_root.display()
            )));
        }
        let canonical_file = match fs::canonicalize(file_path).await {
            Ok(path) => path,
            Err(e) if is_unreadable_io_error(&e) => {
                // Only record an unreadable skip when the given relative path
                // is not excluded by patterns or `.foldignore`, so ignored
                // files inside an unsearchable directory never leak into health.
                if Self::is_path_excluded(
                    &given_rel,
                    &project.index_patterns_vec(),
                    &project.effective_ignore_patterns(),
                ) || Self::is_under_foldignore(&canonical_root, &given_rel).await
                {
                    return Ok(false);
                }
                let stat = fs::symlink_metadata(file_path).await.ok();
                self.mark_file_unreadable(
                    project,
                    &given_rel,
                    stat.as_ref(),
                    &e,
                    "open",
                    job_id,
                    checkpoint,
                )
                .await?;
                return Ok(false);
            }
            Err(e) => {
                return Err(Error::Internal(format!(
                    "Failed to resolve {}: {}",
                    given_rel, e
                )));
            }
        };
        if !canonical_file.starts_with(&canonical_root)
            || Self::relative_path(&canonical_root, &canonical_file) != given_rel
        {
            // A directory on the way is a link, or the filesystem resolves
            // the name elsewhere.
            self.forget_unindexable_path(project, &given_rel).await;
            return Ok(false);
        }
        let rel_path = given_rel;

        // The patterns again, on the path that will be stored. The walker
        // checked them already; payload paths were checked by their caller
        // without the directories on the way, and this is the last point
        // before any byte is read.
        if Self::is_path_excluded(
            &rel_path,
            &project.index_patterns_vec(),
            &project.effective_ignore_patterns(),
        ) {
            debug!(file = %rel_path, "Excluded by the project's patterns, not indexing");
            return Ok(false);
        }
        if Self::is_under_foldignore(&canonical_root, &rel_path).await {
            debug!(file = %rel_path, "Under a .foldignore marker, not indexing");
            return Ok(false);
        }

        // Generate stable memory ID from path (consistent across machines, survives content changes)
        let memory_id = Self::path_hash(&project.slug, &rel_path);

        // Stat before opening so a previously settled `unreadable` file whose
        // mode, owner, size and mtime have not changed is skipped without
        // calling `File::open` again (one attempt per distinct stat state,
        // never one per pass). Normal files whose content hash is already
        // cached skip the DB read; on a cache miss, the fetched state is
        // reused below so normal files do not pay a second SQLite query.
        let pre_open_meta = fs::metadata(&canonical_file).await.ok();
        let mut prefetched_index_state: Option<Option<(Option<String>, Option<u32>)>> = None;
        if let Some(meta) = pre_open_meta.as_ref().filter(|m| !force && m.is_file()) {
            let unreadable_hash = Self::unreadable_fingerprint(meta);
            let cached_hash = {
                let hashes = self.file_hashes.read().await;
                hashes
                    .get(&project.slug)
                    .and_then(|h| h.get(&rel_path))
                    .cloned()
            };
            match cached_hash {
                Some(ref h) if h == &unreadable_hash => {
                    debug!(
                        file = %rel_path,
                        "Skipping unchanged unreadable file (cache hit)"
                    );
                    return Ok(false);
                }
                Some(_) => {}
                None => {
                    match self
                        .memory_service
                        .get_index_state(&project.id, &memory_id)
                        .await
                    {
                        Ok(Some((Some(existing), _))) if existing == unreadable_hash => {
                            debug!(
                                file = %rel_path,
                                "Skipping unchanged unreadable file (db hit)"
                            );
                            let mut hashes = self.file_hashes.write().await;
                            hashes
                                .entry(project.slug.clone())
                                .or_default()
                                .insert(rel_path, unreadable_hash);
                            return Ok(false);
                        }
                        Ok(state) => {
                            prefetched_index_state = Some(state);
                        }
                        Err(_) => {}
                    }
                }
            }
        }

        // Open, then make sure the handle holds the file just checked: a
        // path swapped for a link between the checks above and the open
        // must not hand the indexer another file's bytes. Size, type and
        // identity all come from the open handle.
        #[cfg(test)]
        self.open_attempts.fetch_add(1, Ordering::Relaxed);
        let mut handle = match fs::File::open(&canonical_file).await {
            Ok(handle) => handle,
            Err(e) if is_unreadable_io_error(&e) => {
                // Re-stat after the failed open so a race where permissions
                // changed between `pre_open_meta` and `File::open` cannot
                // record the stale readable fingerprint on the marker.
                let err_meta = fs::metadata(&canonical_file).await.ok().or(pre_open_meta);
                self.mark_file_unreadable(
                    project,
                    &rel_path,
                    err_meta.as_ref(),
                    &e,
                    "open",
                    job_id,
                    checkpoint,
                )
                .await?;
                return Ok(false);
            }
            Err(e) => {
                return Err(Error::Internal(format!(
                    "Failed to open {}: {}",
                    rel_path, e
                )));
            }
        };
        let metadata = handle
            .metadata()
            .await
            .map_err(|e| Error::Internal(format!("Failed to stat {}: {}", rel_path, e)))?;
        if !metadata.is_file()
            || !Self::path_still_leads_to(file_path, &canonical_root, &rel_path, &metadata).await
        {
            warn!(file = %rel_path, "File changed while being opened, not indexing it this pass");
            return Ok(false);
        }

        // Check the size before reading. Reading first and checking
        // afterwards pulls the whole file into memory, so a single
        // oversized artifact (a log dump, a bundled asset) can OOM-kill the
        // container before the limit is ever applied.
        let file_size = metadata.len();
        let mtime_secs = file_mtime_secs(&metadata);

        // Over the cap: record it as skipped rather than walking away in a
        // debug line. See mark_file_too_large — an unrecorded skip is why a
        // project with 190 MB of unread exports reported itself complete.
        // `fold/*.md` files are agent memories keyed by frontmatter UUID
        // (`source = 'agent'`), not `path_hash` file rows, so leave them out
        // of the file skip-marker path (without reading oversized files).
        let max_file_bytes = crate::config::effective_max_file_bytes(project.max_file_bytes);
        if file_size > max_file_bytes {
            if Self::is_fold_memory_path(&rel_path) {
                warn!(
                    file = %rel_path,
                    size = file_size,
                    max_file_bytes,
                    "Fold memory file exceeds project size cap; leaving existing agent memories untouched"
                );
                return Ok(false);
            }
            self.mark_file_too_large(
                project,
                &rel_path,
                file_size,
                max_file_bytes,
                mtime_secs,
                checkpoint,
                Some(handle),
                reuse_counters,
            )
            .await?;
            return Ok(false);
        }

        // Read from the checked handle, never the path again, and at most
        // one byte past the cap so a file growing under the reader cannot
        // pull more than that into memory.
        let mut raw = Vec::with_capacity(file_size as usize);
        if let Err(e) = tokio::io::AsyncReadExt::read_to_end(
            &mut tokio::io::AsyncReadExt::take(&mut handle, max_file_bytes + 1),
            &mut raw,
        )
        .await
        {
            if is_unreadable_io_error(&e) {
                let err_meta = fs::metadata(&canonical_file).await.ok().or(Some(metadata));
                self.mark_file_unreadable(
                    project,
                    &rel_path,
                    err_meta.as_ref(),
                    &e,
                    "read",
                    job_id,
                    checkpoint,
                )
                .await?;
                return Ok(false);
            }
            return Err(Error::Internal(format!(
                "Failed to read {}: {}",
                rel_path, e
            )));
        }
        drop(handle);

        // Re-check after reading in case the file grew between stat and read
        if raw.len() as u64 > max_file_bytes {
            if Self::is_fold_memory_path(&rel_path) {
                warn!(
                    file = %rel_path,
                    size = raw.len(),
                    max_file_bytes,
                    "Fold memory file grew past project size cap; leaving existing agent memories untouched"
                );
                return Ok(false);
            }
            // It grew past the cap between the stat and the read, so it
            // is not the file that was indexed: no handle, no keep check.
            self.mark_file_too_large(
                project,
                &rel_path,
                raw.len() as u64,
                max_file_bytes,
                mtime_secs,
                checkpoint,
                None,
                reuse_counters,
            )
            .await?;
            return Ok(false);
        }

        // UTF-8 validation and the SHA-256 content hash both scan every
        // byte of the file on the CPU. On the async runtime that scan
        // occupies a worker thread, and with several multi-megabyte files
        // in flight the runtime starves: on a production instance /health
        // stopped answering and the container watchdog force-restarted fold
        // mid-pass, which any K8s liveness probe reproduces (issue #49). Run
        // the scan on the blocking pool; the bytes move in, the decoded
        // string moves back out. A text file hashes its content (computed
        // before any provider-backed path so a force job can resume the same
        // file without repeating completed work); undecodable bytes hash raw,
        // so the binary marker below is revisited only when the bytes
        // change.
        let (decoded, content_hash_value) = tokio::task::spawn_blocking(move || {
            match String::from_utf8(raw) {
                Ok(content) => {
                    let hash = Self::content_hash(&content);
                    (Some(content), hash)
                }
                Err(err) => {
                    let mut hasher = Sha256::new();
                    hasher.update(err.as_bytes());
                    (None, hex::encode(hasher.finalize()))
                }
            }
        })
        .await
        .map_err(|e| Error::Internal(format!("Decode/hash task failed for {}: {}", rel_path, e)))?;

        // Binary content that slipped past the extension ignores (e.g. a
        // Word backup with an unlisted extension, #41). Erroring here would
        // fail the file on every pass forever; mark it done like a tiny
        // file instead — skipped, excluded from search, revisited only when
        // its bytes change. The cache/db short-circuit keeps the marker
        // from being rewritten on every scan.
        let content = match decoded {
            Some(content) => content,
            None => {
                {
                    let hashes = self.file_hashes.read().await;
                    if hashes
                        .get(&project.slug)
                        .is_some_and(|h| h.get(&rel_path) == Some(&content_hash_value))
                    {
                        return Ok(false);
                    }
                }
                let index_state = match prefetched_index_state.take() {
                    Some(state) => Ok(state),
                    None => {
                        self.memory_service
                            .get_index_state(&project.id, &memory_id)
                            .await
                    }
                };
                if let Ok(Some((existing_hash, _))) = index_state {
                    if existing_hash.as_deref() == Some(content_hash_value.as_str()) {
                        let mut hashes = self.file_hashes.write().await;
                        hashes
                            .entry(project.slug.clone())
                            .or_insert_with(HashMap::new)
                            .insert(rel_path, content_hash_value);
                        return Ok(false);
                    }
                }
                debug!(file = %rel_path, "Binary content, marking file as skipped");
                self.write_skip_marker(
                    project,
                    &memory_id,
                    &rel_path,
                    &content_hash_value,
                    "binary_file",
                    &[],
                )
                .await;
                Self::record_checkpoint(checkpoint, &rel_path, &content_hash_value).await?;
                return Ok(false);
            }
        };

        if let Some(checkpoint) = checkpoint {
            if crate::db::is_job_item_checkpointed(
                &checkpoint.db,
                &checkpoint.job_id,
                "file",
                &rel_path,
                &content_hash_value,
            )
            .await?
            {
                debug!(file = %rel_path, "Skipping completed force-job file checkpoint");
                return Ok(false);
            }
        }

        // Handle fold/ directory files specially - they are agent memories with frontmatter
        if Self::is_fold_memory_path(&rel_path) {
            let result = self
                .index_fold_memory(&content, &rel_path, project, root, job_id, cancel)
                .await;
            if result.is_ok() {
                // Remove any stale `source = 'file'` skip/failure marker written
                // while this file was unreadable or failed, without touching
                // `source = 'agent'` rows imported under frontmatter ids.
                if let Err(e) = self
                    .memory_service
                    .delete_file_marker_by_id(&project.id, &memory_id)
                    .await
                {
                    warn!(
                        file = %rel_path,
                        error = %e,
                        "Failed to clear stale file marker for fold memory"
                    );
                }
                {
                    let mut hashes = self.file_hashes.write().await;
                    hashes
                        .entry(project.slug.clone())
                        .or_default()
                        .insert(rel_path.clone(), content_hash_value.clone());
                }
                Self::record_checkpoint(checkpoint, &rel_path, &content_hash_value).await?;
            }
            return result;
        }

        let language = Self::detect_language(&rel_path);

        if force {
            debug!(file = %rel_path, "Force mode: bypassing content-hash change detection");
        } else {
            // Check if file has changed using in-memory cache
            {
                let hashes = self.file_hashes.read().await;
                if let Some(project_hashes) = hashes.get(&project.slug) {
                    if project_hashes.get(&rel_path) == Some(&content_hash_value) {
                        debug!(file = %rel_path, "Skipping unchanged file (cache hit)");
                        return Ok(false);
                    }
                }
            }

            // Check if memory already exists in database with the same content
            // hash AND the current index format. This survives server restarts
            // (unlike the in-memory cache above). A version mismatch means the
            // chunking or summary format changed since the file was indexed,
            // so it re-indexes even though its content is unchanged.
            let index_state = match prefetched_index_state.take() {
                Some(state) => Ok(state),
                None => {
                    self.memory_service
                        .get_index_state(&project.id, &memory_id)
                        .await
                }
            };
            match index_state {
                Ok(Some((existing_hash, stored_version))) => {
                    if existing_hash.as_deref() == Some(content_hash_value.as_str()) {
                        // Rebuilds are opt-in (issue #42): only an explicit
                        // stamp of 0 or a force reindex rebuilds an unchanged
                        // file. A stale real version is left as is and
                        // reported in project stats (stale_format_files).
                        if !format_rebuild_requested(stored_version) {
                            if stored_version.is_some_and(|v| v != INDEX_FORMAT_VERSION) {
                                debug!(
                                    file = %rel_path,
                                    stored_version = ?stored_version,
                                    current_version = INDEX_FORMAT_VERSION,
                                    "Index format stale; leaving as is (rebuild is opt-in)"
                                );
                            }
                            debug!(file = %rel_path, "Skipping unchanged file (db hit)");
                            // Populate the in-memory cache so subsequent checks are faster
                            let mut hashes = self.file_hashes.write().await;
                            let project_hashes = hashes
                                .entry(project.slug.clone())
                                .or_insert_with(HashMap::new);
                            project_hashes.insert(rel_path, content_hash_value);
                            return Ok(false);
                        }
                        info!(
                            file = %rel_path,
                            stored_version = ?stored_version,
                            current_version = INDEX_FORMAT_VERSION,
                            "Rebuild requested (index_version 0), re-indexing unchanged file"
                        );
                    } else {
                        debug!(file = %rel_path, "Content hash changed, re-indexing file");
                    }
                }
                Ok(None) => {
                    debug!(file = %rel_path, "New file, no existing memory in DB");
                }
                Err(e) => {
                    warn!(
                        file = %rel_path,
                        error = %e,
                        "Error checking content hash, proceeding with indexing"
                    );
                }
            }
        }

        // Tiny files (including empty ones) carry no indexable signal: mark
        // them done with a lightweight skip record — no LLM, no embedding —
        // so they are never revisited. Runs after change detection so an
        // unchanged tiny file short-circuits above instead of rewriting its
        // marker on every pass. Configurable via INDEXING_MIN_FILE_CHARS.
        let min_chars = crate::config::config().indexing.min_file_chars;
        if content.trim().chars().count() < min_chars {
            debug!(
                file = %rel_path,
                chars = content.trim().chars().count(),
                min_chars,
                "Skipping tiny file, marking as done"
            );
            self.write_skip_marker(
                project,
                &memory_id,
                &rel_path,
                &content_hash_value,
                "tiny_file",
                &[],
            )
            .await;
            Self::record_checkpoint(checkpoint, &rel_path, &content_hash_value).await?;
            return Ok(false);
        }

        // Unified chunk-first indexing: chunk → reuse existing LLM summaries by
        // content hash + language if available, otherwise wait for LLM and
        // summarise → embed & store fresh chunks/vectors/links for this project.
        let result = self
            .index_file_chunked(
                &content,
                &rel_path,
                &language,
                &memory_id,
                &content_hash_value,
                file_path,
                root,
                project,
                author,
                force,
                job_id,
                git_dates,
                cancel,
                reuse_counters,
            )
            .await;

        if matches!(&result, Err(Error::Llm(_))) {
            self.record_llm_failure();
        }

        // The callers write an index_failed marker for any failure that is
        // not a provider outage. The file's old memories go first, so none
        // is left behind the marker, and none of their vectors.
        if result
            .as_ref()
            .is_err_and(|e| !matches!(e, Error::EmbeddingUnavailable(_) | Error::LlmUnavailable(_)))
        {
            self.clear_replaced_memories(project, &rel_path).await;
        }

        if result.is_ok() {
            Self::record_checkpoint(checkpoint, &rel_path, &content_hash_value).await?;
        }
        result
    }

    /// Check that the project's LLM provider is available and apply the
    /// adaptive throttle gate before making LLM calls on a summary-reuse miss. Returns `Ok(None)` if cancelled,
    /// or `Err(Error::LlmUnavailable)` immediately when the guard or LLM
    /// service already knows no LLM provider can answer (so the job pauses
    /// cleanly and frees its indexing slot instead of sleeping for minutes).
    async fn wait_for_llm_slot(
        &self,
        route: &LlmRoute,
        rel_path: &str,
        cancel: Option<&CancellationFlag>,
    ) -> Result<Option<(bool, std::time::Instant)>> {
        let llm_ok = match self.guard.as_ref() {
            Some(guard) => guard.llm_healthy(route).await,
            None => self.llm.is_available_on(route).await,
        };
        if !llm_ok {
            warn!(
                file = %rel_path,
                "LLM provider unavailable, pausing indexing pass until recovery"
            );
            return Err(Error::LlmUnavailable(
                "LLM service is unavailable - cannot index without summarization".to_string(),
            ));
        }

        // Slowdown gate: waits out an error-burst pause; true = half speed.
        let half_speed = self.throttle_gate().await;
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Ok(None);
        }
        Ok(Some((half_speed, std::time::Instant::now())))
    }

    async fn record_checkpoint(
        checkpoint: Option<&IndexJobCheckpoint>,
        rel_path: &str,
        content_hash: &str,
    ) -> Result<()> {
        if let Some(checkpoint) = checkpoint {
            crate::db::record_job_item_checkpoint(
                &checkpoint.db,
                &checkpoint.job_id,
                "file",
                rel_path,
                content_hash,
            )
            .await?;
        }
        Ok(())
    }

    /// Relative, forward-slashed path of `file` inside `root`, falling back
    /// to the full path when it is not under `root`. Callers include the
    /// error path, where a panic would take down the whole walk.
    fn relative_path(root: &Path, file: &Path) -> String {
        file.strip_prefix(root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/")
    }

    /// True when `file_path` still resolves, through no symlink, to
    /// `rel_path` under `canonical_root`, and (on Unix) to the very file
    /// `opened` describes, the metadata of the handle the indexer holds.
    ///
    /// Run after the open, this closes the gap between checking a path and
    /// opening it: if the path was swapped for a link in between, either it
    /// no longer resolves to itself or the file it names is not the one
    /// that was opened. Without device and inode numbers (not Unix) only
    /// the path is re-checked.
    async fn path_still_leads_to(
        file_path: &Path,
        canonical_root: &Path,
        rel_path: &str,
        opened: &std::fs::Metadata,
    ) -> bool {
        let Ok(resolved) = fs::canonicalize(file_path).await else {
            return false;
        };
        if !resolved.starts_with(canonical_root)
            || Self::relative_path(canonical_root, &resolved) != rel_path
        {
            return false;
        }
        #[cfg(unix)]
        let same_file = {
            use std::os::unix::fs::MetadataExt;
            match fs::metadata(&resolved).await {
                Ok(on_disk) => on_disk.dev() == opened.dev() && on_disk.ino() == opened.ino(),
                Err(_) => false,
            }
        };
        #[cfg(not(unix))]
        let same_file = {
            let _ = opened;
            true
        };
        same_file
    }

    /// Drop what the index holds for a path that now resolves through a
    /// symlink, and say so in the log. Its rows describe a regular file
    /// that is no longer there; the next full pass would prune them as
    /// orphans, and this does it at once for watcher and webhook passes.
    /// The cached hash goes too, so the path is indexed afresh if it
    /// becomes a regular file again.
    async fn forget_unindexable_path(&self, project: &Project, rel_path: &str) {
        debug!(file = %rel_path, "Path resolves through a symlink, not indexing it");
        if let Some(hashes) = self.file_hashes.write().await.get_mut(&project.slug) {
            hashes.remove(rel_path);
        }
        match self
            .memory_service
            .delete_by_file_path(&project.id, &project.slug, rel_path)
            .await
        {
            Ok(0) => {}
            Ok(deleted) => {
                info!(file = %rel_path, deleted, "Removed memories for a path that is now a symlink")
            }
            Err(e) => {
                warn!(file = %rel_path, error = %e, "Failed to remove memories for a path that is now a symlink")
            }
        }
    }

    /// Record a file the indexer refused to read because it is over the
    /// project's `max_file_bytes`.
    ///
    /// The old code logged a `debug!` line and returned `Ok(false)`, which
    /// is indistinguishable from "unchanged, nothing to do": the file never
    /// reached `files_skipped`, and `GET /projects/:id/stats` called the
    /// project complete while 190 MB of exports had never been read (#43).
    /// A marker makes the omission countable, and carries the two numbers
    /// behind it so an operator can see what to raise the cap to.
    ///
    /// The marker hashes what the file was, not what it contains — nobody
    /// read it. Size, mtime and the cap all feed the hash, so raising
    /// `max_file_bytes` invalidates the marker and the next pass indexes
    /// the file, instead of the marker vouching for it forever.
    ///
    /// A file indexed under a bigger cap keeps its memories while it is
    /// unchanged: lowering a cap stops new spend, it must not
    /// delete what was already paid for. Such a file is hashed from
    /// `handle` in fixed-size blocks and compared with the stored hash; if
    /// it matches, nothing is deleted and the summary row gets an
    /// `over_cap_checked` stamp (the same synthetic hash), so later passes
    /// skip the read. A changed file, or a call without a handle, is
    /// skipped with a marker as before.
    #[allow(clippy::too_many_arguments)]
    async fn mark_file_too_large(
        &self,
        project: &Project,
        rel_path: &str,
        file_size: u64,
        max_file_bytes: u64,
        mtime_secs: i64,
        checkpoint: Option<&IndexJobCheckpoint>,
        handle: Option<fs::File>,
        counters: Option<&PassCounters>,
    ) -> Result<()> {
        let content_hash_value = {
            let mut hasher = Sha256::new();
            hasher.update(b"file_too_large:");
            hasher.update(file_size.to_le_bytes());
            hasher.update(max_file_bytes.to_le_bytes());
            hasher.update(mtime_secs.to_le_bytes());
            hex::encode(hasher.finalize())
        };
        let memory_id = Self::path_hash(&project.slug, rel_path);
        let count = |kept: bool| {
            if let Some(counters) = counters {
                let counter = if kept {
                    &counters.over_cap_kept
                } else {
                    &counters.over_cap_skipped
                };
                counter.fetch_add(1, Ordering::Relaxed);
            }
        };

        // Unchanged since the last pass: leave the existing marker alone
        // rather than rewriting it on every scan.
        {
            let hashes = self.file_hashes.read().await;
            if hashes
                .get(&project.slug)
                .is_some_and(|h| h.get(rel_path) == Some(&content_hash_value))
            {
                count(false);
                return Ok(());
            }
        }
        let state = match self
            .memory_service
            .get_over_cap_state(&project.id, &memory_id)
            .await
        {
            Ok(state) => state,
            Err(e) => {
                // Not knowing what the index holds is no reason to delete
                // it: leave the file for the next pass.
                warn!(file = %rel_path, error = %e,
                    "Could not read the index state of a file over the size cap; leaving it for the next pass");
                return Ok(());
            }
        };
        if let Some(state) = &state {
            if state.content_hash.as_deref() == Some(content_hash_value.as_str()) {
                let mut hashes = self.file_hashes.write().await;
                hashes
                    .entry(project.slug.clone())
                    .or_default()
                    .insert(rel_path.to_string(), content_hash_value);
                count(false);
                return Ok(());
            }
            if !state.is_marker {
                if let Some(indexed_hash) = state.content_hash.as_deref() {
                    let unchanged = if state.checked_hash.as_deref()
                        == Some(content_hash_value.as_str())
                    {
                        true
                    } else if let Some(handle) = handle {
                        match Self::stream_content_hash(handle, file_size).await {
                            Ok(Some(hash)) => hash == indexed_hash,
                            Ok(None) => false,
                            Err(e) => {
                                warn!(file = %rel_path, error = %e,
                                    "Could not hash a file over the size cap; leaving it for the next pass");
                                return Ok(());
                            }
                        }
                    } else {
                        false
                    };
                    if unchanged {
                        if state.checked_hash.as_deref() != Some(content_hash_value.as_str()) {
                            info!(
                                file = %rel_path,
                                size = file_size,
                                max_file_bytes,
                                "File over the project size cap is unchanged since it was indexed; keeping its memories"
                            );
                            if let Err(e) = self
                                .memory_service
                                .stamp_over_cap_checked(
                                    &project.id,
                                    &memory_id,
                                    &content_hash_value,
                                    file_size,
                                    max_file_bytes,
                                )
                                .await
                            {
                                warn!(file = %rel_path, error = %e,
                                    "Failed to record the over-cap check; the next pass reads the file again");
                            }
                        }
                        count(true);
                        Self::record_checkpoint(checkpoint, rel_path, &content_hash_value).await?;
                        return Ok(());
                    }
                }
            }
        }

        let cost = estimate_index_cost(file_size, &Self::detect_language(rel_path));
        warn!(
            file = %rel_path,
            size = file_size,
            max_file_bytes,
            would_be_chunks = cost.chunks,
            would_be_summary_tokens = cost.summary_input_tokens,
            "File over the project size cap, recording it as skipped"
        );
        self.write_skip_marker(
            project,
            &memory_id,
            rel_path,
            &content_hash_value,
            "file_too_large",
            &[
                ("file_size", serde_json::json!(file_size)),
                ("max_file_bytes", serde_json::json!(max_file_bytes)),
                ("would_be_chunks", serde_json::json!(cost.chunks)),
                (
                    "would_be_summary_tokens",
                    serde_json::json!(cost.summary_input_tokens),
                ),
            ],
        )
        .await;
        count(false);
        Self::record_checkpoint(checkpoint, rel_path, &content_hash_value).await?;
        Ok(())
    }

    /// Pure helper for [`Self::unreadable_fingerprint`] so unit tests can
    /// verify sensitivity to mode, owner (uid/gid), size, mtime, Unix ctime,
    /// and process identity directly.
    fn unreadable_fingerprint_parts(
        size: u64,
        mtime_secs: i64,
        mtime_nanos: u32,
        unix: Option<UnixStatFingerprint<'_>>,
        readonly: bool,
    ) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"unreadable:");
        hasher.update(size.to_le_bytes());
        hasher.update(mtime_secs.to_le_bytes());
        hasher.update(mtime_nanos.to_le_bytes());
        if let Some(u) = unix {
            hasher.update(u.mode.to_le_bytes());
            hasher.update(u.uid.to_le_bytes());
            hasher.update(u.gid.to_le_bytes());
            hasher.update(u.ctime_secs.to_le_bytes());
            hasher.update(u.ctime_nanos.to_le_bytes());
            hasher.update(u.process_identity.as_bytes());
        } else {
            hasher.update([u8::from(readonly)]);
        }
        hex::encode(hasher.finalize())
    }

    /// Synthetic hash standing in for an unreadable file's stat identity.
    ///
    /// Covers mode, owner (uid/gid on Unix; readonly flag elsewhere), size,
    /// mtime (seconds and nanoseconds), Unix ctime (seconds and nanoseconds,
    /// catching POSIX ACL grants), and the server process's own UID/GID/groups
    /// (catching container UID changes). Any change invalidates the settled
    /// `unreadable` skip marker so the next pass tries to open the file again.
    fn unreadable_fingerprint(metadata: &std::fs::Metadata) -> String {
        let (mtime_secs, mtime_nanos) = file_mtime_secs_nanos(metadata);
        #[cfg(unix)]
        let unix_parts = {
            use std::os::unix::fs::MetadataExt;
            Some(UnixStatFingerprint {
                mode: metadata.mode(),
                uid: metadata.uid(),
                gid: metadata.gid(),
                ctime_secs: metadata.ctime(),
                ctime_nanos: metadata.ctime_nsec(),
                process_identity: process_unix_identity(),
            })
        };
        #[cfg(not(unix))]
        let unix_parts = None;
        Self::unreadable_fingerprint_parts(
            metadata.len(),
            mtime_secs,
            mtime_nanos,
            unix_parts,
            metadata.permissions().readonly(),
        )
    }

    #[cfg(test)]
    fn open_attempts(&self) -> usize {
        self.open_attempts.load(Ordering::Relaxed)
    }

    /// Record a file the indexer cannot open or read due to a persistent
    /// filesystem error (e.g. EACCES / permission denied).
    ///
    /// Settled skip (`transient: false` in health): unlike `index_failed`,
    /// the marker stores a synthetic `content_hash` derived from the file's
    /// mode, owner, size and mtime (`unreadable_fingerprint`). Subsequent
    /// passes skip the file before calling `File::open` until one of those
    /// stat fields changes (such as `chmod` or `chown`), at which point the
    /// next pass retries and indexes it.
    #[allow(clippy::too_many_arguments)]
    async fn mark_file_unreadable(
        &self,
        project: &Project,
        rel_path: &str,
        stat: Option<&std::fs::Metadata>,
        error: &std::io::Error,
        op: &str,
        job_id: &str,
        checkpoint: Option<&IndexJobCheckpoint>,
    ) -> Result<()> {
        let content_hash_value = match stat {
            Some(meta) => Self::unreadable_fingerprint(meta),
            None => {
                let mut hasher = Sha256::new();
                hasher.update(b"unreadable:no_stat:");
                hasher.update(error.to_string().as_bytes());
                #[cfg(unix)]
                hasher.update(process_unix_identity().as_bytes());
                hex::encode(hasher.finalize())
            }
        };
        let memory_id = Self::path_hash(&project.slug, rel_path);

        // Unchanged since the last pass (e.g. a force pass over a file that
        // is still unreadable): leave the existing marker alone rather than
        // rewriting it on every scan.
        {
            let hashes = self.file_hashes.read().await;
            if hashes
                .get(&project.slug)
                .is_some_and(|h| h.get(rel_path) == Some(&content_hash_value))
            {
                return Ok(());
            }
        }
        if let Ok(Some((existing_hash, _))) = self
            .memory_service
            .get_index_state(&project.id, &memory_id)
            .await
        {
            if existing_hash.as_deref() == Some(content_hash_value.as_str()) {
                let mut hashes = self.file_hashes.write().await;
                hashes
                    .entry(project.slug.clone())
                    .or_default()
                    .insert(rel_path.to_string(), content_hash_value);
                return Ok(());
            }
        }

        let error_text = unreadable_error_message(op, rel_path, error);
        warn!(
            file = %rel_path,
            error = %error_text,
            "File is unreadable, recording it as a settled skip"
        );
        let mut extra: Vec<(&str, serde_json::Value)> =
            vec![("error", serde_json::Value::String(error_text))];
        if let Some(meta) = stat {
            extra.push(("file_size", serde_json::json!(meta.len())));
        }
        if !job_id.is_empty() {
            extra.push(("job_id", serde_json::json!(job_id)));
        }
        self.write_skip_marker(
            project,
            &memory_id,
            rel_path,
            &content_hash_value,
            "unreadable",
            &extra,
        )
        .await;
        Self::record_checkpoint(checkpoint, rel_path, &content_hash_value).await?;
        Ok(())
    }

    /// SHA-256 of an open file, read in fixed-size blocks on the blocking
    /// pool: the same hash `content_hash` gives the decoded text (a UTF-8
    /// string's bytes are the file's bytes) and the binary marker gives
    /// raw bytes, in constant memory and without holding a runtime worker
    /// (issue #49). `Ok(None)` when the file holds more than
    /// `expected_len` bytes: it grew since the stat, so it changed.
    async fn stream_content_hash(handle: fs::File, expected_len: u64) -> Result<Option<String>> {
        let file = handle.into_std().await;
        tokio::task::spawn_blocking(move || -> std::io::Result<Option<String>> {
            use std::io::Read;
            const BLOCK: usize = 64 * 1024;
            let mut reader = file.take(expected_len.saturating_add(1));
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; BLOCK];
            let mut total: u64 = 0;
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                total += n as u64;
                if total > expected_len {
                    return Ok(None);
                }
                hasher.update(&buf[..n]);
            }
            Ok(Some(hex::encode(hasher.finalize())))
        })
        .await
        .map_err(|e| Error::Internal(format!("Hash task failed: {}", e)))?
        .map_err(|e| Error::Internal(format!("Failed to read file for hashing: {}", e)))
    }

    /// Record a file whose indexing failed, so it does not read as healthy.
    ///
    /// Deliberately unlike the other markers: it stores no `content_hash`,
    /// so change detection finds nothing to match and the next pass
    /// re-indexes the file. The row exists to be counted, not to settle the
    /// question. It is excluded from search (it holds no content), and it
    /// is replaced by the real memories as soon as a pass succeeds.
    ///
    /// Not written for [`Error::EmbeddingUnavailable`] or
    /// [`Error::LlmUnavailable`]: those mean the provider is down, not that
    /// the file is bad. Those files must be left exactly as they were for the
    /// retry, and the job pauses until recovery.
    ///
    /// Durability (issue #48): once written, the marker survives the start
    /// of a later re-attempt — the per-file cleanup keeps it — so only a
    /// resolution replaces it: the real rows upsert over its id on
    /// success, and this function rewrites it (same id, upsert) on another
    /// failure.
    async fn mark_file_failed(
        &self,
        project: &Project,
        rel_path: &str,
        error: &Error,
        job_id: &str,
    ) {
        if let Some(hashes) = self.file_hashes.write().await.get_mut(&project.slug) {
            hashes.remove(rel_path);
        }
        let memory_id = Self::path_hash(&project.slug, rel_path);
        let mut metadata = HashMap::new();
        metadata.insert("index_failed".to_string(), serde_json::Value::Bool(true));
        metadata.insert(
            "failure_stage".to_string(),
            serde_json::Value::String(failure_stage(error).to_string()),
        );
        metadata.insert(
            "error".to_string(),
            serde_json::Value::String(crate::db::sanitise_index_error(
                error,
                project.root_path.as_deref(),
            )),
        );
        metadata.insert(
            "failed_at".to_string(),
            serde_json::Value::String(Utc::now().to_rfc3339()),
        );
        if !job_id.is_empty() {
            metadata.insert(
                "job_id".to_string(),
                serde_json::Value::String(job_id.to_string()),
            );
        }
        if let Err(e) = self
            .memory_service
            .add_index_skip_marker(&project.id, &memory_id, rel_path, metadata)
            .await
        {
            warn!(file = %rel_path, error = %e, "Failed to persist index-failure marker");
        }
    }

    /// Write a lightweight "done, nothing to index" record for a file.
    ///
    /// Stores the content hash and index version (so change detection skips
    /// the file on later passes) as a SQLite-only row: no LLM call, no
    /// embedding, no Qdrant vector (issue #37). Existing memories for the
    /// path — a file that shrank below the indexing threshold, or an old
    /// marker with a stray vector — are removed first so nothing stale
    /// survives; an `index_failed` marker is kept and upserted over instead
    /// (issue #48), so an interruption between the delete and the write
    /// cannot strip a known-failure record without a resolution replacing
    /// it. `reason` lands in the metadata as a `true` flag (one of
    /// [`SKIP_MARKER_REASONS`]), and `extra` carries whatever numbers make
    /// the decision auditable — the file's size and the cap that rejected
    /// it, for instance.
    async fn write_skip_marker(
        &self,
        project: &Project,
        memory_id: &str,
        rel_path: &str,
        content_hash_value: &str,
        reason: &str,
        extra: &[(&str, serde_json::Value)],
    ) {
        // In-memory cache (survives within this server session)
        {
            let mut hashes = self.file_hashes.write().await;
            let project_hashes = hashes
                .entry(project.slug.clone())
                .or_insert_with(HashMap::new);
            project_hashes.insert(rel_path.to_string(), content_hash_value.to_string());
        }
        if let Err(e) = self
            .memory_service
            .delete_by_file_path_keeping_failure_marker(&project.id, &project.slug, rel_path)
            .await
        {
            warn!(file = %rel_path, error = %e, "Failed to clean up old memories before skip marker");
        }
        let mut skip_metadata = HashMap::new();
        skip_metadata.insert(
            "content_hash".to_string(),
            serde_json::Value::String(content_hash_value.to_string()),
        );
        skip_metadata.insert(reason.to_string(), serde_json::Value::Bool(true));
        skip_metadata.insert(
            "index_version".to_string(),
            serde_json::Value::Number(INDEX_FORMAT_VERSION.into()),
        );
        for (key, value) in extra {
            skip_metadata.insert((*key).to_string(), value.clone());
        }
        if let Err(e) = self
            .memory_service
            .add_index_skip_marker(&project.id, memory_id, rel_path, skip_metadata)
            .await
        {
            warn!(file = %rel_path, error = %e, "Failed to persist skip marker");
        }
    }

    /// Store one indexed memory, stalling in place while the embedding
    /// provider is unavailable.
    ///
    /// Mirrors the LLM wait-for-recovery in `index_file_inner` (the v0.5.18
    /// lesson: transient dependency outages must pause work, not convert
    /// into per-item failures). The add is atomic — a failed attempt
    /// persists nothing — so re-attempting is always safe, and the file's
    /// LLM summaries stay in hand instead of being re-bought on a retry
    /// pass. Re-attempts are gated on the embedding breaker turning
    /// optimistic (about once a minute), so a stalled walk probes the
    /// provider instead of hammering it. When the patience window expires
    /// the EmbeddingUnavailable error propagates, the walk stops, and the
    /// job pauses until the provider recovers.
    ///
    /// Only the transient class waits. A deterministic input rejection
    /// arrives as `Error::Embedding` (issue #53) and falls straight
    /// through to the caller: retrying the identical input cannot succeed,
    /// so the file is marked failed and the pass continues.
    async fn add_for_indexing_with_embed_wait(
        &self,
        project: &Project,
        job_id: &str,
        create: MemoryCreate,
        auto_metadata: bool,
        cancel: Option<&CancellationFlag>,
    ) -> Result<crate::models::Memory> {
        const EMBED_WAIT_PATIENCE_SECS: u64 = 300;
        const EMBED_WAIT_POLL_SECS: u64 = 5;

        let wait_start = std::time::Instant::now();
        let mut logged = false;
        loop {
            match self
                .memory_service
                .add_for_indexing_job(
                    &project.id,
                    &project.slug,
                    job_id,
                    create.clone(),
                    auto_metadata,
                )
                .await
            {
                Err(Error::EmbeddingUnavailable(msg)) => {
                    let cancelled = cancel.is_some_and(|flag| flag.load(Ordering::Relaxed));
                    if cancelled || wait_start.elapsed().as_secs() > EMBED_WAIT_PATIENCE_SECS {
                        return Err(Error::EmbeddingUnavailable(msg));
                    }
                    if !logged {
                        warn!(
                            error = %msg,
                            "Embedding provider unavailable, waiting for recovery before storing memory"
                        );
                        logged = true;
                    }
                    // Hold until the breaker turns optimistic, cancellation
                    // wins, or patience runs out (checked at the top of the
                    // next iteration).
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(EMBED_WAIT_POLL_SECS))
                            .await;
                        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
                            || wait_start.elapsed().as_secs() > EMBED_WAIT_PATIENCE_SECS
                            || self.memory_service.embeddings_available().await
                        {
                            break;
                        }
                    }
                }
                other => return other,
            }
        }
    }

    /// Delete the memories an attempt is about to replace (summary + old
    /// chunks), but KEEP an index_failed marker (issue #48).
    ///
    /// The outcome of the attempt is not known until its rows are stored: if
    /// it is interrupted (container restart mid-pass, provider stall), a
    /// deleted marker is gone with no outcome to replace it, the next pass's
    /// pre-walk snapshot forgets the path, and the job retries LLM work on a
    /// failure it already knew about. The marker holds no metadata
    /// content_hash, so it never satisfies change detection; it is replaced
    /// when the attempt resolves: by the real rows on success (they upsert
    /// over its id) or by mark_file_failed on failure.
    async fn clear_replaced_memories(&self, project: &Project, rel_path: &str) {
        match self
            .memory_service
            .delete_by_file_path_keeping_failure_marker(&project.id, &project.slug, rel_path)
            .await
        {
            Ok(deleted) if deleted > 0 => {
                info!(file = %rel_path, deleted = deleted, "Cleaned up old memories for changed file");
            }
            Ok(_) => {}
            Err(e) => {
                warn!(file = %rel_path, error = %e, "Failed to clean up old memories (proceeding anyway)");
            }
        }
    }

    /// Index a file's raw content as a single memory, without chunking or
    /// LLM summarisation.
    ///
    /// Used when the chunker produces nothing for a file that passed
    /// min_file_chars (e.g. a one-line note): such files have real content
    /// that should be searchable, so the content is embedded as its own
    /// summary instead of being written off with a skip marker.
    #[allow(clippy::too_many_arguments)]
    async fn index_file_raw(
        &self,
        content: &str,
        rel_path: &str,
        language: &str,
        memory_id: &str,
        content_hash_value: &str,
        file_path: &Path,
        root: &Path,
        project: &Project,
        author: Option<&str>,
        job_id: &str,
        git_dates: Option<&HashMap<String, fold_git::GitFileDates>>,
        cancel: Option<&CancellationFlag>,
    ) -> Result<bool> {
        let resolved = Self::resolve_file_dates(file_path, root, rel_path, None, git_dates).await;

        let mut metadata = HashMap::new();
        metadata.insert(
            "content_hash".to_string(),
            serde_json::Value::String(content_hash_value.to_string()),
        );
        metadata.insert("raw_content".to_string(), serde_json::Value::Bool(true));
        metadata.insert(
            "index_version".to_string(),
            serde_json::Value::Number(INDEX_FORMAT_VERSION.into()),
        );

        let title = rel_path.rsplit('/').next().unwrap_or(rel_path).to_string();

        // Bound the embedded copy to the provider input budget (#53); the
        // stored content stays whole.
        let (embed_text, embed_bounded) =
            bounded_embedding_text(content, "", EMBED_INPUT_BYTE_BUDGET);
        if embed_bounded {
            debug!(
                file = %rel_path,
                content_bytes = content.len(),
                embedded_bytes = embed_text.len(),
                budget = EMBED_INPUT_BYTE_BUDGET,
                "Embedding input bounded to the provider token budget"
            );
        }

        let create = MemoryCreate {
            id: Some(memory_id.to_string()),
            memory_type: MemoryType::Codebase,
            content: content.to_string(),
            embedding_content: embed_bounded.then_some(embed_text),
            author: author.map(String::from),
            title: Some(title),
            context: Some(format!(
                "Source file: {} (raw content, no chunks)",
                rel_path
            )),
            file_path: Some(rel_path.to_string()),
            language: if language.is_empty() {
                None
            } else {
                Some(language.to_string())
            },
            source: Some(MemorySource::File),
            metadata,
            created_at: resolved.created_at,
            updated_at: resolved.updated_at,
            ..Default::default()
        };

        self.add_for_indexing_with_embed_wait(project, job_id, create, false, cancel)
            .await?;

        // Update hash cache
        {
            let mut hashes = self.file_hashes.write().await;
            let project_hashes = hashes
                .entry(project.slug.clone())
                .or_insert_with(HashMap::new);
            project_hashes.insert(rel_path.to_string(), content_hash_value.to_string());
        }

        Ok(true)
    }

    /// Index a file using the chunk-first approach.
    ///
    /// 1. Chunk the content using the chunker service
    /// 2. LLM summarises the chunks (title + summary), except those a changed
    ///    file still holds word for word, which keep the summary they have
    /// 3. LLM produces an overall file summary from the chunk summaries
    /// 4. Create the Memory record with the file-level summary
    /// 5. Store chunks (with LLM-generated titles) and embed everything
    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_arguments)]
    async fn index_file_chunked(
        &self,
        content: &str,
        rel_path: &str,
        language: &str,
        memory_id: &str,
        content_hash_value: &str,
        file_path: &Path,
        root: &Path,
        project: &Project,
        author: Option<&str>,
        force: bool,
        job_id: &str,
        git_dates: Option<&HashMap<String, fold_git::GitFileDates>>,
        cancel: Option<&CancellationFlag>,
        reuse_counters: Option<&PassCounters>,
    ) -> Result<bool> {
        let file_rss_start = process_memory_mb().unwrap_or(0.0);
        let file_start = std::time::Instant::now();
        info!(
            file = %rel_path,
            size = content.len(),
            rss = %rss_label(),
            "MEMORY_PROFILE: file start"
        );

        // Step 1: Chunk the content
        info!(
            file = %rel_path,
            language = %language,
            size = content.len(),
            rss = %rss_label(),
            "MEMORY_PROFILE: before chunking"
        );
        let chunk_start = std::time::Instant::now();
        // Chunking is CPU-bound and proportional to file size. Under the
        // 25 MB cap (#43) several multi-megabyte files can chunk at once;
        // on a production instance that pinned every runtime worker, /health
        // starved, the healthcheck failed three times and the container
        // watchdog force-restarted fold mid-pass (issue #49). Run it on the
        // blocking pool so the runtime stays responsive whatever the file
        // sizes and concurrency. The content clone is transient and small
        // next to the owned copies the chunker produces anyway.
        // The section hashes scan the same bytes, so they are taken there too.
        let (mut code_chunks, section_hashes) = {
            let chunker = Arc::clone(&self.chunker);
            let content_owned = content.to_string();
            let language_owned = language.to_string();
            tokio::task::spawn_blocking(move || {
                let chunks = chunker.sections(&content_owned, &language_owned);
                let hashes: Vec<String> = chunks
                    .iter()
                    .map(|c| Self::content_hash(&c.content))
                    .collect();
                (chunks, hashes)
            })
            .await
            .map_err(|e| Error::Internal(format!("Chunking task failed for {}: {}", rel_path, e)))?
        };
        let chunk_ms = chunk_start.elapsed().as_millis() as u64;
        if code_chunks.is_empty() {
            // The file passed min_file_chars, so it has real content even
            // though the chunker found nothing (e.g. a one-line note). Index
            // the raw content as a single memory — the same embedding cost
            // the old skip marker spent on its placeholder, but the content
            // becomes searchable (issue #37).
            info!(file = %rel_path, "No chunks produced, indexing raw content directly");
            self.clear_replaced_memories(project, rel_path).await;
            return self
                .index_file_raw(
                    content,
                    rel_path,
                    language,
                    memory_id,
                    content_hash_value,
                    file_path,
                    root,
                    project,
                    author,
                    job_id,
                    git_dates,
                    cancel,
                )
                .await;
        }

        let total_chunks = code_chunks.len();
        let chunks_content_bytes: usize = code_chunks.iter().map(|c| c.content.len()).sum();
        info!(
            file = %rel_path,
            chunks = total_chunks,
            chunks_bytes = chunks_content_bytes,
            chunk_ms,
            rss = %rss_label(),
            "MEMORY_PROFILE: after chunking"
        );

        // Reuse existing LLM summaries across projects when an identical file
        // (same source content hash, language, and chunk line ranges) is already
        // indexed. A copy indexed in format 1 was cut elsewhere, so it matches
        // only where the cuts happen to agree.
        let chunk_ranges: Vec<(i32, i32)> = code_chunks
            .iter()
            .map(|c| (c.start_line as i32, c.end_line as i32))
            .collect();
        let reused = if !force {
            self.memory_service
                .find_reusable_file_summary(
                    content_hash_value,
                    language,
                    &chunk_ranges,
                    &section_hashes,
                    &project.id,
                    rel_path,
                )
                .await
                .unwrap_or_else(|e| {
                    warn!(file = %rel_path, error = %e, "Summary reuse lookup failed; summarising");
                    None
                })
        } else {
            None
        };
        let reused_summary = reused.is_some();
        if reused_summary {
            if let Some(c) = reuse_counters {
                c.hits.fetch_add(1, Ordering::Relaxed);
            }
            info!(
                project = %project.slug,
                job_id = %job_id,
                file = %rel_path,
                chunks = total_chunks,
                "Summary reuse hit"
            );
        } else {
            if let Some(c) = reuse_counters {
                c.misses.fetch_add(1, Ordering::Relaxed);
            }
            info!(
                project = %project.slug,
                job_id = %job_id,
                file = %rel_path,
                chunks = total_chunks,
                force,
                "Summary reuse miss, summarising with LLM"
            );
        }

        // A changed file keeps the summary of every section whose source text
        // is still in it, wherever the section now sits, so a small edit to a
        // big file pays for the sections it touched and the file summary. A
        // force pass asked for new summaries and gets them. A single-section
        // file has nothing to keep once it changed.
        let mut known_summaries: Vec<Option<(String, String)>> = vec![None; total_chunks];
        if !force && !reused_summary && total_chunks > 1 {
            match self
                .memory_service
                .section_summaries_by_source_hash(&project.id, rel_path, language)
                .await
            {
                Ok(stored) => {
                    for (known, hash) in known_summaries.iter_mut().zip(&section_hashes) {
                        *known = stored.get(hash).cloned();
                    }
                }
                Err(e) => {
                    warn!(file = %rel_path, error = %e, "Section summary lookup failed; summarising the whole file");
                }
            }
        }
        let sections_kept = known_summaries.iter().flatten().count();
        if sections_kept > 0 {
            info!(
                project = %project.slug,
                job_id = %job_id,
                file = %rel_path,
                sections = total_chunks,
                kept = sections_kept,
                summarising = total_chunks - sections_kept,
                "Unchanged sections keep their summaries"
            );
        }

        let llm_route = self.llm.route_for_project(&project.id).await;
        let llm_slot = if !reused_summary {
            match self.wait_for_llm_slot(&llm_route, rel_path, cancel).await? {
                Some(slot) => Some(slot),
                None => return Ok(false),
            }
        } else {
            None
        };

        // Step 2: LLM summarises the chunks. Summaries dominate per-file wall
        // time, so chunks are batched into one prompt per chunk_summary_batch
        // sections. The local buffer feeds a process-wide semaphore shared by
        // every file and project job. `buffered` keeps results in order and
        // `try_collect` fails fast on the first error.
        let indexing_cfg = &crate::config::config().indexing;
        let summary_concurrency = indexing_cfg
            .effective_chunk_summary_concurrency(self.llm.is_local_on(&llm_route).await);
        let batch_size = indexing_cfg.chunk_summary_batch.max(1);
        let summarise_start = std::time::Instant::now();
        // Box the per-batch futures: the opaque closure/future type otherwise
        // fails higher-ranked lifetime inference ("FnOnce is not general
        // enough") once this future passes through the job worker's
        // tokio::spawn. Boxing is noise next to multi-second LLM calls.
        // Group chunks into batches capped by BOTH section count and total
        // content size, so one prompt never approaches a provider's context
        // limit even when every section is maximal. The per-section char cap
        // mirrors the truncation summarize_chunk applies.
        const SECTION_CHAR_CAP: usize = 16_000;
        const BATCH_CHAR_BUDGET: usize = 48_000; // ≈12k input tokens of sections

        // A kept section ends the batch before it, so every batch is a run of
        // neighbouring sections and the prompt's section numbers stay true.
        let mut batches: Vec<(usize, Vec<&str>)> = Vec::new();
        let mut batch_open = false;
        let mut batch_chars = 0usize;
        for (i, chunk) in code_chunks.iter().enumerate() {
            if known_summaries[i].is_some() {
                batch_open = false;
                continue;
            }
            let len = chunk.content.len().min(SECTION_CHAR_CAP);
            match batches.last_mut() {
                Some((_, contents))
                    if batch_open
                        && contents.len() < batch_size
                        && batch_chars + len <= BATCH_CHAR_BUDGET =>
                {
                    contents.push(chunk.content.as_str());
                    batch_chars += len;
                }
                _ => {
                    batches.push((i, vec![chunk.content.as_str()]));
                    batch_open = true;
                    batch_chars = len;
                }
            }
        }
        // When the whole file fits in one batch (most files), a single
        // combined call returns the section summaries AND the file-level
        // summary, removing the separate summarize_large_file round-trip.
        let mut combined_file_summary: Option<crate::models::CodeSummary> =
            reused.as_ref().map(|r| r.file_summary.clone());
        let chunk_summaries: Vec<(String, String)> = if let Some(reused) = reused {
            reused.chunk_summaries
        } else if batches.len() == 1 && sections_kept == 0 {
            let contents = &batches[0].1;
            let combined = {
                let _summary_permit = self.acquire_summary_slot().await;
                self.llm
                    .try_summarize_file_single_batch(
                        &project.id,
                        job_id,
                        contents,
                        rel_path,
                        language,
                        content.len(),
                    )
                    .await?
            };
            match combined {
                Some((sections, file_summary)) => {
                    combined_file_summary = Some(file_summary);
                    sections
                }
                // Unusable combined reply: fall back to the two-step path
                // (the batch call has its own halving fallback).
                None => {
                    let _summary_permit = self.acquire_summary_slot().await;
                    self.llm
                        .summarize_chunks_batch(
                            &project.id,
                            job_id,
                            contents,
                            0,
                            total_chunks,
                            rel_path,
                        )
                        .await
                        .map_err(|e| match e {
                            Error::LlmUnavailable(_) => e,
                            other => Error::Llm(format!(
                                "Failed to summarise sections 1-{}/{} of {}: {}",
                                contents.len(),
                                total_chunks,
                                rel_path,
                                other
                            )),
                        })?
                }
            }
        } else {
            let first_indices: Vec<usize> = batches.iter().map(|(first, _)| *first).collect();
            let summary_futures: Vec<_> = batches
                .into_iter()
                .map(|(first_index, contents)| {
                    let fut: futures::future::BoxFuture<'_, Result<Vec<(String, String)>>> =
                        Box::pin(async move {
                            let last = first_index + contents.len();
                            let _summary_permit = self.acquire_summary_slot().await;
                            self.llm
                                .summarize_chunks_batch(
                                    &project.id,
                                    job_id,
                                    &contents,
                                    first_index,
                                    total_chunks,
                                    rel_path,
                                )
                                .await
                                .map_err(|e| match e {
                                    Error::LlmUnavailable(_) => e,
                                    other => Error::Llm(format!(
                                        "Failed to summarise sections {}-{}/{} of {}: {}",
                                        first_index + 1,
                                        last,
                                        total_chunks,
                                        rel_path,
                                        other
                                    )),
                                })
                        });
                    fut
                })
                .collect();
            let summarised = stream::iter(summary_futures)
                .buffered(summary_concurrency)
                .try_collect::<Vec<Vec<(String, String)>>>()
                .await?;
            for (first_index, summaries) in first_indices.into_iter().zip(summarised) {
                for (known, summary) in known_summaries[first_index..].iter_mut().zip(summaries) {
                    *known = Some(summary);
                }
            }
            known_summaries
                .into_iter()
                .map(Option::unwrap_or_default)
                .collect()
        };
        if let Some(c) = reuse_counters.filter(|_| !reused_summary) {
            c.sections_kept.fetch_add(sections_kept, Ordering::Relaxed);
            c.sections_summarised
                .fetch_add(total_chunks - sections_kept, Ordering::Relaxed);
        }

        let summarise_ms = summarise_start.elapsed().as_millis() as u64;
        let summaries_bytes: usize = chunk_summaries.iter().map(|(t, s)| t.len() + s.len()).sum();
        info!(
            file = %rel_path,
            chunks = total_chunks,
            summaries_bytes,
            summarise_ms,
            avg_ms_per_chunk = if total_chunks > 0 { summarise_ms / total_chunks as u64 } else { 0 },
            rss = %rss_label(),
            "MEMORY_PROFILE: after chunk summarisation"
        );

        // Step 3: Update chunk node_names with LLM-generated titles
        for (i, chunk) in code_chunks.iter_mut().enumerate() {
            if let Some((title, _)) = chunk_summaries.get(i) {
                if !title.is_empty() {
                    chunk.node_name = Some(title.clone());
                }
            }
        }

        // Step 4: file-level summary — already produced by the combined call
        // for single-batch files; synthesised from chunk summaries otherwise.
        let file_summary_start = std::time::Instant::now();
        let code_summary = match combined_file_summary {
            Some(s) => s,
            None => {
                let _summary_permit = self.acquire_summary_slot().await;
                self.llm
                    .summarize_large_file(
                        &project.id,
                        job_id,
                        rel_path,
                        language,
                        &chunk_summaries,
                        content.len(),
                        total_chunks,
                    )
                    .await?
            }
        };
        let file_summary_ms = file_summary_start.elapsed().as_millis() as u64;
        let store_start = std::time::Instant::now();

        let title = code_summary.title;
        let summary_content = code_summary.summary;
        let keywords = code_summary.keywords;
        let tags = code_summary.tags;
        let created_date = code_summary.created_date;

        if summary_content.trim().is_empty() {
            return Err(Error::Llm("LLM returned empty summary".to_string()));
        }

        let resolved = Self::resolve_file_dates(
            file_path,
            root,
            &rel_path,
            created_date.as_deref(),
            git_dates,
        )
        .await;

        // Every summary is in hand: only now do the file's old memories go. An
        // attempt that stops earlier (provider outage, pause, restart) leaves
        // them searchable, and the next one can still keep their summaries.
        self.clear_replaced_memories(project, rel_path).await;

        // Step 5-6: Only create a file-level sentinel memory when there are
        // multiple chunks. For single-chunk files the chunk IS the file —
        // a separate summary would be redundant.
        if total_chunks > 1 {
            let mut metadata = HashMap::new();
            metadata.insert(
                "content_hash".to_string(),
                serde_json::Value::String(content_hash_value.to_string()),
            );
            metadata.insert("is_file_summary".to_string(), serde_json::Value::Bool(true));
            metadata.insert(
                "chunk_count".to_string(),
                serde_json::Value::Number(total_chunks.into()),
            );
            metadata.insert(
                "index_version".to_string(),
                serde_json::Value::Number(INDEX_FORMAT_VERSION.into()),
            );
            if let Some(ref date) = created_date {
                metadata.insert(
                    "original_date".to_string(),
                    serde_json::Value::String(date.clone()),
                );
            }

            let create = MemoryCreate {
                id: Some(memory_id.to_string()),
                memory_type: MemoryType::Codebase,
                content: summary_content,
                author: author.map(String::from),
                title: Some(title),
                keywords,
                tags,
                context: Some(format!(
                    "Source file: {} ({} chunks, {} bytes)",
                    rel_path,
                    total_chunks,
                    content.len()
                )),
                file_path: Some(rel_path.to_string()),
                language: if language.is_empty() {
                    None
                } else {
                    Some(language.to_string())
                },
                source: Some(MemorySource::File),
                metadata,
                created_at: resolved.created_at,
                updated_at: resolved.updated_at,
                ..Default::default()
            };

            let memory = self
                .add_for_indexing_with_embed_wait(project, job_id, create, false, cancel)
                .await?;

            info!(
                memory_id = %memory.id,
                file = %rel_path,
                rss = %rss_label(),
                "MEMORY_PROFILE: after file summary stored + embedded"
            );

            // Auto-link (skip LLM link suggestions on reused files so a hit makes zero LLM calls)
            if let Some(ref linker) = self.linker {
                let link_result = if reused_summary || content.len() <= LLM_LINK_MIN_FILE_BYTES {
                    linker
                        .auto_link_without_llm_for_indexing_job(
                            &project.id,
                            &project.slug,
                            &memory.id,
                            0.70,
                            job_id,
                        )
                        .await
                } else {
                    linker
                        .auto_link_for_indexing_job(
                            &project.id,
                            &project.slug,
                            &memory.id,
                            0.70,
                            job_id,
                        )
                        .await
                };
                match link_result {
                    Ok(result) => {
                        info!(
                            memory_id = %memory.id,
                            links_created = result.links_created,
                            "Auto-link completed"
                        );
                    }
                    Err(e) => {
                        warn!(memory_id = %memory.id, error = %e, "Auto-linking failed");
                    }
                }
            }
        }

        // Step 7: Create chunk memories (each chunk becomes its own memory)
        for (i, chunk) in code_chunks.iter().enumerate() {
            // For single-chunk files, use the file-level memory_id (no #chunk-N suffix).
            // This ensures the DB change-detection lookup (which uses the file-level ID)
            // finds the content_hash and skips unchanged files on subsequent scans.
            let chunk_memory_id = if total_chunks == 1 {
                memory_id.to_string()
            } else {
                Self::path_hash(&project.slug, &format!("{}#chunk-{}", rel_path, i))
            };
            let (chunk_title, chunk_summary) = chunk_summaries
                .get(i)
                .map(|(t, s)| (t.clone(), s.clone()))
                .unwrap_or_else(|| {
                    (
                        chunk
                            .node_name
                            .clone()
                            .unwrap_or_else(|| format!("Chunk {}", i + 1)),
                        String::new(),
                    )
                });

            // Memory content = LLM summary (matching system convention: content is the summary,
            // file_path + line_start/line_end point to the source).
            // Embedding = raw text + summary combined (for accurate vector
            // search), bounded to the provider's input token budget so an
            // oversized text never reaches the provider as a 400 (#53).
            let (embed_text, embed_bounded) =
                bounded_embedding_text(&chunk.content, &chunk_summary, EMBED_INPUT_BYTE_BUDGET);
            if embed_bounded {
                debug!(
                    file = %rel_path,
                    chunk = i + 1,
                    chunk_bytes = chunk.content.len(),
                    summary_bytes = chunk_summary.len(),
                    embedded_bytes = embed_text.len(),
                    budget = EMBED_INPUT_BYTE_BUDGET,
                    "Embedding input bounded to the provider token budget"
                );
            }
            let (chunk_content, chunk_embedding) = if chunk_summary.is_empty() {
                // No summary: the chunk itself is stored and embedded; an
                // explicit embedding copy is only needed when bounding cut it.
                (chunk.content.clone(), embed_bounded.then_some(embed_text))
            } else {
                (chunk_summary, Some(embed_text))
            };

            let mut chunk_metadata = HashMap::new();
            chunk_metadata.insert(
                "content_hash".to_string(),
                serde_json::Value::String(content_hash_value.to_string()),
            );
            chunk_metadata.insert(
                "chunk_index".to_string(),
                serde_json::Value::Number(i.into()),
            );
            // What the summary was made from: a later edit of the file keeps
            // this summary for as long as this text stays in the file.
            chunk_metadata.insert(
                SECTION_HASH_KEY.to_string(),
                serde_json::Value::String(section_hashes[i].clone()),
            );
            chunk_metadata.insert(
                "index_version".to_string(),
                serde_json::Value::Number(INDEX_FORMAT_VERSION.into()),
            );
            chunk_metadata.insert(
                "node_type".to_string(),
                serde_json::Value::String(chunk.node_type.clone()),
            );
            if let Some(ref name) = chunk.node_name {
                chunk_metadata.insert(
                    "node_name".to_string(),
                    serde_json::Value::String(name.clone()),
                );
            }

            let chunk_create = MemoryCreate {
                id: Some(chunk_memory_id),
                memory_type: MemoryType::Codebase,
                content: chunk_content,
                embedding_content: chunk_embedding,
                author: author.map(String::from),
                title: Some(chunk_title),
                keywords: Vec::new(),
                tags: Vec::new(),
                context: Some(format!("Chunk {} of {}: {}", i + 1, total_chunks, rel_path)),
                file_path: Some(rel_path.to_string()),
                language: if language.is_empty() {
                    None
                } else {
                    Some(language.to_string())
                },
                source: Some(MemorySource::File),
                metadata: chunk_metadata,
                line_start: Some(chunk.start_line as i32),
                line_end: Some(chunk.end_line as i32),
                created_at: resolved.created_at,
                updated_at: resolved.updated_at,
                ..Default::default()
            };

            match self
                .add_for_indexing_with_embed_wait(project, job_id, chunk_create, false, cancel)
                .await
            {
                Ok(chunk_mem) => {
                    debug!(
                        memory_id = %chunk_mem.id,
                        chunk = i + 1,
                        file = %rel_path,
                        "Created chunk memory"
                    );
                }
                Err(e) => {
                    // A partially stored file must not survive: the rows
                    // already written carry the current content_hash, so
                    // change detection would skip the file forever while its
                    // remaining chunks stay unsearchable (issue #39). Clear
                    // the file's state so the next pass retries it whole,
                    // and fail the file so the pass counts it. Any
                    // index_failed marker is kept (issue #48) so an
                    // interruption between this cleanup and the caller's
                    // mark_file_failed cannot strip the file's known-failure
                    // record. (A multi-chunk file whose sentinel was already
                    // stored has upserted over the marker by now; for it the
                    // record is rewritten by mark_file_failed as before.)
                    warn!(
                        file = %rel_path,
                        chunk = i + 1,
                        error = %e,
                        "Failed to create chunk memory; clearing partial file state for retry"
                    );
                    if let Err(del) = self
                        .memory_service
                        .delete_by_file_path_keeping_failure_marker(
                            &project.id,
                            &project.slug,
                            rel_path,
                        )
                        .await
                    {
                        warn!(
                            file = %rel_path,
                            error = %del,
                            "Failed to clear partial file state after chunk failure"
                        );
                    }
                    return Err(e);
                }
            }
        }

        let file_rss_end = process_memory_mb().unwrap_or(0.0);
        let file_rss_delta = file_rss_end - file_rss_start;
        let has_sentinel = total_chunks > 1;
        info!(
            file = %rel_path,
            sentinel = has_sentinel,
            chunk_count = total_chunks,
            chunk_ms,
            summarise_ms,
            file_summary_ms,
            store_ms = store_start.elapsed().as_millis() as u64,
            total_ms = file_start.elapsed().as_millis() as u64,
            rss = %rss_label(),
            rss_delta_mb = format!("{:+.1}", file_rss_delta),
            "MEMORY_PROFILE: file complete ({} + {} chunks)",
            if has_sentinel { "1 summary" } else { "no summary" },
            total_chunks
        );

        // Update hash cache
        {
            let mut hashes = self.file_hashes.write().await;
            let project_hashes = hashes
                .entry(project.slug.clone())
                .or_insert_with(HashMap::new);
            project_hashes.insert(rel_path.to_string(), content_hash_value.to_string());
        }

        if let Some((true, llm_work_start)) = llm_slot {
            // Half speed: idle for as long as the file took to process
            tokio::time::sleep(llm_work_start.elapsed()).await;
        }

        Ok(true)
    }

    /// True for agent-memory markdown files stored under `fold/`.
    fn is_fold_memory_path(rel_path: &str) -> bool {
        rel_path.starts_with("fold/") && rel_path.ends_with(".md")
    }

    /// Index a memory from the fold/ directory.
    ///
    /// Files in fold/ are agent memories with YAML frontmatter. They are imported
    /// without LLM summarisation, using the metadata from the frontmatter directly.
    async fn index_fold_memory(
        &self,
        content: &str,
        rel_path: &str,
        project: &Project,
        _root: &Path,
        job_id: &str,
        cancel: Option<&CancellationFlag>,
    ) -> Result<bool> {
        // Parse the frontmatter to extract memory metadata
        let (storage_memory, body) = match self.fold_storage.parse_memory_file(content) {
            Ok(result) => result,
            Err(e) => {
                debug!(file = %rel_path, error = %e, "Failed to parse fold memory, skipping");
                return Ok(false);
            }
        };

        // Skip if body is empty
        if body.trim().is_empty() {
            debug!(file = %rel_path, "Skipping fold memory with empty content");
            return Ok(false);
        }

        // Check if memory already exists in database
        if let Ok(Some(_existing)) = self
            .memory_service
            .get(&project.id, &storage_memory.id)
            .await
        {
            debug!(
                file = %rel_path,
                memory_id = %storage_memory.id,
                "Fold memory already exists in database, skipping"
            );
            return Ok(false);
        }

        // Convert memory type from string
        let memory_type =
            MemoryType::from_str(&storage_memory.memory_type).unwrap_or(MemoryType::General);

        // Parse tags from storage memory
        let tags = storage_memory.tags_vec();

        info!(
            file = %rel_path,
            memory_id = %storage_memory.id,
            title = ?storage_memory.title,
            memory_type = %memory_type.as_str(),
            "Importing fold memory"
        );

        // Create memory - note source is Agent, not File
        let create = MemoryCreate {
            id: Some(storage_memory.id.clone()),
            slug: storage_memory.slug.clone(),
            memory_type,
            content: body.clone(),
            author: storage_memory.author.clone(),
            title: storage_memory.title.clone(),
            keywords: Vec::new(), // Will be analysed by memory service if auto_metadata=true
            tags,
            context: None,
            file_path: Some(rel_path.to_string()),
            language: Some("markdown".to_string()),
            source: Some(MemorySource::Agent), // Mark as agent memory, not file
            metadata: HashMap::new(),
            ..Default::default()
        };

        // Add memory to database and vector store
        // auto_metadata=true will analyse content for keywords/context
        let memory = self
            .add_for_indexing_with_embed_wait(project, job_id, create, true, cancel)
            .await?;

        info!(
            memory_id = %memory.id,
            title = ?memory.title,
            "Imported fold memory"
        );

        Ok(true)
    }

    /// Search indexed codebase.
    pub async fn search_code(
        &self,
        project_id: &str,
        project_slug: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<crate::models::MemorySearchResult>> {
        self.memory_service
            .search(project_id, project_slug, query, limit)
            .await
    }

    /// Clear file hash cache for a project.
    pub async fn clear_cache(&self, project_slug: &str) {
        let mut hashes = self.file_hashes.write().await;
        hashes.remove(project_slug);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result_with(indexed: usize, skipped: usize, errors: usize) -> IndexResult {
        IndexResult {
            total_files: indexed + skipped + errors,
            indexed_files: indexed,
            skipped_files: skipped,
            errors,
            orphans_removed: 0,
            duration_seconds: 0.0,
            error_details: Vec::new(),
            errors_previously_known: 0,
            large_files: Vec::new(),
            summary_reuse_hits: 0,
            summary_reuse_misses: 0,
        }
    }

    // ── Oversize files and their cost (issue #43) ───────────────────

    /// The size-only estimate accounts for every byte at the budget and is
    /// never zero for a real file; the token figure is what the bill scales
    /// with (#43).
    #[test]
    fn cost_estimate_accounts_for_every_byte_and_scales_with_size() {
        // The chunk figure accounts for the whole file at the section budget:
        // chunks * budget >= bytes, and one chunk fewer would not hold it.
        for (language, limit) in [
            ("json", fold_chunker::MAX_CODE_SECTION_BYTES),
            ("markdown", fold_chunker::MAX_TEXT_SECTION_BYTES),
        ] {
            let budget = limit.min(crate::config::config().indexing.max_chunk_bytes) as u64;
            for bytes in [1_000u64, 2_210_782, 2_441_154, 40_800_000] {
                let chunks = estimate_index_cost(bytes, language).chunks;
                assert!(
                    chunks * budget >= bytes && (chunks - 1) * budget < bytes,
                    "{language}: {bytes} bytes in {chunks} chunks of {budget}"
                );
            }
        }

        let small = estimate_index_cost(1_000, "json");
        assert_eq!(small.chunks, 1, "a small file is one chunk");
        assert!(small.summary_input_tokens > 0);

        let big = estimate_index_cost(40_800_000, "json");
        assert!(
            big.chunks > 2_000,
            "a 40.8 MB export should be thousands of chunks, got {}",
            big.chunks
        );
        assert!(big.chunks > small.chunks);
        assert!(big.summary_input_tokens > small.summary_input_tokens);

        // An empty file still costs one call, not zero and not a divide by
        // zero.
        assert_eq!(estimate_index_cost(0, "json").chunks, 1);
    }

    /// Every failure kind maps to a stage, so an `index_failed` marker
    /// always says where to look.
    #[test]
    fn failure_stage_names_the_responsible_component() {
        assert_eq!(failure_stage(&Error::Llm("boom".into())), "summary");
        assert_eq!(failure_stage(&Error::Embedding("boom".into())), "embedding");
        assert_eq!(
            failure_stage(&Error::EmbeddingUnavailable("boom".into())),
            "embedding"
        );
        assert_eq!(
            failure_stage(&Error::VectorStore("boom".into())),
            "vector_store"
        );
        assert_eq!(failure_stage(&Error::Internal("boom".into())), "other");
    }

    /// A project override wins; anything unset or nonsensical falls back to
    /// the server default rather than indexing nothing.
    #[test]
    fn project_override_resolves_against_the_server_default() {
        let default = crate::config::config().indexing.max_file_bytes as u64;

        assert_eq!(crate::config::effective_max_file_bytes(None), default);
        assert_eq!(
            crate::config::effective_max_file_bytes(Some(50 * 1024 * 1024)),
            50 * 1024 * 1024
        );
        // A stored 0 or negative must not mean "index nothing".
        assert_eq!(crate::config::effective_max_file_bytes(Some(0)), default);
        assert_eq!(crate::config::effective_max_file_bytes(Some(-1)), default);
    }

    // ── Dotfile handling (#52) ──────────────────────────────────────

    /// Documents the original bug: the dot-directory safety pattern
    /// (`**/.*/**`) matches neither a root-level nor a nested dotfile,
    /// while the default include (`**/*`) matches both — glob::Pattern
    /// with default options lets `*` match a leading dot.
    #[test]
    fn dot_directory_safety_pattern_leaves_dotfiles_unmatched() {
        let dot_dirs = vec!["**/.*/**".to_string()];
        assert!(!IndexerService::matches_patterns(
            ".prompt-capture.json",
            &dot_dirs
        ));
        assert!(!IndexerService::matches_patterns(
            "sub/dir/.hidden",
            &dot_dirs
        ));
        // Files inside dot-directories are covered, as before.
        assert!(IndexerService::matches_patterns(".git/config", &dot_dirs));

        let default_include = vec!["**/*".to_string()];
        assert!(IndexerService::matches_patterns(
            ".prompt-capture.json",
            &default_include
        ));
        assert!(IndexerService::matches_patterns(
            "sub/dir/.hidden",
            &default_include
        ));
    }

    /// Credential dotfiles are blocked by safety ignores at any depth,
    /// regardless of project include/exclude patterns; the safe templates
    /// `.env.example` and `.env.sample` are not.
    #[test]
    fn credential_dotfiles_blocked_by_safety_at_any_depth() {
        let safety = fold_models::safety_ignore_patterns();
        for path in [
            ".env",
            "src/.env",
            "a/b/c/.env",
            ".env.local",
            ".env.development",
            ".env.production",
            ".env.test",
            "app/.env.staging.local",
            ".npmrc",
            "packages/app/.npmrc",
            ".netrc",
            ".pgpass",
            ".git-credentials",
            ".pypirc",
            ".dockercfg",
            ".htpasswd",
            "deep/nested/.htpasswd",
        ] {
            assert!(
                IndexerService::matches_patterns(path, &safety),
                "safety ignores must block {path}"
            );
        }
        for path in [".env.example", ".env.sample", "config/.env.example"] {
            assert!(
                !IndexerService::matches_patterns(path, &safety),
                "safety ignores must not block {path}"
            );
        }
    }

    /// A monorepo's own source under `packages/` is indexed; dependencies
    /// and build output installed there are not.
    #[test]
    fn packages_folder_source_is_indexed_but_installed_dependencies_are_not() {
        let include = vec!["**/*".to_string()];
        let safety = fold_models::safety_ignore_patterns();
        for path in [
            "packages/ui/src/button.tsx",
            "packages/README.md",
            "packages/@scope/core/index.ts",
            "apps/web/packages/api/src/lib.rs",
            // Dots or digits in a name do not make it a NuGet package.
            "packages/Acme.Billing.Core/Invoice.cs",
            "packages/plugin-v2.1/src/index.ts",
            "packages/db/migrations/1.2.3/up.txt",
            "packages/release-notes.1.2.3.md",
        ] {
            assert!(
                !IndexerService::is_path_excluded(path, &include, &safety),
                "{path} is source and must be indexed"
            );
        }
        for path in [
            "packages/Some.Library.1.2.3/readme.txt",
            "packages/Some.Library.1.2.3/lib/net45/Some.Library.xml",
            "packages/Some.Library.10.0.0-beta1/content/app.js",
            "src/packages/jQuery.3.7.1.2/Content/jquery.js",
            "packages/api/node_modules/left-pad/index.js",
            "packages/node_modules/left-pad/index.js",
            "packages/api/dist/index.js",
            "packages/api/build/index.js",
            "packages/core/target/debug/build.txt",
            "packages/tool/lib/python3.12/site-packages/six.py",
            "packages/site-packages/six.py",
        ] {
            assert!(
                IndexerService::is_path_excluded(path, &include, &safety),
                "{path} is installed or built and must stay out"
            );
        }
    }

    /// A project can still leave its whole `packages/` folder out.
    #[test]
    fn project_can_exclude_its_packages_folder() {
        let include = vec!["**/*".to_string()];
        let mut exclude = fold_models::safety_ignore_patterns();
        exclude.push("**/packages/**".to_string());
        assert!(IndexerService::is_path_excluded(
            "packages/ui/src/button.tsx",
            &include,
            &exclude
        ));
    }

    /// The rules for `packages` folders may only cover paths the former
    /// `**/packages/**` covered. A wider rule would make the next full pass
    /// delete memories of files that are already indexed.
    #[test]
    fn packages_rules_never_reach_outside_a_packages_folder() {
        let safety = fold_models::safety_ignore_patterns();
        assert!(!safety.iter().any(|p| p == "**/packages/**"));
        let rules: Vec<_> = safety
            .iter()
            .filter(|p| p.contains("/packages/") || p.contains("site-packages"))
            .collect();
        assert_eq!(rules.len(), 2);
        for rule in rules {
            assert!(
                rule.starts_with("**/packages/") && rule.ends_with("/**"),
                "{rule} reaches beyond a packages folder"
            );
        }
        for path in [
            "vendored/Some.Library.1.2.3/readme.txt",
            "python/lib/python3.12/site-packages/six.py",
        ] {
            assert!(
                !IndexerService::matches_patterns(path, &safety),
                "{path} was indexed before and must stay so"
            );
        }
    }

    /// The default dotfile layer excludes dotfiles at any depth under a
    /// generic include, and leaves normal files alone.
    #[test]
    fn default_dotfile_layer_excludes_root_and_nested_dotfiles() {
        let include = vec!["**/*".to_string()];
        for path in [
            ".prompt-capture.json",
            ".elevare-install.json",
            ".secrets.baseline",
            "sub/dir/.hidden",
        ] {
            assert!(
                IndexerService::is_default_dotfile_excluded(path, &include),
                "default layer must exclude {path}"
            );
        }
        for path in ["src/main.rs", "README.md", "src/app.config.json"] {
            assert!(
                !IndexerService::is_default_dotfile_excluded(path, &include),
                "default layer must not exclude {path}"
            );
        }
    }

    /// An include pattern that explicitly names a dotfile re-admits only
    /// the dotfiles it matches; `.env` stays blocked by safety even when
    /// explicitly included.
    #[test]
    fn explicit_dotfile_include_readmits_only_what_it_names() {
        let include = vec!["**/*".to_string(), "**/.cursorrules".to_string()];
        assert!(!IndexerService::is_default_dotfile_excluded(
            ".cursorrules",
            &include
        ));
        assert!(!IndexerService::is_default_dotfile_excluded(
            "sub/.cursorrules",
            &include
        ));
        // Other dotfiles stay excluded by the layer.
        assert!(IndexerService::is_default_dotfile_excluded(
            ".prompt-capture.json",
            &include
        ));

        // .env.example can be opted back in the same way.
        let include_example = vec!["**/*".to_string(), "**/.env.example".to_string()];
        assert!(!IndexerService::is_default_dotfile_excluded(
            ".env.example",
            &include_example
        ));

        // An explicit "**/.env" include gets past the default layer, but
        // the safety ignores (checked first everywhere) still block it.
        let include_env = vec!["**/.env".to_string()];
        assert!(!IndexerService::is_default_dotfile_excluded(
            ".env",
            &include_env
        ));
        assert!(IndexerService::matches_patterns(
            ".env",
            &fold_models::safety_ignore_patterns()
        ));
    }

    /// Only a literal leading dot in the final segment counts as targeting
    /// a dotfile; generic wildcards do not.
    #[test]
    fn pattern_targets_dotfile_requires_a_literal_leading_dot() {
        assert!(IndexerService::pattern_targets_dotfile("**/.env"));
        assert!(IndexerService::pattern_targets_dotfile(".editorconfig"));
        assert!(IndexerService::pattern_targets_dotfile("**/.*"));
        assert!(IndexerService::pattern_targets_dotfile("docs/.foo*"));
        assert!(!IndexerService::pattern_targets_dotfile("**/*"));
        assert!(!IndexerService::pattern_targets_dotfile("src/**/*.rs"));
        assert!(!IndexerService::pattern_targets_dotfile("**/env"));
    }

    /// The default cap has to clear the sizes in the report that prompted
    /// #43 (exports of 2.5 to 40.8 MB), or raising it stays mandatory.
    #[test]
    fn default_cap_admits_typical_exports() {
        assert!(crate::config::DEFAULT_MAX_FILE_BYTES as u64 > LEGACY_MAX_FILE_SIZE);
        assert!(crate::config::DEFAULT_MAX_FILE_BYTES >= 25 * 1024 * 1024);
    }

    /// Only files between the old cap and the current one are priced: below
    /// it there is nothing notable to report, above it the file is skipped
    /// rather than paid for.
    #[tokio::test]
    async fn large_file_costs_covers_only_newly_admitted_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let write = |name: &str, bytes: usize| {
            let path = root.join(name);
            std::fs::write(&path, vec![b'x'; bytes]).unwrap();
            path
        };
        let small = write("small.txt", 1_000);
        let medium = write("medium.json", 3_000_000);
        let large = write("large.json", 8_000_000);
        let huge = write("huge.json", 30_000_000);

        let files = vec![small, medium.clone(), large.clone(), huge];
        let costs = large_file_costs(&files, root, 25 * 1024 * 1024).await;

        let paths: Vec<&str> = costs.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["large.json", "medium.json"],
            "largest first, and only files the cap admits"
        );
        assert!(costs.iter().all(|c| c.chunks > 0));
        assert!(costs.iter().all(|c| c.summary_input_tokens > 0));
    }

    #[test]
    fn format_rebuild_is_opt_in_only() {
        // Only an explicit 0 stamp requests a rebuild.
        assert!(format_rebuild_requested(Some(0)));
        // Unstamped, current, older, and newer stamps all count as current:
        // a version bump must never trigger implicit rebuilds.
        assert!(!format_rebuild_requested(None));
        assert!(!format_rebuild_requested(Some(INDEX_FORMAT_VERSION)));
        assert!(!format_rebuild_requested(Some(INDEX_FORMAT_VERSION + 1)));
        if INDEX_FORMAT_VERSION > 1 {
            assert!(!format_rebuild_requested(Some(INDEX_FORMAT_VERSION - 1)));
        }
    }

    /// Issue #54: the index format version must never widen a pass by
    /// itself. This is the one self-initiated path with no guard call,
    /// because it starts no work at all — it is a policy that answers
    /// "no" by construction, and this test is what keeps it that way.
    ///
    /// A bump of `INDEX_FORMAT_VERSION` ships in an image. If an older or
    /// unstamped row counted as stale, every tenant taking that image
    /// would re-summarise and re-embed its whole index on the next pass,
    /// unasked — the exact shape of the incident behind this issue, with
    /// a release as the trigger instead of a provider fault. Only an
    /// explicit 0 stamp, written by an operator for one project, requests
    /// a rebuild.
    #[test]
    fn format_version_bump_never_widens_a_self_initiated_pass() {
        // Unstamped (pre-versioning rows): current, never rebuilt.
        assert!(!format_rebuild_requested(None));
        // A NEWER stamp than this build knows: still current. A downgrade
        // must not trigger a fleet rebuild either.
        assert!(!format_rebuild_requested(Some(INDEX_FORMAT_VERSION + 1)));
        // The deliberate opt-in, and the only one.
        assert!(format_rebuild_requested(Some(0)));
    }

    #[test]
    fn all_attempted_failed_requires_errors_and_no_successes() {
        assert!(result_with(0, 0, 5).all_attempted_failed());
        // Skipped files are not attempts; failures alongside skips still count.
        assert!(result_with(0, 200, 5).all_attempted_failed());
        assert!(!result_with(1, 0, 5).all_attempted_failed());
        assert!(!result_with(0, 10, 0).all_attempted_failed());
        assert!(!result_with(0, 0, 0).all_attempted_failed());
    }

    /// Issue #48: a pass whose only errors are failures a previous job
    /// already recorded (the reindex-loop scenario: 0 indexed, N skipped,
    /// every error on a file with a current index_failed marker)
    /// completes with its counts instead of failing the job into retry.
    #[test]
    fn known_failure_only_passes_complete_instead_of_failing_the_job() {
        let mut known = result_with(0, 1050, 2);
        known.errors_previously_known = 2;
        assert!(known.all_attempted_failed());
        assert!(known.only_known_failures());
        assert!(!known.errors_should_fail_job());
    }

    /// Issue #48: a new failure, or a previously clean file starting to
    /// fail, still trips the all-attempted-failed rule.
    #[test]
    fn new_failures_still_fail_the_job() {
        // One inherited failure plus one new one: the rule trips.
        let mut mixed = result_with(0, 1050, 2);
        mixed.errors_previously_known = 1;
        assert!(!mixed.only_known_failures());
        assert!(mixed.errors_should_fail_job());

        // A previously clean project failing outright: unchanged.
        let fresh = result_with(0, 0, 5);
        assert_eq!(fresh.errors_previously_known, 0);
        assert!(fresh.errors_should_fail_job());

        // Any indexed file already kept the job out of the rule.
        let mut partial = result_with(1, 0, 5);
        partial.errors_previously_known = 5;
        assert!(!partial.errors_should_fail_job());

        // No errors: nothing to decide, and "only known" is not claimed.
        assert!(!result_with(0, 10, 0).errors_should_fail_job());
        assert!(!result_with(0, 10, 0).only_known_failures());
    }

    #[test]
    fn error_log_lines_lists_each_captured_failure() {
        let mut result = result_with(0, 0, 2);
        result.error_details = vec![
            FileIndexError {
                path: "src/a.rs".into(),
                error: "provider timeout".into(),
            },
            FileIndexError {
                path: "src/b.rs".into(),
                error: "parse failure".into(),
            },
        ];
        let lines = result.error_log_lines();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "Failed to index src/a.rs: provider timeout");
        assert_eq!(lines[1], "Failed to index src/b.rs: parse failure");
    }

    #[test]
    fn error_log_lines_notes_suppressed_failures_past_the_cap() {
        let mut result = result_with(0, 0, MAX_FILE_ERROR_DETAILS + 14);
        result.error_details = (0..MAX_FILE_ERROR_DETAILS)
            .map(|i| FileIndexError {
                path: format!("file{}.rs", i),
                error: "boom".into(),
            })
            .collect();
        let lines = result.error_log_lines();
        assert_eq!(lines.len(), MAX_FILE_ERROR_DETAILS + 1);
        let last = lines.last().unwrap();
        assert!(last.contains("14 further file failures"), "got: {}", last);
    }

    #[test]
    fn all_failed_error_names_the_first_failure() {
        let mut result = result_with(0, 0, 64);
        assert_eq!(
            result.all_failed_error(),
            "All 64 files that needed indexing failed"
        );
        result.error_details = vec![FileIndexError {
            path: "memory/note.md".into(),
            error: "embedding provider unavailable".into(),
        }];
        let msg = result.all_failed_error();
        assert!(msg.contains("All 64 files"), "got: {}", msg);
        assert!(
            msg.contains("memory/note.md: embedding provider unavailable"),
            "got: {}",
            msg
        );
    }

    #[test]
    fn index_result_deserialises_without_error_details() {
        // Older serialised results (job payloads, API clients) lack the field.
        let json = r#"{"total_files":3,"indexed_files":1,"skipped_files":1,
            "errors":1,"orphans_removed":0,"duration_seconds":1.5}"#;
        let result: IndexResult = serde_json::from_str(json).unwrap();
        assert_eq!(result.errors, 1);
        assert!(result.error_details.is_empty());
        // Older results also lack errors_previously_known; the default of
        // zero is the conservative side (failures read as new).
        assert_eq!(result.errors_previously_known, 0);
        assert!(!result.only_known_failures());
    }

    // ── Embedding input bounding (issue #53) ────────────────────────

    /// Within budget nothing changes: the embedded text stays chunk plus
    /// summary, exactly as before.
    #[test]
    fn embedding_text_within_budget_keeps_chunk_and_summary() {
        let (text, bounded) = bounded_embedding_text("fn main() {}", "Entry point.", 1000);
        assert_eq!(text, "fn main() {}\n\nEntry point.");
        assert!(!bounded);
    }

    /// A chunk-plus-summary overflow drops the summary and embeds the
    /// chunk alone — whole, since it fits on its own.
    #[test]
    fn overflowing_chunk_plus_summary_embeds_the_chunk_alone() {
        let chunk = "x".repeat(90);
        let summary = "y".repeat(20);
        let (text, bounded) = bounded_embedding_text(&chunk, &summary, 100);
        assert_eq!(text, chunk);
        assert!(bounded);
    }

    /// A chunk that alone exceeds the budget is truncated on a UTF-8
    /// character boundary, never past the budget.
    #[test]
    fn oversized_chunk_is_truncated_at_a_char_boundary_within_budget() {
        // Three-byte characters guarantee the naive byte cut would land
        // inside a character.
        let chunk = "€".repeat(50); // 150 bytes
        let (text, bounded) = bounded_embedding_text(&chunk, "summary", 100);
        assert!(bounded);
        assert!(text.len() <= 100, "len {} exceeds budget", text.len());
        assert_eq!(text.len() % 3, 0, "cut mid-character");
        assert!(chunk.starts_with(&text));
        assert!(text.chars().all(|c| c == '€'));

        // Empty-summary path bounds the raw content the same way.
        let (raw, raw_bounded) = bounded_embedding_text(&chunk, "", 100);
        assert!(raw_bounded);
        assert!(raw.len() <= 100);
    }

    /// The real budget stays conservative: a maximal 16,000-byte chunk
    /// plus a summary — the exact shape behind the production 400s — is
    /// always bounded below the byte budget of the 8,192-token limit.
    #[test]
    fn production_shape_is_bounded_below_the_token_budget() {
        assert_eq!(EMBED_INPUT_BYTE_BUDGET, 12_288);
        let chunk = "a".repeat(16_000);
        let summary = "b".repeat(400);
        let (text, bounded) = bounded_embedding_text(&chunk, &summary, EMBED_INPUT_BYTE_BUDGET);
        assert!(bounded);
        assert!(text.len() <= EMBED_INPUT_BYTE_BUDGET);
    }

    // ── Per-item rejection keeps the pass alive (issue #53) ─────────

    /// A deterministic embedding rejection (the provider's 400 for an
    /// over-limit input) must fail the FILE, not the pass: the file gets
    /// an index_failed marker with failure_stage "embedding", the walk
    /// carries on (no embeddings_stalled, no EmbeddingUnavailable), the
    /// pass completes and orphan cleanup runs. Before this fix the same
    /// rejection was classified as an outage: 300 s of identical retries,
    /// a paused job, and a breaker trip that froze other projects too.
    #[tokio::test]
    async fn per_item_embedding_rejection_fails_the_file_and_the_pass_continues() {
        use axum::{http::StatusCode, routing::post, Json, Router};
        use serde_json::json;

        // Project tree: one small markdown note. One line stays under the
        // chunker's min_chunk_lines, so the raw-content path embeds it
        // without needing the LLM summariser.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("note.md"),
            "A single-line note that the embedding provider will reject.",
        )
        .unwrap();
        let root = dir.path().to_string_lossy().to_string();

        let db = crate::db::init_pool(":memory:").await.unwrap();
        crate::db::migrate(&db).await.unwrap();
        sqlx::query(
            "INSERT INTO projects (id, slug, name, provider, root_path) VALUES ('proj-53', 'proj-53', 'Issue 53', 'local', ?)",
        )
        .bind(&root)
        .execute(&db)
        .await
        .unwrap();

        // Embedding provider stub: every request is the observed OpenAI
        // 400 invalid-input rejection.
        let app = Router::new().route(
            "/embeddings",
            post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": {
                            "message": "Invalid 'input': maximum context length is 8192 tokens.",
                            "type": "invalid_request_error"
                        }
                    })),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let embeddings = Arc::new(
            crate::services::EmbeddingService::from_config(&crate::config::EmbeddingConfig {
                providers: vec![crate::config::EmbeddingProvider {
                    name: "openai".to_string(),
                    base_url: format!("http://{address}"),
                    model: "text-embedding-3-small".to_string(),
                    api_key: "test-key".to_string(),
                    priority: 1,
                    search_priority: None,
                }],
                dimension: 768,
            })
            .unwrap(),
        );

        // The LLM is configured (so the walk does not wait for it) but the
        // raw-content path never calls it. Qdrant is a dead endpoint: the
        // embed fails first, and orphan cleanup treats vector deletion as
        // non-fatal.
        let llm = Arc::new(crate::services::LlmService::from_config(
            &crate::config::LlmConfig {
                providers: vec![crate::config::LlmProvider {
                    name: "test".to_string(),
                    provider_type: Some("openai_compat".to_string()),
                    base_url: "http://127.0.0.1:9".to_string(),
                    model: "test".to_string(),
                    api_key: "unused".to_string(),
                    priority: 1,
                    extra_headers: None,
                }],
            },
        ));
        let qdrant = Arc::new(
            crate::services::QdrantService::new_unchecked(&fold_qdrant::QdrantConfig::new(
                "http://127.0.0.1:1",
                "test53_",
            ))
            .unwrap(),
        );
        let fold_storage = Arc::new(FoldStorageService::new());
        let memory = MemoryService::new(
            db.clone(),
            qdrant,
            embeddings.clone(),
            llm.clone(),
            fold_storage,
        );

        // A stale row for a file that is no longer on disk: proof that
        // orphan cleanup ran after the failed file.
        memory
            .add_index_skip_marker("proj-53", "orphan-53", "gone.md", HashMap::new())
            .await
            .unwrap();

        let indexer = IndexerService::new(memory, llm);

        let mut project = Project::new("Issue 53".to_string());
        project.id = "proj-53".to_string();
        project.slug = "proj-53".to_string();
        project.root_path = Some(root);

        let result = indexer
            .index_project(&project, None, None, None, false, "job-53", None)
            .await
            .expect("a per-item rejection must not stall the pass into EmbeddingUnavailable");

        // The file failed, the pass completed, orphan cleanup ran.
        assert_eq!(result.total_files, 1);
        assert_eq!(result.indexed_files, 0);
        assert_eq!(result.errors, 1);
        assert_eq!(result.orphans_removed, 1, "orphan cleanup must run");

        // The file carries a countable index_failed marker attributing the
        // failure to the embedding stage.
        let metadata: String = sqlx::query_scalar(
            "SELECT metadata FROM memories WHERE project_id = 'proj-53' AND file_path = 'note.md'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let meta: serde_json::Value = serde_json::from_str(&metadata).unwrap();
        assert_eq!(meta["index_failed"], json!(true));
        assert_eq!(meta["failure_stage"], json!("embedding"));

        // The rejection never touched the provider breaker, so other
        // projects' indexing is not paused by this file.
        assert!(!embeddings.is_in_error_state().await);
        assert!(embeddings.get_error_info().await.is_none());
        assert!(embeddings.is_available().await);

        server.abort();
    }

    // ── Unreadable files (settled skip) and single-file failure markers ──

    #[test]
    fn unreadable_io_error_classification_matches_persistent_open_errors() {
        assert!(is_unreadable_io_error(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "permission denied",
        )));
        assert!(is_unreadable_io_error(&std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unsupported",
        )));
        for kind in [
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::Interrupted,
            std::io::ErrorKind::WouldBlock,
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::Other,
        ] {
            assert!(
                !is_unreadable_io_error(&std::io::Error::new(kind, "transient")),
                "{kind:?} must remain retryable"
            );
        }
    }

    #[test]
    fn unreadable_fingerprint_changes_on_mode_owner_size_or_mtime() {
        let base_unix = UnixStatFingerprint {
            mode: 0o100000,
            uid: 1000,
            gid: 1000,
            ctime_secs: 1_700_000_000,
            ctime_nanos: 123,
            process_identity: "Uid:\t999\t999\t999\t999",
        };
        let base = IndexerService::unreadable_fingerprint_parts(
            100,
            1_700_000_000,
            500,
            Some(base_unix),
            false,
        );
        let same = IndexerService::unreadable_fingerprint_parts(
            100,
            1_700_000_000,
            500,
            Some(base_unix),
            false,
        );
        assert_eq!(base, same);

        // Size change
        assert_ne!(
            base,
            IndexerService::unreadable_fingerprint_parts(
                101,
                1_700_000_000,
                500,
                Some(base_unix),
                false,
            )
        );
        // Mtime seconds change
        assert_ne!(
            base,
            IndexerService::unreadable_fingerprint_parts(
                100,
                1_700_000_001,
                500,
                Some(base_unix),
                false,
            )
        );
        // Mtime nanos change
        assert_ne!(
            base,
            IndexerService::unreadable_fingerprint_parts(
                100,
                1_700_000_000,
                501,
                Some(base_unix),
                false,
            )
        );
        // Mode change
        assert_ne!(
            base,
            IndexerService::unreadable_fingerprint_parts(
                100,
                1_700_000_000,
                500,
                Some(UnixStatFingerprint {
                    mode: 0o100644,
                    ..base_unix
                }),
                false,
            )
        );
        // Owner uid change
        assert_ne!(
            base,
            IndexerService::unreadable_fingerprint_parts(
                100,
                1_700_000_000,
                500,
                Some(UnixStatFingerprint {
                    uid: 999,
                    ..base_unix
                }),
                false,
            )
        );
        // Owner gid change
        assert_ne!(
            base,
            IndexerService::unreadable_fingerprint_parts(
                100,
                1_700_000_000,
                500,
                Some(UnixStatFingerprint {
                    gid: 999,
                    ..base_unix
                }),
                false,
            )
        );
        // Unix ctime change (e.g. POSIX ACL grant via setfacl)
        assert_ne!(
            base,
            IndexerService::unreadable_fingerprint_parts(
                100,
                1_700_000_000,
                500,
                Some(UnixStatFingerprint {
                    ctime_secs: 1_700_000_001,
                    ..base_unix
                }),
                false,
            )
        );
        assert_ne!(
            base,
            IndexerService::unreadable_fingerprint_parts(
                100,
                1_700_000_000,
                500,
                Some(UnixStatFingerprint {
                    ctime_nanos: 124,
                    ..base_unix
                }),
                false,
            )
        );
        // Server process UID/GID change (e.g. container uid 999 -> 1000)
        assert_ne!(
            base,
            IndexerService::unreadable_fingerprint_parts(
                100,
                1_700_000_000,
                500,
                Some(UnixStatFingerprint {
                    process_identity: "Uid:\t1000\t1000\t1000\t1000",
                    ..base_unix
                }),
                false,
            )
        );

        // Real filesystem metadata check (size, mtime, and Unix mode).
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("probe.md");
        std::fs::write(&file, "initial content").unwrap();
        let fp1 = IndexerService::unreadable_fingerprint(&std::fs::metadata(&file).unwrap());
        let fp2 = IndexerService::unreadable_fingerprint(&std::fs::metadata(&file).unwrap());
        assert_eq!(fp1, fp2);

        std::fs::write(&file, "initial content extended").unwrap();
        let fp_size = IndexerService::unreadable_fingerprint(&std::fs::metadata(&file).unwrap());
        assert_ne!(fp1, fp_size);

        let f = std::fs::File::options().write(true).open(&file).unwrap();
        f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(10))
            .unwrap();
        drop(f);
        let fp_mtime = IndexerService::unreadable_fingerprint(&std::fs::metadata(&file).unwrap());
        assert_ne!(fp_size, fp_mtime);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
            let fp_mode =
                IndexerService::unreadable_fingerprint(&std::fs::metadata(&file).unwrap());
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_ne!(fp_mtime, fp_mode);
        }
    }

    async fn build_stub_indexer(
        project_id: &str,
        root: &str,
        embed_ok: bool,
    ) -> (DbPool, IndexerService, Project, tokio::task::JoinHandle<()>) {
        use axum::{http::StatusCode, routing::post, Json, Router};
        use serde_json::json;

        let db = crate::db::init_pool(":memory:").await.unwrap();
        crate::db::migrate(&db).await.unwrap();
        sqlx::query(
            "INSERT INTO projects (id, slug, name, provider, root_path) VALUES (?, ?, ?, 'local', ?)",
        )
        .bind(project_id)
        .bind(project_id)
        .bind(project_id)
        .bind(root)
        .execute(&db)
        .await
        .unwrap();

        let app = if embed_ok {
            Router::new().route(
                "/embeddings",
                post(|| async {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "data": [{"embedding": vec![0.1_f32; 768], "index": 0}]
                        })),
                    )
                }),
            )
        } else {
            Router::new().route(
                "/embeddings",
                post(|| async {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error": {
                                "message": "Invalid 'input': rejected by embedding provider",
                                "type": "invalid_request_error"
                            }
                        })),
                    )
                }),
            )
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let embeddings = Arc::new(
            crate::services::EmbeddingService::from_config(&crate::config::EmbeddingConfig {
                providers: vec![crate::config::EmbeddingProvider {
                    name: "openai".to_string(),
                    base_url: format!("http://{address}"),
                    model: "text-embedding-3-small".to_string(),
                    api_key: "test-key".to_string(),
                    priority: 1,
                    search_priority: None,
                }],
                dimension: 768,
            })
            .unwrap(),
        );
        let llm = Arc::new(crate::services::LlmService::from_config(
            &crate::config::LlmConfig {
                providers: vec![crate::config::LlmProvider {
                    name: "test".to_string(),
                    provider_type: Some("openai_compat".to_string()),
                    base_url: "http://127.0.0.1:9".to_string(),
                    model: "test".to_string(),
                    api_key: "unused".to_string(),
                    priority: 1,
                    extra_headers: None,
                }],
            },
        ));
        let qdrant = Arc::new(
            crate::services::QdrantService::new_stub_store(&fold_qdrant::QdrantConfig::new(
                "http://127.0.0.1:1",
                "test_unreadable_",
            ))
            .unwrap(),
        );
        let memory = MemoryService::new(
            db.clone(),
            qdrant,
            embeddings,
            llm.clone(),
            Arc::new(FoldStorageService::new()),
        );
        let indexer = IndexerService::new(memory, llm);
        let mut project = Project::new(project_id.to_string());
        project.id = project_id.to_string();
        project.slug = project_id.to_string();
        project.root_path = Some(root.to_string());
        (db, indexer, project, server)
    }

    /// A mode-000 file becomes a settled `unreadable` skip: repeated passes
    /// (even with a cleared hash cache, as a full reindex or restart runs)
    /// make ONE open attempt, not one per pass; changing permissions to
    /// another unreadable mode retries once and re-settles; `chmod`-ing it
    /// readable makes the next pass index it and clear the skip marker.
    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_mode_000_file_attempts_once_and_reindexes_after_chmod() {
        use std::os::unix::fs::PermissionsExt;

        struct RestorePerms(PathBuf);
        impl Drop for RestorePerms {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("secret.md");
        let content =
            "A single-line secret note long enough to pass the minimum character threshold cleanly.";
        std::fs::write(&secret_path, content).unwrap();
        let _guard = RestorePerms(secret_path.clone());
        std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o000)).unwrap();

        // Skip only if the test runner has CAP_DAC_OVERRIDE (e.g. uid 0),
        // where the kernel lets mode-000 files be opened.
        if std::fs::File::open(&secret_path).is_ok() {
            return;
        }

        let root = dir.path().to_string_lossy().to_string();
        let (db, indexer, project, server) = build_stub_indexer("proj-u000", &root, true).await;

        // Pass 1: attempts open once, hits EACCES, writes settled unreadable marker.
        let r1 = indexer
            .index_project(&project, None, None, None, false, "job-u1", None)
            .await
            .unwrap();
        assert_eq!(r1.errors, 0);
        assert_eq!(r1.indexed_files, 0);
        assert_eq!(r1.skipped_files, 1);
        assert_eq!(indexer.open_attempts(), 1);

        assert!(
            crate::db::list_index_failed_paths(&db, "proj-u000")
                .await
                .unwrap()
                .is_empty(),
            "unreadable must not count as index_failed"
        );
        let rows = crate::db::list_unindexed_files(&db, "proj-u000", 10, 0)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "secret.md");
        assert_eq!(rows[0].reason, "unreadable");
        assert_eq!(rows[0].failure_stage, None);
        assert_eq!(rows[0].size_bytes, Some(content.len() as i64));
        assert_eq!(rows[0].job_id.as_deref(), Some("job-u1"));
        let err_text = rows[0].error.as_deref().expect("error text stored");
        assert!(
            err_text.starts_with("Failed to open secret.md: "),
            "unexpected error text: {err_text}"
        );
        assert!(
            !err_text.contains(&root),
            "error text must not leak host root path: {err_text}"
        );

        // Pass 2 (cold cache, simulating restart / reindex_repo): zero new open attempts.
        indexer.clear_cache(&project.slug).await;
        let r2 = indexer
            .index_project(&project, None, None, None, false, "job-u2", None)
            .await
            .unwrap();
        assert_eq!(r2.errors, 0);
        assert_eq!(r2.skipped_files, 1);
        assert_eq!(
            indexer.open_attempts(),
            1,
            "unchanged mode-000 file must not be re-opened on repeated passes"
        );

        // Pass 3 (hot cache): still zero new open attempts.
        let r3 = indexer
            .index_project(&project, None, None, None, false, "job-u3", None)
            .await
            .unwrap();
        assert_eq!(r3.errors, 0);
        assert_eq!(r3.skipped_files, 1);
        assert_eq!(indexer.open_attempts(), 1);

        // Mode changes to another unreadable mode (0o200 write-only):
        // fingerprint changes -> one new open attempt, then settles again.
        std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o200)).unwrap();
        indexer.clear_cache(&project.slug).await;
        let r4 = indexer
            .index_project(&project, None, None, None, false, "job-u4", None)
            .await
            .unwrap();
        assert_eq!(r4.errors, 0);
        assert_eq!(r4.skipped_files, 1);
        assert_eq!(indexer.open_attempts(), 2);

        let r5 = indexer
            .index_project(&project, None, None, None, false, "job-u5", None)
            .await
            .unwrap();
        assert_eq!(r5.errors, 0);
        assert_eq!(r5.skipped_files, 1);
        assert_eq!(indexer.open_attempts(), 2);

        // Chmod back to readable: next pass opens and indexes the file,
        // clearing the unreadable marker.
        std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let r6 = indexer
            .index_project(&project, None, None, None, false, "job-u6", None)
            .await
            .unwrap();
        assert_eq!(r6.errors, 0);
        assert_eq!(r6.indexed_files, 1);
        assert_eq!(r6.skipped_files, 0);
        assert_eq!(indexer.open_attempts(), 3);
        assert!(
            crate::db::list_unindexed_files(&db, "proj-u000", 10, 0)
                .await
                .unwrap()
                .is_empty(),
            "indexing the file must clear its unreadable marker"
        );
        assert_eq!(
            crate::db::count_indexed_files(&db, "proj-u000")
                .await
                .unwrap(),
            1
        );

        server.abort();
    }

    /// Upgrading from an older build whose permission-denied files carried
    /// `index_failed` markers replaces them in place with settled `unreadable`
    /// markers on the next pass, clearing `files_failed` to zero.
    #[cfg(unix)]
    #[tokio::test]
    async fn prior_index_failed_marker_transitions_to_unreadable_on_eacces() {
        use std::os::unix::fs::PermissionsExt;

        struct RestorePerms(PathBuf);
        impl Drop for RestorePerms {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("legacy.md");
        std::fs::write(
            &secret_path,
            "Legacy permission-denied note content for transition test.",
        )
        .unwrap();
        let _guard = RestorePerms(secret_path.clone());
        std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&secret_path).is_ok() {
            return;
        }

        let root = dir.path().to_string_lossy().to_string();
        let (db, indexer, project, server) = build_stub_indexer("proj-legacy", &root, true).await;

        // Seed an older index_failed marker (no content_hash) under the
        // deterministic path id, matching what prior releases wrote.
        let marker_id = IndexerService::path_hash(&project.slug, "legacy.md");
        sqlx::query(
            "INSERT INTO memories (id, project_id, type, source, content, file_path, metadata) \
             VALUES (?, 'proj-legacy', 'codebase', 'file', ?, 'legacy.md', \
             '{\"index_failed\":true,\"failure_stage\":\"other\",\"error\":\"old permission denied\"}')",
        )
        .bind(&marker_id)
        .bind(crate::models::SKIP_MARKER_CONTENT)
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(
            crate::db::list_index_failed_paths(&db, "proj-legacy")
                .await
                .unwrap(),
            vec!["legacy.md".to_string()]
        );

        let r1 = indexer
            .index_project(&project, None, None, None, false, "job-t1", None)
            .await
            .unwrap();
        assert_eq!(r1.errors, 0);
        assert_eq!(r1.skipped_files, 1);
        assert!(crate::db::list_index_failed_paths(&db, "proj-legacy")
            .await
            .unwrap()
            .is_empty());

        let rows = crate::db::list_unindexed_files(&db, "proj-legacy", 10, 0)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].reason, "unreadable");

        // Second pass makes no further open attempt.
        indexer.clear_cache(&project.slug).await;
        let _ = indexer
            .index_project(&project, None, None, None, false, "job-t2", None)
            .await
            .unwrap();
        assert_eq!(indexer.open_attempts(), 1);

        server.abort();
    }

    /// The single-file path (`index_file`, used by push/notify-changes jobs)
    /// writes the same `index_failed` marker as the project walk, surfaces
    /// its error text in health queries, and feeds issue #48's known-failure
    /// snapshot on later passes. Path validation errors write no marker.
    #[tokio::test]
    async fn single_file_index_failure_writes_marker_visible_in_health_with_error() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("pushed.md");
        std::fs::write(
            &file_path,
            "A pushed single-line note whose embedding call will be rejected by the stub.",
        )
        .unwrap();
        let root = dir.path().to_string_lossy().to_string();
        let (db, indexer, project, server) = build_stub_indexer("proj-push", &root, false).await;

        let err = indexer
            .index_file(
                &file_path,
                &project,
                dir.path(),
                Some("system"),
                false,
                "job-push-1",
                None,
            )
            .await
            .expect_err("400 embedding rejection must return Err");
        assert!(matches!(err, Error::Embedding(_)));

        // Marker is recorded and visible in health with its error text.
        assert_eq!(
            crate::db::list_index_failed_paths(&db, "proj-push")
                .await
                .unwrap(),
            vec!["pushed.md".to_string()]
        );
        let rows = crate::db::list_unindexed_files(&db, "proj-push", 10, 0)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "pushed.md");
        assert_eq!(rows[0].reason, "index_failed");
        assert_eq!(rows[0].failure_stage.as_deref(), Some("embedding"));
        assert_eq!(rows[0].job_id.as_deref(), Some("job-push-1"));
        assert_eq!(
            rows[0].error.as_deref(),
            Some("Embedding input rejected by provider"),
            "expected sanitised error class in health row, got {:?}",
            rows[0].error
        );
        // Raw upstream error body must not be stored in marker metadata.
        let stored_meta: String = sqlx::query_scalar(
            "SELECT metadata FROM memories WHERE project_id = 'proj-push' AND file_path = 'pushed.md'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(
            !stored_meta.contains("rejected by embedding provider"),
            "marker metadata must store sanitised error, not raw upstream body: {stored_meta}"
        );

        // Issue #48 semantics: a subsequent project walk sees the marker
        // written by the push route as previously known, so it completes
        // instead of failing the job into retries.
        let walk = indexer
            .index_project(&project, None, None, None, false, "job-walk-2", None)
            .await
            .unwrap();
        assert_eq!(walk.errors, 1);
        assert_eq!(walk.errors_previously_known, 1);
        assert!(walk.only_known_failures());
        assert!(!walk.errors_should_fail_job());

        // Path outside root (Error::Validation) must not leave any marker.
        let outside = dir.path().join("../outside.md");
        let outside_err = indexer
            .index_file(
                &outside,
                &project,
                dir.path(),
                Some("system"),
                false,
                "job-push-2",
                None,
            )
            .await
            .expect_err("path traversal must fail validation");
        assert!(matches!(outside_err, Error::Validation(_)));
        assert_eq!(
            crate::db::list_unindexed_files(&db, "proj-push", 10, 0)
                .await
                .unwrap()
                .len(),
            1
        );

        server.abort();
    }

    /// A pushed file inside a mode-000 (unsearchable) directory fails at
    /// `fs::canonicalize` with `PermissionDenied` and is recorded as a settled
    /// `unreadable` skip rather than `index_failed`, then indexes once the
    /// directory becomes traversable again.
    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_parent_directory_canonicalize_records_unreadable_skip() {
        use std::os::unix::fs::PermissionsExt;

        struct RestoreDirPerms(PathBuf);
        impl Drop for RestoreDirPerms {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let locked_dir = dir.path().join("private");
        std::fs::create_dir(&locked_dir).unwrap();
        let file_path = locked_dir.join("note.md");
        std::fs::write(
            &file_path,
            "A single-line note inside a directory whose execute bit will be stripped.",
        )
        .unwrap();
        let _guard = RestoreDirPerms(locked_dir.clone());
        std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o000)).unwrap();

        if std::fs::canonicalize(&file_path).is_ok() {
            return;
        }

        let root = dir.path().to_string_lossy().to_string();
        let (db, indexer, project, server) = build_stub_indexer("proj-dir-perm", &root, true).await;

        let indexed = indexer
            .index_file(
                &file_path,
                &project,
                dir.path(),
                Some("system"),
                false,
                "job-dir-1",
                None,
            )
            .await
            .expect("canonicalize PermissionDenied must settle as unreadable, not Err");
        assert!(!indexed);
        assert!(crate::db::list_index_failed_paths(&db, "proj-dir-perm")
            .await
            .unwrap()
            .is_empty());
        let rows = crate::db::list_unindexed_files(&db, "proj-dir-perm", 10, 0)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "private/note.md");
        assert_eq!(rows[0].reason, "unreadable");
        assert!(rows[0]
            .error
            .as_deref()
            .is_some_and(|e| e.starts_with("Failed to open private/note.md: ")));

        // Restoring directory permissions allows the next push to index it.
        std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let indexed = indexer
            .index_file(
                &file_path,
                &project,
                dir.path(),
                Some("system"),
                false,
                "job-dir-2",
                None,
            )
            .await
            .unwrap();
        assert!(indexed);
        assert!(crate::db::list_unindexed_files(&db, "proj-dir-perm", 10, 0)
            .await
            .unwrap()
            .is_empty());

        server.abort();
    }

    /// A `fold/*.md` file that carried a `source = 'file'` `unreadable` marker
    /// clears that stale marker once `chmod`-ed readable and imported as a
    /// `source = 'agent'` memory, without deleting the agent memory row.
    #[cfg(unix)]
    #[tokio::test]
    async fn fold_memory_clears_stale_unreadable_marker_on_import() {
        use axum::{http::StatusCode, routing::post, Json, Router};
        use serde_json::json;
        use std::os::unix::fs::PermissionsExt;

        struct RestorePerms(PathBuf);
        impl Drop for RestorePerms {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let fold_dir = dir.path().join("fold");
        std::fs::create_dir(&fold_dir).unwrap();
        let mem_path = fold_dir.join("decision.md");
        let md = "---\nid: agent-mem-1\ntitle: Decision Note\nmemory_type: decision\ntags:\n  - architecture\ncreated_at: 2026-12-20T00:00:00Z\nupdated_at: 2026-12-20T00:00:00Z\n---\n\nAlways clear stale file skip markers when importing fold memories.\n";
        std::fs::write(&mem_path, md).unwrap();
        let _guard = RestorePerms(mem_path.clone());
        std::fs::set_permissions(&mem_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&mem_path).is_ok() {
            return;
        }

        let root = dir.path().to_string_lossy().to_string();
        let db = crate::db::init_pool(":memory:").await.unwrap();
        crate::db::migrate(&db).await.unwrap();
        sqlx::query(
            "INSERT INTO projects (id, slug, name, provider, root_path) VALUES ('proj-fold-md', 'proj-fold-md', 'Fold MD', 'local', ?)",
        )
        .bind(&root)
        .execute(&db)
        .await
        .unwrap();

        let app = Router::new()
            .route(
                "/embeddings",
                post(|| async {
                    (
                        StatusCode::OK,
                        Json(json!({"data": [{"embedding": vec![0.1_f32; 768], "index": 0}]})),
                    )
                }),
            )
            .route(
                "/chat/completions",
                post(|| async {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "choices": [{
                                "message": {
                                    "content": "{\"keywords\":[\"markers\"],\"tags\":[\"architecture\"],\"context\":\"fold memory import\"}"
                                }
                            }]
                        })),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let embeddings = Arc::new(
            crate::services::EmbeddingService::from_config(&crate::config::EmbeddingConfig {
                providers: vec![crate::config::EmbeddingProvider {
                    name: "openai".to_string(),
                    base_url: format!("http://{address}"),
                    model: "text-embedding-3-small".to_string(),
                    api_key: "test-key".to_string(),
                    priority: 1,
                    search_priority: None,
                }],
                dimension: 768,
            })
            .unwrap(),
        );
        let llm = Arc::new(crate::services::LlmService::from_config(
            &crate::config::LlmConfig {
                providers: vec![crate::config::LlmProvider {
                    name: "test".to_string(),
                    provider_type: Some("openai_compat".to_string()),
                    base_url: format!("http://{address}"),
                    model: "test".to_string(),
                    api_key: "test-key".to_string(),
                    priority: 1,
                    extra_headers: None,
                }],
            },
        ));
        let qdrant = Arc::new(
            crate::services::QdrantService::new_stub_store(&fold_qdrant::QdrantConfig::new(
                "http://127.0.0.1:1",
                "test_fold_md_",
            ))
            .unwrap(),
        );
        let memory = MemoryService::new(
            db.clone(),
            qdrant,
            embeddings,
            llm.clone(),
            Arc::new(FoldStorageService::new()),
        );
        let indexer = IndexerService::new(memory, llm);
        let mut project = Project::new("proj-fold-md".to_string());
        project.id = "proj-fold-md".to_string();
        project.slug = "proj-fold-md".to_string();
        project.root_path = Some(root);

        // Pass 1 (mode 000): writes `unreadable` source='file' marker.
        let r1 = indexer
            .index_file(
                &mem_path,
                &project,
                dir.path(),
                Some("system"),
                false,
                "job-fm-1",
                None,
            )
            .await
            .unwrap();
        assert!(!r1);
        assert_eq!(
            crate::db::list_unindexed_files(&db, "proj-fold-md", 10, 0)
                .await
                .unwrap()
                .len(),
            1
        );

        // Pass 2 (chmod 644): imports agent memory and clears stale file marker.
        std::fs::set_permissions(&mem_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let r2 = indexer
            .index_file(
                &mem_path,
                &project,
                dir.path(),
                Some("system"),
                false,
                "job-fm-2",
                None,
            )
            .await
            .unwrap();
        assert!(r2);
        assert!(
            crate::db::list_unindexed_files(&db, "proj-fold-md", 10, 0)
                .await
                .unwrap()
                .is_empty(),
            "stale source='file' marker must be removed when fold/*.md imports"
        );
        let agent_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM memories WHERE project_id = 'proj-fold-md' AND id = 'agent-mem-1' AND source = 'agent'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(agent_rows, 1, "agent memory row must remain intact");

        server.abort();
    }

    /// A pushed file (`index_file`) that hits an all-provider LLM outage
    /// (`Error::LlmUnavailable`, e.g. 401 when no model is configured) must
    /// return `Error::LlmUnavailable` and write NO `index_failed` marker, so
    /// the push job pauses `provider_unavailable` cleanly without degrading
    /// project health or marking the file as `previously_failed` on resume.
    #[tokio::test]
    async fn single_file_llm_unavailable_writes_no_failure_marker() {
        use axum::{http::StatusCode, routing::post, Json, Router};
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("multi.md");
        // Multi-chunk markdown so the indexer must call the LLM summariser.
        let mut content = String::from("# Section One\n\n");
        for i in 0..80 {
            content.push_str(&format!(
                "Paragraph {i}: detailed architecture notes requiring LLM summarisation across multiple chunks.\n\n"
            ));
        }
        content.push_str("# Section Two\n\n");
        for i in 80..160 {
            content.push_str(&format!(
                "Paragraph {i}: second section content ensuring at least two chunks are produced by the chunker.\n\n"
            ));
        }
        std::fs::write(&file_path, &content).unwrap();

        let root = dir.path().to_string_lossy().to_string();
        let db = crate::db::init_pool(":memory:").await.unwrap();
        crate::db::migrate(&db).await.unwrap();
        sqlx::query(
            "INSERT INTO projects (id, slug, name, provider, root_path) \
             VALUES ('proj-llm-unavail', 'proj-llm-unavail', 'LLM Unavail', 'local', ?)",
        )
        .bind(&root)
        .execute(&db)
        .await
        .unwrap();

        let app = Router::new()
            .route(
                "/embeddings",
                post(|| async {
                    (
                        StatusCode::OK,
                        Json(json!({"data": [{"embedding": vec![0.1_f32; 768], "index": 0}]})),
                    )
                }),
            )
            .route(
                "/chat/completions",
                post(|| async {
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error": {"message": "No model to run on"}})),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let embeddings = Arc::new(
            crate::services::EmbeddingService::from_config(&crate::config::EmbeddingConfig {
                providers: vec![crate::config::EmbeddingProvider {
                    name: "openai".to_string(),
                    base_url: format!("http://{address}"),
                    model: "text-embedding-3-small".to_string(),
                    api_key: "test-key".to_string(),
                    priority: 1,
                    search_priority: None,
                }],
                dimension: 768,
            })
            .unwrap(),
        );
        let llm = Arc::new(crate::services::LlmService::from_config(
            &crate::config::LlmConfig {
                providers: vec![crate::config::LlmProvider {
                    name: "test".to_string(),
                    provider_type: Some("openai_compat".to_string()),
                    base_url: format!("http://{address}"),
                    model: "test".to_string(),
                    api_key: "test-key".to_string(),
                    priority: 1,
                    extra_headers: None,
                }],
            },
        ));
        let qdrant = Arc::new(
            crate::services::QdrantService::new_stub_store(&fold_qdrant::QdrantConfig::new(
                "http://127.0.0.1:1",
                "test_llm_unavail_",
            ))
            .unwrap(),
        );
        let memory = MemoryService::new(
            db.clone(),
            qdrant,
            embeddings,
            llm.clone(),
            Arc::new(FoldStorageService::new()),
        );
        let indexer = IndexerService::new(memory, llm);
        let mut project = Project::new("proj-llm-unavail".to_string());
        project.id = "proj-llm-unavail".to_string();
        project.slug = "proj-llm-unavail".to_string();
        project.root_path = Some(root);

        let err = indexer
            .index_file(
                &file_path,
                &project,
                dir.path(),
                Some("system"),
                false,
                "job-push-401",
                None,
            )
            .await
            .expect_err("all-provider 401 must return Error::LlmUnavailable");
        assert!(
            matches!(err, Error::LlmUnavailable(_)),
            "expected Error::LlmUnavailable, got {err:?}"
        );
        assert!(
            crate::db::list_index_failed_paths(&db, "proj-llm-unavail")
                .await
                .unwrap()
                .is_empty(),
            "Error::LlmUnavailable on push must not write an index_failed marker"
        );
        assert!(
            crate::db::list_unindexed_files(&db, "proj-llm-unavail", 10, 0)
                .await
                .unwrap()
                .is_empty(),
            "no unindexed marker row may be written on provider outage"
        );

        server.abort();
    }

    // ── Jobs sharing file slots ──────────────────────────────────────

    /// A turn keeps its slot while it has time left, even with another job
    /// waiting, and once spent goes behind that job.
    #[tokio::test]
    async fn a_file_turn_is_kept_until_spent_then_goes_to_the_job_waiting() {
        use std::time::Duration;

        let (_db, mut indexer, server) = indexer_with_slow_embeddings(Duration::ZERO).await;
        indexer.file_slots = Arc::new(tokio::sync::Semaphore::new(1));
        indexer.file_turn = Duration::from_secs(3600);
        let mut out_of_time = indexer.clone();
        out_of_time.file_turn = Duration::ZERO;

        let mut first = FileTurn::default();
        let mut second = FileTurn::default();
        indexer.take_file_turn(&mut first).await;
        let mut second_waits = Box::pin(indexer.take_file_turn(&mut second));
        assert!(futures::poll!(second_waits.as_mut()).is_pending());

        // Time left: the next file goes ahead of the waiting job.
        indexer.take_file_turn(&mut first).await;
        assert!(futures::poll!(second_waits.as_mut()).is_pending());

        // Time spent: the waiting job gets the slot, the first one queues.
        let mut first_waits = Box::pin(out_of_time.take_file_turn(&mut first));
        assert!(futures::poll!(first_waits.as_mut()).is_pending());
        second_waits.await;
        assert!(second.held.is_some());
        assert!(futures::poll!(first_waits.as_mut()).is_pending());

        // Dropping a turn frees its slot.
        drop(second);
        first_waits.await;
        assert!(first.held.is_some());

        // With nobody waiting, a spent turn gets the slot straight back.
        out_of_time.take_file_turn(&mut first).await;
        assert!(first.held.is_some());

        server.abort();
    }

    /// Two jobs share one file slot: one has slow files, the other only
    /// unchanged files to pass over. Alternating file by file, the second
    /// would pay one slow file for each file it skips, and could only finish
    /// after the first.
    #[tokio::test]
    async fn two_jobs_sharing_one_file_slot_both_make_progress() {
        use std::time::Duration;

        const SLOW_FILES: usize = 40;
        const UNCHANGED_FILES: usize = 80;

        let (db, mut indexer, server) =
            indexer_with_slow_embeddings(Duration::from_millis(50)).await;
        indexer.concurrency_limit = 1;
        indexer.file_slots = Arc::new(tokio::sync::Semaphore::new(1));
        indexer.file_turn = Duration::from_millis(200);

        let slow_dir = tempfile::tempdir().unwrap();
        for i in 0..SLOW_FILES {
            std::fs::write(
                slow_dir.path().join(format!("note-{i}.md")),
                format!("Note {i} is one line long and has to be embedded before it is stored."),
            )
            .unwrap();
        }
        let unchanged_dir = tempfile::tempdir().unwrap();
        for i in 0..UNCHANGED_FILES {
            std::fs::write(unchanged_dir.path().join(format!("tiny-{i}.md")), "x").unwrap();
        }
        let slow = local_project(&db, "slow", slow_dir.path()).await;
        let unchanged = local_project(&db, "unchanged", unchanged_dir.path()).await;
        indexer
            .index_project(&unchanged, None, None, None, false, "job-first", None)
            .await
            .unwrap();

        let slow_done = Arc::new(AtomicUsize::new(0));
        let slow_job = {
            let indexer = indexer.clone();
            let slow_done = Arc::clone(&slow_done);
            tokio::spawn(async move {
                let progress: ProgressCallback =
                    Box::new(move |done, _, _| slow_done.store(done, Ordering::SeqCst));
                indexer
                    .index_project(&slow, None, Some(progress), None, false, "job-slow", None)
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(30), async {
            while slow_done.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the slow job starts");

        let skipped = indexer
            .index_project(&unchanged, None, None, None, false, "job-again", None)
            .await
            .unwrap();
        let slow_done_by_then = slow_done.load(Ordering::SeqCst);
        assert_eq!(skipped.skipped_files, UNCHANGED_FILES);
        assert!(
            slow_done_by_then < SLOW_FILES,
            "the job with nothing to do had to wait for all the slow files"
        );

        let finished = slow_job.await.unwrap().unwrap();
        assert_eq!(finished.indexed_files, SLOW_FILES);

        server.abort();
    }

    /// A project row and its indexer-side project, rooted at `root`.
    async fn local_project(db: &DbPool, id: &str, root: &Path) -> Project {
        let root = root.to_string_lossy().to_string();
        sqlx::query(
            "INSERT INTO projects (id, slug, name, provider, root_path) \
             VALUES (?, ?, ?, 'local', ?)",
        )
        .bind(id)
        .bind(id)
        .bind(id)
        .bind(&root)
        .execute(db)
        .await
        .unwrap();
        let mut project = Project::new(id.to_string());
        project.id = id.to_string();
        project.slug = id.to_string();
        project.root_path = Some(root);
        project
    }

    /// An indexer whose embedding provider answers after `delay`. Its LLM is
    /// configured but never reachable, so index only single-section files.
    async fn indexer_with_slow_embeddings(
        delay: std::time::Duration,
    ) -> (DbPool, IndexerService, tokio::task::JoinHandle<()>) {
        use axum::{routing::post, Json, Router};
        use serde_json::json;

        let db = crate::db::init_pool(":memory:").await.unwrap();
        crate::db::migrate(&db).await.unwrap();

        let app = Router::new().route(
            "/embeddings",
            post(move || async move {
                tokio::time::sleep(delay).await;
                Json(json!({"data": [{"embedding": vec![0.1_f32; 768], "index": 0}]}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let embeddings = Arc::new(
            crate::services::EmbeddingService::from_config(&crate::config::EmbeddingConfig {
                providers: vec![crate::config::EmbeddingProvider {
                    name: "openai".to_string(),
                    base_url: format!("http://{address}"),
                    model: "text-embedding-3-small".to_string(),
                    api_key: "test-key".to_string(),
                    priority: 1,
                    search_priority: None,
                }],
                dimension: 768,
            })
            .unwrap(),
        );
        let llm = Arc::new(crate::services::LlmService::from_config(
            &crate::config::LlmConfig {
                providers: vec![crate::config::LlmProvider {
                    name: "test".to_string(),
                    provider_type: Some("openai_compat".to_string()),
                    base_url: "http://127.0.0.1:9".to_string(),
                    model: "test".to_string(),
                    api_key: "unused".to_string(),
                    priority: 1,
                    extra_headers: None,
                }],
            },
        ));
        let qdrant = Arc::new(
            crate::services::QdrantService::new_stub_store(&fold_qdrant::QdrantConfig::new(
                "http://127.0.0.1:1",
                "test_file_turns_",
            ))
            .unwrap(),
        );
        let memory = MemoryService::new(
            db.clone(),
            qdrant,
            embeddings,
            llm.clone(),
            Arc::new(FoldStorageService::new()),
        );
        (db, IndexerService::new(memory, llm), server)
    }
}
